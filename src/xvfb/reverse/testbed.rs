//! Tests of the reverse thread's wiring: a [`State`] made by `new_state` on a real X server (`TestXvfb`, skipped
//! where there is none) and a Wayland connection whose other end is a fake mutter ([`FakeMutter`]). The fake keeps
//! the books mutter keeps on what a client's surfaces may do, and answers as mutter does where `surfaces`' rules
//! and the window state are concerned:
//! - its Xwayland's surface association: a `wl_surface` created with a number GNOME's Xwayland waits on has the
//!   Xwayland role, so a role request on it is the protocol error "already has a different role";
//! - a popup's parent destroyed while the popup is up is "destroyed popup not top most popup";
//! - each `set_maximized`/`set_fullscreen` asked before a toplevel's first commit is answered by a configure of its
//!   own at that commit, and one asked later by a configure when it changes the state (mutter answers none for a
//!   request that changes nothing).
//!
//! Every error mutter would send ends the one connection every shown window is on; the fake only records it. The
//! tests drive the real paths: the registry, `consider` from a MapNotify, `x_event`, `hide`, `client_message`, the
//! configure handlers and `after_dispatch`, as the reverse thread's loop does ([`Bed::turn`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use wayland_client::{Connection as WlConnection, EventQueue, QueueHandle};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SELECTION_NOTIFY_EVENT,
    SelectionNotifyEvent, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

#[cfg(feature = "gnome")]
use super::Sync;
use super::{Configured, Pinger, Role, State, TopStates, create_master, new_state, surfaces};

/// What kind of object a number is, as far as the fake needs to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Registry,
    Compositor,
    Subcompositor,
    WmBase,
    Surface,
    Region,
    Positioner,
    XdgSurface,
    Toplevel,
    Popup,
    Seat,
    Shm,
    ShmPool,
    ShmBuffer,
    Viewporter,
    Viewport,
    Subsurface,
    /// zwp_keyboard_shortcuts_inhibit_manager_v1 and its inhibitors.
    InhibitManager,
    Inhibitor,
    /// zwp_pointer_constraints_v1, its locked and confined pointers.
    PointerConstraints,
    LockedPointer,
    /// zwp_relative_pointer_manager_v1 and its relative pointers.
    RelativeManager,
    RelativePointer,
    /// zwp_confined_pointer_v1 (made by confine_pointer).
    Confined,
    /// gtk_shell1 and the gtk_surface1s it makes.
    GtkShell,
    GtkSurface,
    /// wl_data_device_manager, its data devices and offers.
    DataDeviceManager,
    DataDevice,
    DataOffer,
    DataSource,
    /// Bound or made, and nothing the fake looks at (wl_subsurface, ...).
    Other,
    Activation,
    ActivationToken,
    /// wl_pointer (its set_cursor is recorded).
    Pointer,
    /// wp_cursor_shape_manager_v1 and the devices it makes.
    CursorShapeManager,
    CursorShapeDevice,
    /// wp_presentation (announced only with `Books::presentation`) and its
    /// feedback objects.
    Presentation,
    Feedback,
}

/// An `xdg_activation_token_v1` as the fake mutter saw it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ActivationToken {
    pub serial: Option<(u32, u32)>,
    pub surface: Option<u32>,
    pub committed: bool,
    pub destroyed: bool,
}

/// What mutter's `token_can_activate` decided when the token was used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivationOutcome {
    Activated,
    Attention,
}

/// A `zwp_confined_pointer_v1` request as the fake mutter saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Confinement {
    pub id: u32,
    pub surface: u32,
    pub region: Option<RegionRects>,
    pub lifetime: u32,
}

/// A buffer commit as the fake mutter saw it: the surface, the attached
/// buffer's size, the viewport destination in force at the commit, and the
/// rectangles of the opaque region in force (surface-local/logical).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Commit {
    pub surface: u32,
    pub buffer_id: Option<u32>,
    pub buffer: Option<(i32, i32)>,
    pub destination: Option<(i32, i32)>,
    /// The xdg window geometry in force at the commit (surface-local,
    /// logical): `set_window_geometry` is double-buffered and takes effect
    /// with the commit.
    pub geometry: Option<(i32, i32, i32, i32)>,
    pub opaque: Option<Vec<(i32, i32, i32, i32)>>,
    pub input: Option<Vec<(i32, i32, i32, i32)>>,
    /// The parent commit that applied this state (a synchronized subsurface's
    /// commit is deferred until then; see [`Books::batch`]).
    pub batch: u64,
    /// A buffer was attached for this commit (a commit with none keeps the
    /// surface's buffer, which `buffer` still shows).
    pub attached: bool,
    /// The `xdg_surface.ack_configure` serial this commit carries.
    pub acked: Option<u32>,
}

/// A `wl_subsurface` as the fake mutter keeps it: its surface, its parent
/// surface, and whether it is synchronized (the protocol default).
#[derive(Clone, Debug)]
pub(super) struct SubsurfaceEntry {
    pub surface: u32,
    pub parent: u32,
    pub sync: bool,
    pub set_sync: u32,
    pub set_desync: u32,
    /// The last `set_position` (parent-local, logical): None before one.
    pub position: Option<(i32, i32)>,
}

/// An `xdg_popup.reposition` the bridge sent (xdg-shell v3), with the
/// positioner state it carried.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Reposition {
    pub popup: u32,
    pub token: u32,
    pub size: (i32, i32),
    pub anchor_rect: (i32, i32, i32, i32),
    pub offset: (i32, i32),
}

/// The xdg_positioner state a popup was made with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PopupSpec {
    pub parent: u32,
    pub size: (i32, i32),
    pub anchor_rect: (i32, i32, i32, i32),
    pub offset: (i32, i32),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PositionerState {
    size: (i32, i32),
    anchor_rect: (i32, i32, i32, i32),
    offset: (i32, i32),
}

/// A toplevel's state as the fake mutter keeps it.
#[derive(Debug, Default)]
struct Top {
    xdg: u32,
    surface: u32,
    committed: bool,
    max: bool,
    full: bool,
    /// The state requests asked before the first commit (their opcodes), answered at it.
    pending: Vec<u16>,
}

/// A wl_region's rectangles as the fake mutter saw them.
type RegionRects = Vec<(i32, i32, i32, i32)>;

/// The fake mutter's books.
#[derive(Debug, Default)]
pub(super) struct Books {
    /// Every `wl_surface`'s number, in the order they were made.
    pub surfaces: Vec<u32>,
    /// The protocol errors mutter would have sent (each one ends the connection).
    pub errors: Vec<String>,
    /// The numbers GNOME's Xwayland waits on (mutter's scheduled surface associations).
    pub waiting: HashSet<u32>,
    /// Surfaces of ours that got the Xwayland role that way.
    pub taken: HashSet<u32>,
    /// How many `xdg_surface.get_popup` came.
    pub popups_made: u32,
    /// Every buffer commit, in protocol order (see [`Commit`]).
    pub commits: Vec<Commit>,
    /// Every `wl_subsurface`, by object number (see [`SubsurfaceEntry`]).
    pub subsurfaces: HashMap<u32, SubsurfaceEntry>,
    /// Synchronized subsurface commits waiting for their parent's commit.
    pub staged: Vec<Commit>,
    /// The parent-commit generation: advanced by every commit of a surface
    /// that has subsurface children, so state applied together shares it.
    pub batch: u64,
    /// Every `xdg_surface.ack_configure`: (xdg_surface, serial, batch).
    pub acks: Vec<(u32, u32, u64)>,
    /// Every `xdg_surface.configure` sent: (xdg_surface, serial).
    pub configures: Vec<(u32, u32)>,
    /// Every object destroyed, in protocol order.
    pub destroys: Vec<u32>,
    /// Every popup made, with its positioner state (see [`PopupSpec`]).
    pub popups: Vec<PopupSpec>,
    /// Every `xdg_popup.reposition`, in request order.
    pub reposition_requests: Vec<Reposition>,
    /// The xdg_wm_base version the fake announces (6 unless a test asks for 2).
    pub wm_base_version: u32,
    /// The `configure_bounds` the fake sends before a configure (v4); `None`
    /// sends none, and 0x0 would mean unknown.
    pub bounds: Option<(i32, i32)>,
    /// The `wm_capabilities` the fake sends before a configure (v5); `None`
    /// sends none, and an empty list announces no capability.
    pub capabilities: Option<Vec<u32>>,
    /// Send `capabilities` below v5 too: the v4 test proves the bridge's own
    /// version gate ignores an event a compositor should never send.
    pub capabilities_any_version: bool,
    /// The next toplevel's first configure says maximised (the compositor's own choice: a window that asked
    /// for nothing), once.
    pub first_configure_maximized: bool,
    /// Keep `wl_surface.frame` callbacks until [`FakeMutter::release_frames`]
    /// (otherwise each is answered at once).
    pub hold_frames: bool,
    /// The frame callbacks kept: (callback, surface), in request order.
    pub held_frames: Vec<(u32, u32)>,
    /// Announce `wp_presentation` (set before the registry is asked:
    /// [`Bed::with_presentation`]).
    pub presentation: bool,
    /// Leave `wp_viewporter` out of the registry (set before it is asked:
    /// [`Bed::without_viewporter`]; mutter always has it).
    pub no_viewporter: bool,
    /// `wp_presentation.feedback` objects not committed yet: (feedback, surface).
    pending_feedback: Vec<(u32, u32)>,
    /// Committed feedback objects waiting for [`FakeMutter::present`]: (feedback, surface).
    pub feedbacks: Vec<(u32, u32)>,
    /// Each surface's ack_configure since its last commit.
    pending_ack: HashMap<u32, u32>,
    /// Every xdg_activation token made, in request order.
    pub activation_tokens: Vec<ActivationToken>,
    /// Every `xdg_activation_v1.activate`: (surface, token).
    pub activations: Vec<(u32, String)>,
    /// What `token_can_activate` decided for each activation, in order.
    pub activation_outcomes: Vec<ActivationOutcome>,
    /// Tokens the desktop minted (the tray's), which mutter accepts itself.
    pub external_tokens: HashSet<String>,
    /// The fake seat's keyboard focus: (surface, the wl_keyboard.enter serial).
    pub keyboard_focus: Option<(u32, u32)>,
    /// The fake pointer's last press: (surface, the button press serial).
    pub pointer_grab: Option<(u32, u32)>,
    /// Every `xdg_toplevel.show_window_menu`: (toplevel, seat, serial, x, y).
    pub show_window_menus: Vec<(u32, u32, u32, i32, i32)>,
    /// Every `xdg_toplevel.move`: the toplevel.
    pub moves: Vec<u32>,
    /// Every `xdg_toplevel.resize`: (toplevel, edges).
    pub resizes: Vec<(u32, u32)>,
    /// Every `xdg_toplevel.set_min_size` / `set_max_size`: (toplevel, w, h).
    pub min_sizes: Vec<(u32, i32, i32)>,
    pub max_sizes: Vec<(u32, i32, i32)>,
    /// Every `wp_cursor_shape_device_v1.set_shape`: (serial, shape).
    pub cursor_shapes: Vec<(u32, u32)>,
    /// Every `wl_pointer.set_cursor`: (serial, surface, 0 for none).
    pub set_cursors: Vec<(u32, u32)>,
    /// Every `xdg_toplevel.set_minimized` (V26: an iconic map told to
    /// minimise before its first frame must not get a second one).
    pub minimizes: Vec<u32>,
    /// Every `xdg_toplevel` maximise or fullscreen request (E10): the
    /// toplevel, its opcode (9 set_maximized, 10 unset_maximized, 11
    /// set_fullscreen, 12 unset_fullscreen) and how many commits came before
    /// it (`commits.len()` then).
    pub state_requests: Vec<(u32, u16, usize)>,
    /// Every `xdg_toplevel.set_title` in protocol order: (toplevel, title).
    pub titles: Vec<(u32, String)>,
    /// Every `xdg_toplevel.set_app_id` in protocol order: (toplevel, app id).
    pub app_ids: Vec<(u32, String)>,
    /// Every keyboard-shortcuts inhibitor made: its number to (surface, seat).
    pub inhibitors: HashMap<u32, (u32, u32)>,
    /// Every gtk_shell1.get_gtk_surface: (gtk_surface1, wl_surface).
    pub gtk_gets: Vec<(u32, u32)>,
    /// Every gtk_surface1.set_dbus_properties: the six values in protocol order.
    pub gtk_dbus: Vec<(u32, [Option<String>; 6])>,
    /// Every gtk_surface1.release, by its number.
    pub gtk_releases: Vec<u32>,
    /// Every `inhibit_shortcuts` request in protocol order (inhibitor, surface, seat).
    pub inhibits: Vec<(u32, u32, u32)>,
    /// Every `confine_pointer` request in protocol order.
    pub confines: Vec<Confinement>,
    /// The live `zwp_confined_pointer_v1` objects.
    pub confined: HashSet<u32>,
    /// How many `wl_shm.create_pool` came: a resize should reuse them.
    pub pools_made: u32,
    /// Every wl_shm_pool's current size in bytes. A destroyed pool keeps
    /// its entry: its memory lives on while buffers made from it do
    /// (wl_shm_pool.destroy), and they are checked against it.
    pub pool_sizes: HashMap<u32, usize>,
    /// Every `zwp_pointer_constraints_v1.lock_pointer`: (surface, pointer, lifetime).
    pub lock_pointers: Vec<(u32, u32, u32)>,
    /// Every locked pointer object made, in order.
    pub locked_pointer_ids: Vec<u32>,
    /// Every `zwp_relative_pointer_manager_v1.get_relative_pointer`: (object, pointer).
    pub relative_pointers: Vec<(u32, u32)>,
    /// Every `zwp_locked_pointer_v1.set_cursor_position_hint`: (object, x, y).
    pub hints: Vec<(u32, f64, f64)>,
    /// Every `wl_data_device_manager.get_data_device`: (device, seat).
    pub data_devices: Vec<(u32, u32)>,
    /// Every `wl_data_device.data_offer` the fake sent, in order.
    pub data_offers: Vec<u32>,
    /// Every `wl_data_offer.destroy` the bridge made, in order.
    pub offer_destroys: Vec<u32>,
    /// Every `wl_data_offer.accept`: (offer, serial, mime).
    pub offer_accepts: Vec<(u32, u32, Option<String>)>,
    /// Every `wl_data_offer.set_actions`: (offer, actions, preferred).
    pub offer_actions: Vec<(u32, u32, u32)>,
    /// Every `wl_data_offer.finish`.
    pub offer_finishes: Vec<u32>,
    /// Every `wl_data_offer.receive`: (offer, mime), in request order.
    pub offer_receives: Vec<(u32, String)>,
    /// What the fake writes into a receive's fd, by mime type.
    pub receive_payloads: HashMap<String, Vec<u8>>,
    /// The offers introduced and not destroyed yet.
    pub live_offers: HashSet<u32>,
    /// The offers whose destroy the bridge made (a request after that is an error).
    dead_offers: HashSet<u32>,
    /// Every `wl_data_device_manager.create_data_source`, in order.
    pub data_sources: Vec<u32>,
    /// Every `wl_data_source.offer`: (source, mime).
    pub source_offers: Vec<(u32, String)>,
    /// Every `wl_data_source.set_actions`: (source, actions).
    pub source_action_sets: Vec<(u32, u32)>,
    /// Every `wl_data_device.start_drag`: (source, origin, icon, serial).
    pub start_drags: Vec<(u32, u32, Option<u32>, u32)>,
    /// Every `wl_data_source.destroy`, in order.
    pub source_destroys: Vec<u32>,
    /// The sources made and not destroyed yet.
    pub live_sources: HashSet<u32>,
    /// The source of the one `start_drag` that runs, if any.
    started_source: Option<u32>,
    /// The next id the fake gives an object it makes.
    next_server_id: u32,
    /// Announce `wl_data_device_manager` before `wl_seat` (otherwise after).
    manager_first: bool,
    objects: HashMap<u32, Kind>,
    /// wl_shm buffers' sizes.
    buffers: HashMap<u32, (i32, i32)>,
    /// Each wl_shm buffer's pool, offset and byte length.
    buffer_pools: HashMap<u32, (u32, i32, usize)>,
    /// Each wp_viewport's wl_surface.
    viewports: HashMap<u32, u32>,
    /// Each xdg_positioner's latest state.
    positioners: HashMap<u32, PositionerState>,
    /// Each wl_region's rectangles.
    regions: HashMap<u32, RegionRects>,
    /// Pending surface state, applied by the next commit.
    pending_attach: HashMap<u32, u32>,
    pending_destination: HashMap<u32, (i32, i32)>,
    pending_geometry: HashMap<u32, (i32, i32, i32, i32)>,
    /// set_opaque_region's region rectangles as they were at the request
    /// (the region may be destroyed at once); None is the request's NULL.
    pending_opaque: HashMap<u32, Option<RegionRects>>,
    /// set_input_region's region rectangles as they were at the request (the
    /// region may be destroyed at once); None is the request's NULL.
    pending_input: HashMap<u32, Option<RegionRects>>,
    /// Committed surface state.
    surface_buffer: HashMap<u32, Option<u32>>,
    surface_destination: HashMap<u32, (i32, i32)>,
    surface_geometry: HashMap<u32, (i32, i32, i32, i32)>,
    /// The committed opaque region rectangles (a snapshot taken at the
    /// request, so a region the bridge destroys right after the commit still
    /// reads here).
    surface_opaque: HashMap<u32, Option<RegionRects>>,
    /// How many `wl_surface.set_opaque_region` requests each surface got.
    pub opaque_sets: HashMap<u32, u32>,
    surface_input: HashMap<u32, Option<RegionRects>>,
    /// Each xdg_surface's wl_surface.
    xdg_surface_of: HashMap<u32, u32>,
    /// Every `xdg_toplevel.set_parent` in protocol order: the toplevel and
    /// the parent it took (None: none).
    pub toplevel_parents: Vec<(u32, Option<u32>)>,
    /// Each live popup's xdg_surface, and its parent's.
    popup_parent: HashMap<u32, u32>,
    /// Each live gtk_surface1's wl_surface.
    gtk_surfaces: HashMap<u32, u32>,
    /// gtk_surface1s released (a request on one is a protocol error).
    dead_gtk: HashSet<u32>,
    /// Each role object's (xdg_toplevel, xdg_popup) xdg_surface.
    role_xdg: HashMap<u32, u32>,
    toplevels: HashMap<u32, Top>,
    serial: u32,
    /// The activation token object behind each entry of `activation_tokens`.
    activation_token_index: HashMap<u32, usize>,
    /// Every activation token string issued by a commit, and whether it was used.
    issued_tokens: HashMap<String, (u32, bool)>,
}

/// The globals the fake announces: (name, interface, version, kind).
const GLOBALS: [(u32, &str, u32, Kind); 14] = [
    (1, "wl_compositor", 6, Kind::Compositor),
    (2, "wl_subcompositor", 1, Kind::Subcompositor),
    (3, "wl_shm", 1, Kind::Shm),
    (4, "xdg_wm_base", 6, Kind::WmBase),
    // mutter's (methods.rs GtkShell): the bridge binds it for a shown
    // GApplication's identity, and its presence says this is mutter
    (5, "gtk_shell1", 6, Kind::GtkShell),
    (6, "wp_viewporter", 1, Kind::Viewporter),
    // mutter 50.1's version (the bridge binds 5, or 8 for -engine
    // xwayland's seat route)
    (7, "wl_seat", 10, Kind::Seat),
    (
        8,
        "zwp_keyboard_shortcuts_inhibit_manager_v1",
        1,
        Kind::InhibitManager,
    ),
    (9, "xdg_activation_v1", 1, Kind::Activation),
    (
        10,
        "zwp_pointer_constraints_v1",
        1,
        Kind::PointerConstraints,
    ),
    (
        11,
        "zwp_relative_pointer_manager_v1",
        1,
        Kind::RelativeManager,
    ),
    (12, "wl_data_device_manager", 3, Kind::DataDeviceManager),
    // mutter's edge and frame cursors (the bridge sets the frame's shapes)
    (
        13,
        "wp_cursor_shape_manager_v1",
        1,
        Kind::CursorShapeManager,
    ),
    (14, "wp_presentation", 1, Kind::Presentation),
];

/// A Wayland message: object, opcode, arguments.
fn message(object: u32, opcode: u16, args: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + args.len());
    m.extend_from_slice(&object.to_ne_bytes());
    m.extend_from_slice(&((((8 + args.len()) as u32) << 16) | u32::from(opcode)).to_ne_bytes());
    m.extend_from_slice(args);
    m
}

/// A string argument: its length with the NUL, the bytes, padded to 4.
fn string(s: &str) -> Vec<u8> {
    let mut a = ((s.len() + 1) as u32).to_ne_bytes().to_vec();
    a.extend_from_slice(s.as_bytes());
    a.push(0);
    while !a.len().is_multiple_of(4) {
        a.push(0);
    }
    a
}

/// A string argument at `at`, and the offset just after its padding.
fn read_string(data: &[u8], at: usize) -> (String, usize) {
    let len = u32::from_ne_bytes(data[at..at + 4].try_into().unwrap()) as usize;
    let end = at + 4 + len;
    let s = String::from_utf8_lossy(&data[at + 4..end.saturating_sub(1)]).into_owned();
    (s, at + (4 + len).div_ceil(4) * 4)
}

impl Books {
    /// The live popups whose parent is the xdg_surface `xdg`.
    fn has_popups(&self, xdg: u32) -> bool {
        self.popup_parent.values().any(|p| *p == xdg)
    }

    /// `object` is destroyed: mutter frees its number (`wl_display.delete_id`).
    fn destroyed(&mut self, object: u32, out: &mut Vec<u8>) {
        self.objects.remove(&object);
        self.destroys.push(object);
        out.extend(message(1, 1, &object.to_ne_bytes()));
    }

    /// A popup's parent going while the popup is up (mutter's `on_parent_surface_unmapped`).
    fn parent_goes(&mut self, xdg: u32, what: &str) {
        if self.has_popups(xdg) {
            self.errors.push(format!(
                "xdg_wm_base: destroyed popup not top most popup ({what} of xdg_surface@{xdg} went with a popup on it)"
            ));
        }
    }

    /// The configure mutter sends toplevel `id` for its state now.
    fn configure(&mut self, id: u32, out: &mut Vec<u8>) {
        let t = &self.toplevels[&id];
        let (w, h) = if t.full {
            (1280i32, 720i32)
        } else if t.max {
            (1280, 688)
        } else {
            (0, 0)
        };
        let mut states = Vec::new();
        if t.max {
            states.push(1u32);
        }
        if t.full {
            states.push(2u32);
        }
        let xdg = t.xdg;
        // as mutter: the bounds and the capabilities come before the
        // configure and its xdg_surface.configure
        if self.wm_base_version >= 4
            && let Some((bw, bh)) = self.bounds
        {
            let mut a = bw.to_ne_bytes().to_vec();
            a.extend_from_slice(&bh.to_ne_bytes());
            out.extend(message(id, 2, &a));
        }
        if (self.wm_base_version >= 5 || self.capabilities_any_version)
            && let Some(caps) = &self.capabilities
        {
            let mut a = ((caps.len() * 4) as u32).to_ne_bytes().to_vec();
            for c in caps {
                a.extend_from_slice(&c.to_ne_bytes());
            }
            out.extend(message(id, 3, &a));
        }
        let mut args = w.to_ne_bytes().to_vec();
        args.extend_from_slice(&h.to_ne_bytes());
        args.extend_from_slice(&((states.len() * 4) as u32).to_ne_bytes());
        for s in states {
            args.extend_from_slice(&s.to_ne_bytes());
        }
        out.extend(message(id, 0, &args));
        self.serial += 1;
        self.configures.push((xdg, self.serial));
        out.extend(message(xdg, 0, &self.serial.to_ne_bytes()));
    }

    /// Whether `surface` is a synchronized subsurface (its commits are cached
    /// until its parent's next commit applies them).
    fn is_sync_subsurface(&self, surface: u32) -> bool {
        self.subsurfaces
            .values()
            .any(|e| e.surface == surface && e.sync)
    }

    /// The surfaces of the subsurfaces whose parent is `parent`.
    fn child_surfaces(&self, parent: u32) -> Vec<u32> {
        self.subsurfaces
            .values()
            .filter(|e| e.parent == parent)
            .map(|e| e.surface)
            .collect()
    }

    /// The staged commits of `surface`, removed from the staging list.
    fn take_staged(&mut self, surface: u32) -> Vec<Commit> {
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.staged)
            .into_iter()
            .partition(|c| c.surface == surface);
        self.staged = rest;
        mine
    }

    /// Applies the cached state of `parent`'s synchronized subsurfaces, and of
    /// their own synchronized subsurfaces, recursively: a synchronized
    /// subsurface's state is applied when the state of the surface it is a
    /// subsurface of is applied, not before. A desynchronized subsurface's
    /// own commit is applied immediately and does not wait for this parent.
    fn apply_cached_children(&mut self, parent: u32, batch: u64, applied: &mut Vec<Commit>) {
        for child in self.child_surfaces(parent) {
            if !self.is_sync_subsurface(child) {
                continue;
            }
            self.apply_cached_children(child, batch, applied);
            for mut commit in self.take_staged(child) {
                commit.batch = batch;
                applied.push(commit);
            }
        }
    }

    /// Applies a state request (xdg_toplevel opcode) to `t`; whether it changed the state.
    fn apply(t: &mut Top, opcode: u16) -> bool {
        let (field, on) = match opcode {
            9 => (&mut t.max, true),
            10 => (&mut t.max, false),
            11 => (&mut t.full, true),
            _ => (&mut t.full, false),
        };
        std::mem::replace(field, on) != on
    }

    /// Handles the complete messages at the start of `data`; returns how many bytes it used and what to send.
    fn handle(
        &mut self,
        data: &[u8],
        mutter: bool,
        activation: bool,
        fds: &mut VecDeque<RawFd>,
    ) -> (usize, Vec<u8>) {
        let word = |at: usize| u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
        let mut out = Vec::new();
        let mut at = 0;
        while at + 8 <= data.len() {
            let (id, w) = (word(at), word(at + 4));
            let (size, opcode) = ((w >> 16) as usize, (w & 0xffff) as u16);
            if size < 8 || at + size > data.len() {
                break;
            }
            if id != 1 && !self.objects.contains_key(&id) && self.destroys.contains(&id) {
                self.errors.push(format!(
                    "request on destroyed object {id} (opcode {opcode})"
                ));
                at += size;
                continue;
            }
            let arg = |i: usize| word(at + 8 + 4 * i);
            match (id, self.objects.get(&id).copied(), opcode) {
                // wl_display.sync, get_registry
                (1, _, 0) => {
                    self.serial += 1;
                    out.extend(message(arg(0), 0, &self.serial.to_ne_bytes()));
                    out.extend(message(1, 1, &arg(0).to_ne_bytes()));
                }
                (1, _, 1) => {
                    let registry = arg(0);
                    self.objects.insert(registry, Kind::Registry);
                    let mut globals: Vec<_> = GLOBALS.iter().collect();
                    if self.manager_first {
                        globals.sort_by_key(|g| match g.3 {
                            Kind::DataDeviceManager => 0,
                            Kind::Seat => 1,
                            _ => 2,
                        });
                    }
                    for (name, interface, version, _) in globals {
                        if (*interface == "gtk_shell1" && !mutter)
                            || (*interface == "xdg_activation_v1" && !activation)
                            || (*interface == "wp_presentation" && !self.presentation)
                            || (*interface == "wp_viewporter" && self.no_viewporter)
                        {
                            continue;
                        }
                        let version = if *interface == "xdg_wm_base" {
                            self.wm_base_version
                        } else {
                            *version
                        };
                        let mut a = name.to_ne_bytes().to_vec();
                        a.extend(string(interface));
                        a.extend_from_slice(&version.to_ne_bytes());
                        out.extend(message(registry, 0, &a));
                    }
                }
                // wl_registry.bind(name, interface, version, new_id)
                (_, Some(Kind::Registry), 0) => {
                    let name = arg(0);
                    let len = arg(1) as usize;
                    let new = word(at + 8 + 4 + len.div_ceil(4) * 4 + 4 + 4);
                    let kind = GLOBALS
                        .iter()
                        .find(|g| g.0 == name)
                        .map_or(Kind::Other, |g| g.3);
                    self.objects.insert(new, kind);
                    if kind == Kind::Presentation {
                        // wp_presentation.clock_id: CLOCK_MONOTONIC, as mutter's
                        out.extend(message(new, 0, &1u32.to_ne_bytes()));
                    }
                    if kind == Kind::Seat {
                        // pointer, keyboard and touch, as mutter's seat has
                        out.extend(message(new, 0, &7u32.to_ne_bytes()));
                    }
                }
                // wp_presentation.destroy / feedback(surface, new_id)
                (_, Some(Kind::Presentation), 0) => self.destroyed(id, &mut out),
                (_, Some(Kind::Presentation), 1) => {
                    let (surface, feedback) = (arg(0), arg(1));
                    self.objects.insert(feedback, Kind::Feedback);
                    self.pending_feedback.push((feedback, surface));
                }
                // xdg_activation_v1.destroy / get_activation_token(new_id)
                (_, Some(Kind::Activation), 0) => self.destroyed(id, &mut out),
                (_, Some(Kind::Activation), 1) => {
                    let token = arg(0);
                    self.objects.insert(token, Kind::ActivationToken);
                    self.activation_token_index
                        .insert(token, self.activation_tokens.len());
                    self.activation_tokens.push(ActivationToken::default());
                }
                // xdg_activation_v1.activate(token, surface)
                (_, Some(Kind::Activation), 2) => {
                    let (token, after) = read_string(data, at + 8);
                    // `after` is already an offset into `data`
                    let surface = word(after);
                    if self.external_tokens.remove(&token) {
                        // the desktop minted this one (GNOME's AppIndicator
                        // extension gave it to the tray): mutter checks it
                        // itself, so it activates
                        self.activations.push((surface, token));
                        self.activation_outcomes.push(ActivationOutcome::Activated);
                    } else {
                        match self.issued_tokens.get(&token).copied() {
                            Some((_, true)) => self
                                .errors
                                .push(format!("xdg_activation: token \"{token}\" used twice")),
                            Some((issued, false)) => {
                                self.issued_tokens.get_mut(&token).unwrap().1 = true;
                                // mutter's token_can_activate: the token needs a
                                // seat and a surface, and (surface, serial) must
                                // be the keyboard's focus/enter or the pointer's
                                // grab/press
                                let granted = self
                                    .activation_token_index
                                    .get(&issued)
                                    .and_then(|&i| self.activation_tokens.get(i))
                                    .is_some_and(|t| {
                                        let (Some((serial, _seat)), Some(surface)) =
                                            (t.serial, t.surface)
                                        else {
                                            return false;
                                        };
                                        self.keyboard_focus == Some((surface, serial))
                                            || self.pointer_grab == Some((surface, serial))
                                    });
                                self.activations.push((surface, token));
                                self.activation_outcomes.push(if granted {
                                    ActivationOutcome::Activated
                                } else {
                                    ActivationOutcome::Attention
                                });
                            }
                            // GNOME Shell's startup id: mutter looks it up among
                            // the launch sequences (A4), not among its tokens.
                            None if token.contains('/') => {
                                self.activations.push((surface, token));
                                self.activation_outcomes.push(ActivationOutcome::Activated);
                            }
                            None => self
                                .errors
                                .push(format!("xdg_activation: unknown token \"{token}\"")),
                        }
                    }
                }
                // xdg_activation_token_v1.set_serial(serial, seat)
                (_, Some(Kind::ActivationToken), 0) => {
                    if let Some(&i) = self.activation_token_index.get(&id)
                        && let Some(t) = self.activation_tokens.get_mut(i)
                    {
                        t.serial = Some((arg(0), arg(1)));
                    }
                }
                // xdg_activation_token_v1.set_app_id(app_id): not the bridge's
                (_, Some(Kind::ActivationToken), 1) => {}
                // xdg_activation_token_v1.set_surface(surface)
                (_, Some(Kind::ActivationToken), 2) => {
                    if let Some(&i) = self.activation_token_index.get(&id)
                        && let Some(t) = self.activation_tokens.get_mut(i)
                    {
                        t.surface = Some(arg(0));
                    }
                }
                // xdg_activation_token_v1.commit: the compositor makes the token
                (_, Some(Kind::ActivationToken), 3) => {
                    if let Some(&i) = self.activation_token_index.get(&id) {
                        let issued = format!("token{id}");
                        if let Some(t) = self.activation_tokens.get_mut(i)
                            && !t.committed
                        {
                            t.committed = true;
                            self.issued_tokens.insert(issued.clone(), (id, false));
                            out.extend(message(id, 0, &string(&issued)));
                        }
                    }
                }
                // xdg_activation_token_v1.destroy
                (_, Some(Kind::ActivationToken), 4) => {
                    if let Some(i) = self.activation_token_index.remove(&id)
                        && let Some(t) = self.activation_tokens.get_mut(i)
                    {
                        t.destroyed = true;
                    }
                    self.destroyed(id, &mut out);
                }
                // wl_seat.get_pointer/get_keyboard/get_touch
                (_, Some(Kind::Seat), 0) => {
                    self.objects.insert(arg(0), Kind::Pointer);
                }
                (_, Some(Kind::Seat), 1..=2) => {
                    self.objects.insert(arg(0), Kind::Other);
                }
                // wl_pointer.set_cursor(serial, surface, hotspot)
                (_, Some(Kind::Pointer), 0) => self.set_cursors.push((arg(0), arg(1))),
                (_, Some(Kind::Pointer), 1) => self.destroyed(id, &mut out),
                // wp_cursor_shape_manager_v1.get_pointer(new_id, pointer)
                (_, Some(Kind::CursorShapeManager), 1) => {
                    self.objects.insert(arg(0), Kind::CursorShapeDevice);
                }
                (_, Some(Kind::CursorShapeManager), 2) => {
                    self.objects.insert(arg(0), Kind::Other);
                }
                (_, Some(Kind::CursorShapeDevice), 1) => self.cursor_shapes.push((arg(0), arg(1))),
                (_, Some(Kind::CursorShapeManager | Kind::CursorShapeDevice), 0) => {
                    self.destroyed(id, &mut out)
                }
                // gtk_shell1.get_gtk_surface(new_id, surface): mutter refuses
                // a second gtk_surface1 for one wl_surface
                (_, Some(Kind::GtkShell), 0) => {
                    let (new, surface) = (arg(0), arg(1));
                    if self.objects.get(&surface) != Some(&Kind::Surface) {
                        self.errors.push(format!(
                            "gtk_shell1: get_gtk_surface for wl_surface@{surface} which is gone"
                        ));
                    }
                    if self.gtk_surfaces.values().any(|s| *s == surface) {
                        self.errors.push(format!(
                            "gtk_shell1: wl_surface@{surface} already has a gtk_surface1"
                        ));
                    }
                    self.objects.insert(new, Kind::GtkSurface);
                    self.gtk_surfaces.insert(new, surface);
                    self.gtk_gets.push((new, surface));
                }
                (_, Some(Kind::GtkShell), _) => {}
                // gtk_surface1.set_dbus_properties(application_id,
                // app_menu_path, menubar_path, window_object_path,
                // application_object_path, unique_bus_name)
                (_, Some(Kind::GtkSurface), 0) => {
                    let surface = self.gtk_surfaces.get(&id).copied().unwrap_or(0);
                    if self.objects.get(&surface) != Some(&Kind::Surface) {
                        self.errors.push(format!(
                            "gtk_surface1@{id}: set_dbus_properties after wl_surface@{surface} was destroyed"
                        ));
                    }
                    self.gtk_dbus.push((id, gtk_properties(data, at)));
                }
                // gtk_surface1.release (since 4), a destructor
                (_, Some(Kind::GtkSurface), 5) => {
                    let surface = self.gtk_surfaces.remove(&id).unwrap_or(0);
                    if self.objects.get(&surface) != Some(&Kind::Surface) {
                        self.errors.push(format!(
                            "gtk_surface1@{id}: release after wl_surface@{surface} was destroyed"
                        ));
                    }
                    self.gtk_releases.push(id);
                    self.dead_gtk.insert(id);
                    self.destroyed(id, &mut out);
                }
                // any other request of a gtk_surface1 whose wl_surface is gone
                (_, Some(Kind::GtkSurface), _) => {
                    let surface = self.gtk_surfaces.get(&id).copied().unwrap_or(0);
                    if self.objects.get(&surface) != Some(&Kind::Surface) {
                        self.errors.push(format!(
                            "gtk_surface1@{id}: request after wl_surface@{surface} was destroyed"
                        ));
                    }
                }
                (_, Some(Kind::Compositor), 0) => {
                    let new = arg(0);
                    self.objects.insert(new, Kind::Surface);
                    self.surfaces.push(new);
                    if self.waiting.remove(&new) {
                        self.taken.insert(new);
                    }
                }
                (_, Some(Kind::Compositor), 1) => {
                    self.objects.insert(arg(0), Kind::Region);
                }
                // wl_shm.create_pool(new_id, fd, size)
                (_, Some(Kind::Shm), 0) => {
                    // the fd argument is passed out of band: drop it so a
                    // later wl_data_offer.receive sees its own fd
                    let _ = fds.pop_front();
                    let pool = arg(0);
                    self.objects.insert(pool, Kind::ShmPool);
                    self.pools_made += 1;
                    // (the fd takes no word in the body: size is the next arg)
                    self.pool_sizes.insert(pool, arg(1) as usize);
                }
                // wl_shm_pool.create_buffer(new_id, offset, width, height, stride, format)
                (_, Some(Kind::ShmPool), 0) => {
                    self.objects.insert(arg(0), Kind::ShmBuffer);
                    self.buffers.insert(arg(0), (arg(2) as i32, arg(3) as i32));
                    let len = (arg(4) as usize).saturating_mul(arg(3) as usize);
                    self.buffer_pools.insert(arg(0), (id, arg(1) as i32, len));
                }
                (_, Some(Kind::ShmPool), 1) => {
                    self.destroyed(id, &mut out);
                }
                // wl_shm_pool.resize(size)
                (_, Some(Kind::ShmPool), 2) => {
                    self.pool_sizes.insert(id, arg(0) as usize);
                }
                (_, Some(Kind::ShmBuffer), 0) => {
                    self.buffers.remove(&id);
                    self.buffer_pools.remove(&id);
                    self.destroyed(id, &mut out);
                }
                // wp_viewporter.get_viewport(new_id, surface)
                (_, Some(Kind::Viewporter), 1) => {
                    self.objects.insert(arg(0), Kind::Viewport);
                    self.viewports.insert(arg(0), arg(1));
                }
                // wp_viewport.set_source; set_destination(width, height)
                (_, Some(Kind::Viewport), 1) => {}
                (_, Some(Kind::Viewport), 2) => {
                    if let Some(surface) = self.viewports.get(&id) {
                        self.pending_destination
                            .insert(*surface, (arg(0) as i32, arg(1) as i32));
                    }
                }
                (_, Some(Kind::Viewport), 0) => {
                    self.viewports.remove(&id);
                    self.destroyed(id, &mut out);
                }
                // wl_subcompositor.get_subsurface(new_id, surface, parent)
                (_, Some(Kind::Subcompositor), 1) => {
                    if self.taken.contains(&arg(1)) {
                        self.errors.push(format!(
                            "wl_surface@{} already has a different role",
                            arg(1)
                        ));
                    }
                    self.objects.insert(arg(0), Kind::Subsurface);
                    self.subsurfaces.insert(
                        arg(0),
                        SubsurfaceEntry {
                            surface: arg(1),
                            parent: arg(2),
                            sync: true,
                            set_sync: 0,
                            set_desync: 0,
                            position: None,
                        },
                    );
                }
                // wl_subsurface.destroy/set_position/place_above/place_below
                (_, Some(Kind::Subsurface), 0) => {
                    self.subsurfaces.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::Subsurface), 1) => {
                    if let Some(e) = self.subsurfaces.get_mut(&id) {
                        e.position = Some((arg(0) as i32, arg(1) as i32));
                    }
                }
                (_, Some(Kind::Subsurface), 2..=3) => {}
                // set_sync / set_desync
                (_, Some(Kind::Subsurface), 4) => {
                    if let Some(e) = self.subsurfaces.get_mut(&id) {
                        e.sync = true;
                        e.set_sync += 1;
                    }
                }
                (_, Some(Kind::Subsurface), 5) => {
                    if let Some(e) = self.subsurfaces.get_mut(&id) {
                        e.sync = false;
                        e.set_desync += 1;
                    }
                }
                (_, Some(Kind::WmBase), 1) => {
                    self.objects.insert(arg(0), Kind::Positioner);
                }
                // xdg_wm_base.get_xdg_surface(new_id, surface)
                (_, Some(Kind::WmBase), 2) => {
                    if self.taken.contains(&arg(1)) {
                        self.errors.push(format!(
                            "wl_surface@{} already has a different role",
                            arg(1)
                        ));
                    }
                    self.objects.insert(arg(0), Kind::XdgSurface);
                    self.xdg_surface_of.insert(arg(0), arg(1));
                }
                (_, Some(Kind::XdgSurface), 0) => {
                    self.parent_goes(id, "the xdg_surface");
                    self.xdg_surface_of.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::XdgSurface), 1) => {
                    let new = arg(0);
                    self.objects.insert(new, Kind::Toplevel);
                    self.role_xdg.insert(new, id);
                    let surface = self.xdg_surface_of.get(&id).copied().unwrap_or(0);
                    let max = std::mem::take(&mut self.first_configure_maximized);
                    self.toplevels.insert(
                        new,
                        Top {
                            xdg: id,
                            surface,
                            max,
                            ..Top::default()
                        },
                    );
                }
                // xdg_surface.set_window_geometry(x, y, width, height):
                // double-buffered, applied with the surface's next commit
                (_, Some(Kind::XdgSurface), 3) => {
                    if let Some(&surface) = self.xdg_surface_of.get(&id) {
                        self.pending_geometry.insert(
                            surface,
                            (arg(0) as i32, arg(1) as i32, arg(2) as i32, arg(3) as i32),
                        );
                    }
                }
                // xdg_surface.get_popup(new_id, parent, positioner)
                // xdg_surface.ack_configure(serial)
                (_, Some(Kind::XdgSurface), 4) => {
                    self.acks.push((id, arg(0), self.batch));
                    if let Some(&surface) = self.xdg_surface_of.get(&id) {
                        self.pending_ack.insert(surface, arg(0));
                    }
                }
                (_, Some(Kind::XdgSurface), 2) => {
                    let (new, parent, positioner) = (arg(0), arg(1), arg(2));
                    if parent != 0 && self.objects.get(&parent) != Some(&Kind::XdgSurface) {
                        self.errors.push(format!(
                            "xdg_wm_base: Invalid popup parent window (xdg_surface@{parent})"
                        ));
                    }
                    let p = self
                        .positioners
                        .get(&positioner)
                        .cloned()
                        .unwrap_or_default();
                    self.popups.push(PopupSpec {
                        parent,
                        size: p.size,
                        anchor_rect: p.anchor_rect,
                        offset: p.offset,
                    });
                    self.objects.insert(new, Kind::Popup);
                    self.role_xdg.insert(new, id);
                    self.popup_parent.insert(id, parent);
                    self.popups_made += 1;
                }
                (_, Some(Kind::Toplevel), 0) => {
                    let xdg = self.role_xdg.remove(&id).unwrap_or(0);
                    self.parent_goes(xdg, "the xdg_toplevel");
                    self.toplevels.remove(&id);
                    self.destroyed(id, &mut out);
                }
                // xdg_toplevel.set_parent(parent): mutter takes it at once;
                // the role checks (a parent that is the toplevel itself, a
                // popup, a gone xdg_surface) are the bridge's side of it.
                (_, Some(Kind::Toplevel), 1) => {
                    let parent = arg(0);
                    self.toplevel_parents
                        .push((id, (parent != 0).then_some(parent)));
                }
                (_, Some(Kind::Toplevel), 2) => {
                    let (title, _) = read_string(data, at + 8);
                    self.titles.push((id, title));
                }
                (_, Some(Kind::Toplevel), 3) => {
                    let len = arg(0) as usize;
                    let start = at + 8 + 4;
                    let end = start + len.saturating_sub(1);
                    let app_id = data
                        .get(start..end)
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .unwrap_or_default();
                    self.app_ids.push((id, app_id));
                }
                (_, Some(Kind::Toplevel), 4) => {
                    self.show_window_menus
                        .push((id, arg(0), arg(1), arg(2) as i32, arg(3) as i32));
                }
                (_, Some(Kind::Toplevel), 13) => self.minimizes.push(id),
                (_, Some(Kind::Toplevel), 5) => self.moves.push(id),
                (_, Some(Kind::Toplevel), 6) => self.resizes.push((id, arg(2))),
                (_, Some(Kind::Toplevel), 7) => {
                    self.max_sizes.push((id, arg(0) as i32, arg(1) as i32));
                }
                (_, Some(Kind::Toplevel), 8) => {
                    self.min_sizes.push((id, arg(0) as i32, arg(1) as i32));
                }
                (_, Some(Kind::Toplevel), op @ 9..=12) => {
                    self.state_requests.push((id, op, self.commits.len()));
                    let t = self.toplevels.get_mut(&id).expect("a toplevel");
                    if !t.committed {
                        t.pending.push(op);
                    } else if Self::apply(t, op) {
                        self.configure(id, &mut out);
                    }
                }
                // xdg_popup.reposition(positioner, token), since version 3
                (_, Some(Kind::Popup), 2) => {
                    let positioner = arg(0);
                    let token = arg(1);
                    let p = self
                        .positioners
                        .get(&positioner)
                        .cloned()
                        .unwrap_or_default();
                    self.reposition_requests.push(Reposition {
                        popup: id,
                        token,
                        size: p.size,
                        anchor_rect: p.anchor_rect,
                        offset: p.offset,
                    });
                }
                (_, Some(Kind::Popup), 0) => {
                    let xdg = self.role_xdg.remove(&id).unwrap_or(0);
                    self.parent_goes(xdg, "the xdg_popup");
                    self.popup_parent.remove(&xdg);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::Surface), 0) => {
                    let xdg = self
                        .xdg_surface_of
                        .iter()
                        .find(|(_, s)| **s == id)
                        .map(|(x, _)| *x);
                    if let Some(xdg) = xdg {
                        self.parent_goes(xdg, "the wl_surface");
                    }
                    self.destroyed(id, &mut out);
                }
                // wl_surface.attach(buffer, x, y)
                (_, Some(Kind::Surface), 1) => {
                    self.pending_attach.insert(id, arg(0));
                }
                // wl_surface.frame(callback): answer done at once, as a
                // compositor does on its next frame (this lets `try_paint`
                // clear `frame_pending` in a testbed roundtrip)
                (_, Some(Kind::Surface), 3) => {
                    if self.hold_frames {
                        self.held_frames.push((arg(0), id));
                    } else {
                        out.extend(message(arg(0), 0, &0u32.to_ne_bytes()));
                    }
                }
                // wl_surface.set_opaque_region(region): snapshot the region,
                // which the client may destroy before the commit (mutter
                // keeps it across commits until the next set_opaque_region)
                (_, Some(Kind::Surface), 4) => {
                    let region = arg(0);
                    let rects = (region != 0)
                        .then(|| self.regions.get(&region).cloned().unwrap_or_default());
                    self.pending_opaque.insert(id, rects);
                    *self.opaque_sets.entry(id).or_insert(0) += 1;
                }
                // wl_surface.set_input_region(region): snapshot the region,
                // which the client may destroy before the commit
                (_, Some(Kind::Surface), 5) => {
                    let region = arg(0);
                    let rects = (region != 0)
                        .then(|| self.regions.get(&region).cloned().unwrap_or_default());
                    self.pending_input.insert(id, rects);
                }
                // wl_surface.commit: a toplevel's first commit is answered
                (_, Some(Kind::Surface), 6) => {
                    let attached = self.pending_attach.contains_key(&id);
                    let acked = self.pending_ack.remove(&id);
                    let (fed, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_feedback)
                        .into_iter()
                        .partition(|(_, sf)| *sf == id);
                    self.pending_feedback = rest;
                    self.feedbacks.extend(fed);
                    if let Some(buffer) = self.pending_attach.remove(&id) {
                        self.surface_buffer
                            .insert(id, (buffer != 0).then_some(buffer));
                    }
                    if let Some(destination) = self.pending_destination.remove(&id) {
                        self.surface_destination.insert(id, destination);
                    }
                    if let Some(geometry) = self.pending_geometry.remove(&id) {
                        self.surface_geometry.insert(id, geometry);
                    }
                    if let Some(opaque) = self.pending_opaque.remove(&id) {
                        self.surface_opaque.insert(id, opaque);
                    }
                    if let Some(input) = self.pending_input.remove(&id) {
                        self.surface_input.insert(id, input);
                    }
                    let buffer_id = self.surface_buffer.get(&id).copied().flatten();
                    if let Some(b) = buffer_id
                        && let Some(&(pool, offset, len)) = self.buffer_pools.get(&b)
                    {
                        // mutter checks a buffer against its pool's current
                        // mapping when it is attached: must be wholly inside
                        let size = self.pool_sizes.get(&pool).copied().unwrap_or(0);
                        if offset < 0 || (offset as usize).saturating_add(len) > size {
                            self.errors.push(format!(
                                "wl_buffer@{b} at {offset}+{len} outside wl_shm_pool@{pool} ({size} bytes)"
                            ));
                        }
                    }
                    let buffer = buffer_id.and_then(|b| self.buffers.get(&b).copied());
                    let destination = self.surface_destination.get(&id).copied();
                    let geometry = self.surface_geometry.get(&id).copied();
                    let opaque = self.surface_opaque.get(&id).cloned().flatten();
                    let input = self.surface_input.get(&id).cloned().flatten();
                    let commit = Commit {
                        surface: id,
                        buffer_id,
                        buffer,
                        destination,
                        geometry,
                        opaque,
                        input,
                        batch: self.batch,
                        attached,
                        acked,
                    };
                    if self.is_sync_subsurface(id) {
                        // Synchronized: the commit only caches its state; the
                        // parent's next commit applies it.
                        self.staged.push(commit);
                    } else {
                        let children = self.child_surfaces(id);
                        let subsurface = self.subsurfaces.values().any(|e| e.surface == id);
                        if children.is_empty() && !subsurface {
                            self.commits.push(commit);
                        } else {
                            // A parent commit (or a desynchronized
                            // subsurface's own commit): it starts its own
                            // generation and applies its synchronized
                            // children's cached state first, recursively.
                            self.batch += 1;
                            let batch = self.batch;
                            let mut applied = Vec::new();
                            self.apply_cached_children(id, batch, &mut applied);
                            // (a state cached while this surface was
                            // synchronized, applied by its first desync
                            // commit)
                            for mut c in self.take_staged(id) {
                                c.batch = batch;
                                applied.push(c);
                            }
                            self.commits.extend(applied);
                            let mut commit = commit;
                            commit.batch = batch;
                            self.commits.push(commit);
                        }
                    }
                    let first = self
                        .toplevels
                        .iter()
                        .find(|(_, t)| t.surface == id && !t.committed)
                        .map(|(i, _)| *i);
                    if let Some(top) = first {
                        let t = self.toplevels.get_mut(&top).unwrap();
                        t.committed = true;
                        let pending = std::mem::take(&mut t.pending);
                        if pending.is_empty() {
                            self.configure(top, &mut out);
                        }
                        for op in pending {
                            Self::apply(self.toplevels.get_mut(&top).unwrap(), op);
                            self.configure(top, &mut out);
                        }
                    }
                }
                // zwp_keyboard_shortcuts_inhibit_manager_v1.inhibit_shortcuts(new_id, surface, seat)
                (_, Some(Kind::InhibitManager), 1) => {
                    let (new, surface, seat) = (arg(0), arg(1), arg(2));
                    self.objects.insert(new, Kind::Inhibitor);
                    self.inhibitors.insert(new, (surface, seat));
                    self.inhibits.push((new, surface, seat));
                }
                (_, Some(Kind::InhibitManager), 0) => self.destroyed(id, &mut out),
                (_, Some(Kind::Inhibitor), 0) => {
                    self.inhibitors.remove(&id);
                    self.destroyed(id, &mut out);
                }
                // wl_data_device_manager.create_data_source / get_data_device
                (_, Some(Kind::DataDeviceManager), 0) => {
                    let source = arg(0);
                    self.objects.insert(source, Kind::DataSource);
                    self.data_sources.push(source);
                    self.live_sources.insert(source);
                }
                (_, Some(Kind::DataDeviceManager), 1) => {
                    let (device, seat) = (arg(0), arg(1));
                    self.objects.insert(device, Kind::DataDevice);
                    self.data_devices.push((device, seat));
                }
                // wl_data_device.start_drag(source, origin, icon, serial)
                (_, Some(Kind::DataDevice), 0) => {
                    let (source, origin, icon, serial) = (arg(0), arg(1), arg(2), arg(3));
                    if !self.live_sources.contains(&source) {
                        self.errors.push(format!(
                            "wl_data_device.start_drag of source {source} which is not live"
                        ));
                    }
                    if let Some(running) = self.started_source {
                        self.errors.push(format!(
                            "wl_data_device.start_drag while source {running} still drags"
                        ));
                    }
                    self.started_source = Some(source);
                    self.start_drags
                        .push((source, origin, (icon != 0).then_some(icon), serial));
                }
                // wl_data_device.release
                (_, Some(Kind::DataDevice), 2) => self.destroyed(id, &mut out),
                // wl_data_offer.accept/receive/destroy/finish/set_actions
                (_, Some(Kind::DataOffer), opcode) => {
                    if self.dead_offers.contains(&id) {
                        self.errors.push(format!(
                            "wl_data_offer@{id}: request {opcode} after destroy"
                        ));
                    } else if opcode == 2 {
                        self.live_offers.remove(&id);
                        self.dead_offers.insert(id);
                        self.offer_destroys.push(id);
                        self.destroyed(id, &mut out);
                    } else if opcode == 0 {
                        let (mime, _) = read_string(data, at + 8 + 4);
                        let serial = arg(0);
                        self.offer_accepts
                            .push((id, serial, (!mime.is_empty()).then_some(mime)));
                    } else if opcode == 1 {
                        let (mime, _) = read_string(data, at + 8);
                        self.offer_receives.push((id, mime.clone()));
                        match fds.pop_front() {
                            Some(fd) => {
                                let payload = self
                                    .receive_payloads
                                    .get(&mime)
                                    .cloned()
                                    .unwrap_or_default();
                                // a separate thread: a large payload must not
                                // stall the fake's writer while the bridge
                                // reads it (its reader thread is this one)
                                std::thread::spawn(move || {
                                    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                                    let mut offset = 0;
                                    while offset < payload.len() {
                                        let n = unsafe {
                                            libc::write(
                                                fd.as_raw_fd(),
                                                payload[offset..].as_ptr().cast(),
                                                payload.len() - offset,
                                            )
                                        };
                                        if n > 0 {
                                            offset += n as usize;
                                            continue;
                                        }
                                        let e = std::io::Error::last_os_error();
                                        if e.kind() == std::io::ErrorKind::Interrupted {
                                            continue;
                                        }
                                        break;
                                    }
                                });
                            }
                            None => self
                                .errors
                                .push(format!("wl_data_offer@{id}: receive without an fd")),
                        }
                    } else if opcode == 3 {
                        self.offer_finishes.push(id);
                    } else if opcode == 4 {
                        self.offer_actions.push((id, arg(0), arg(1)));
                    } else {
                        self.errors
                            .push(format!("wl_data_offer@{id}: unknown request {opcode}"));
                    }
                }
                // wl_data_source.offer/destroy/set_actions
                (_, Some(Kind::DataSource), 0) => {
                    let (mime, _) = read_string(data, at + 8);
                    self.source_offers.push((id, mime));
                }
                (_, Some(Kind::DataSource), 1) => {
                    self.live_sources.remove(&id);
                    self.source_destroys.push(id);
                    if self.started_source == Some(id) {
                        self.started_source = None;
                    }
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::DataSource), 2) => {
                    self.source_action_sets.push((id, arg(0)));
                }
                (_, Some(Kind::DataSource), _) => {}
                // zwp_pointer_constraints_v1.lock_pointer(new_id, surface, pointer, region, lifetime)
                (_, Some(Kind::PointerConstraints), 1) => {
                    self.objects.insert(arg(0), Kind::LockedPointer);
                    self.locked_pointer_ids.push(arg(0));
                    self.lock_pointers.push((arg(1), arg(2), arg(4)));
                }
                // confine_pointer(new_id, surface, pointer, region, lifetime)
                (_, Some(Kind::PointerConstraints), 2) => {
                    let (new, surface, region) = (arg(0), arg(1), arg(3));
                    if !self
                        .objects
                        .get(&surface)
                        .is_some_and(|k| *k == Kind::Surface)
                    {
                        self.errors
                            .push(format!("confine_pointer on destroyed wl_surface@{surface}"));
                    }
                    let rects = (region != 0)
                        .then(|| self.regions.get(&region).cloned().unwrap_or_default());
                    self.confines.push(Confinement {
                        id: new,
                        surface,
                        region: rects,
                        lifetime: arg(4),
                    });
                    self.confined.insert(new);
                    self.objects.insert(new, Kind::Confined);
                }
                (_, Some(Kind::Confined), 0) => {
                    self.confined.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::Confined), 1) => {}
                (_, Some(Kind::PointerConstraints), 0) => self.destroyed(id, &mut out),
                // locked_pointer.destroy/set_cursor_position_hint/set_region
                (_, Some(Kind::LockedPointer), 0) => self.destroyed(id, &mut out),
                (_, Some(Kind::LockedPointer), 1) => {
                    let fixed = |w: u32| f64::from(w as i32) / 256.0;
                    self.hints.push((id, fixed(arg(0)), fixed(arg(1))));
                }
                (_, Some(Kind::LockedPointer), 2) => {}
                // zwp_relative_pointer_manager_v1.get_relative_pointer(new_id, pointer)
                (_, Some(Kind::RelativeManager), 1) => {
                    self.objects.insert(arg(0), Kind::RelativePointer);
                    self.relative_pointers.push((arg(0), arg(1)));
                }
                (_, Some(Kind::RelativeManager), 0) => self.destroyed(id, &mut out),
                (_, Some(Kind::RelativePointer), 0) => self.destroyed(id, &mut out),
                (_, Some(Kind::Region), 1) => {
                    self.regions.entry(id).or_default().push((
                        arg(0) as i32,
                        arg(1) as i32,
                        arg(2) as i32,
                        arg(3) as i32,
                    ));
                }
                (_, Some(Kind::Region), 0) => {
                    self.regions.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, Some(Kind::Positioner), 1) => {
                    let p = self.positioners.entry(id).or_default();
                    p.size = (arg(0) as i32, arg(1) as i32);
                }
                (_, Some(Kind::Positioner), 2) => {
                    let p = self.positioners.entry(id).or_default();
                    p.anchor_rect = (arg(0) as i32, arg(1) as i32, arg(2) as i32, arg(3) as i32);
                }
                (_, Some(Kind::Positioner), 6) => {
                    let p = self.positioners.entry(id).or_default();
                    p.offset = (arg(0) as i32, arg(1) as i32);
                }
                (_, Some(Kind::Positioner), 0) => {
                    self.positioners.remove(&id);
                    self.destroyed(id, &mut out);
                }
                (_, _, _) if self.dead_gtk.contains(&id) => {
                    self.errors
                        .push(format!("gtk_surface1@{id}: request after release"));
                }
                _ => {
                    if id != 1 && !self.objects.contains_key(&id) {
                        self.errors
                            .push(format!("request {opcode} on destroyed object @{id}"));
                    }
                }
            }
            at += size;
        }
        (at, out)
    }
}

/// The six nullable strings of `gtk_surface1.set_dbus_properties`, in the
/// protocol's order, read at message offset `at`.
fn gtk_properties(data: &[u8], at: usize) -> [Option<String>; 6] {
    let word = |off: usize| u32::from_ne_bytes(data[off..off + 4].try_into().unwrap());
    let mut off = at + 8;
    let mut out = [None, None, None, None, None, None];
    for slot in &mut out {
        let len = word(off) as usize;
        off += 4;
        if len > 0 {
            let end = off + len - 1;
            if end <= data.len() {
                *slot = Some(String::from_utf8_lossy(&data[off..end]).into_owned());
            }
            off += len.div_ceil(4) * 4;
        }
    }
    out
}

/// Reads requests from `sock`, collecting the file descriptors the client
/// sent with them (SCM_RIGHTS).
fn recvmsg(sock: &UnixStream, buf: &mut [u8], fds: &mut VecDeque<RawFd>) -> std::io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut control = [0u8; 128];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len();
    let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(std::io::Error::other("ancillary data truncated"));
    }
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    while !cmsg.is_null() {
        unsafe {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                let len = ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<RawFd>();
                for i in 0..len {
                    fds.push_back(*data.add(i));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok(n as usize)
}

/// Writes `out` to `sock` and sends `fd` with it (SCM_RIGHTS).
fn sendmsg(sock: &UnixStream, out: &[u8], fd: RawFd) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: out.as_ptr().cast_mut().cast(),
        iov_len: out.len(),
    };
    let mut control = [0u8; 64];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize };
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
        *libc::CMSG_DATA(cmsg).cast::<RawFd>() = fd;
    }
    loop {
        let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, 0) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        return Ok(());
    }
}

/// The compositor end of a Wayland connection, on a thread of its own, acting as mutter as far as [`Books`] goes.
pub(super) struct FakeMutter {
    books: Arc<Mutex<Books>>,
    sock: UnixStream,
    /// The socket events to the client are written on, shared with the
    /// reading thread so a test's event and a reply cannot interleave.
    writer: Arc<Mutex<UnixStream>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeMutter {
    /// A fake mutter (`mutter`: it announces `gtk_shell1`) whose Xwayland
    /// waits on the numbers `waiting`, and the client end of its connection.
    /// `activation`: announce `xdg_activation_v1`; `manager_first`: announce
    /// `wl_data_device_manager` before `wl_seat` (the globals arrive in
    /// either order).
    fn start_with(
        mutter: bool,
        waiting: impl IntoIterator<Item = u32>,
        activation: bool,
        manager_first: bool,
        wm_base_version: u32,
    ) -> (FakeMutter, UnixStream) {
        let (client, server) = UnixStream::pair().unwrap();
        let books = Arc::new(Mutex::new(Books {
            waiting: waiting.into_iter().collect(),
            next_server_id: 0xff00_0000,
            manager_first,
            wm_base_version,
            bounds: Some((1280, 688)),
            capabilities: Some(vec![1, 2, 3, 4]),
            ..Books::default()
        }));
        let writer = Arc::new(Mutex::new(server.try_clone().unwrap()));
        let (b, sock, w) = (books.clone(), server.try_clone().unwrap(), writer.clone());
        let thread = std::thread::spawn(move || {
            let mut pending = Vec::new();
            let mut pending_fds = VecDeque::new();
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let n = match recvmsg(&sock, &mut buf, &mut pending_fds) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                pending.extend_from_slice(&buf[..n]);
                let (used, out) =
                    b.lock()
                        .unwrap()
                        .handle(&pending, mutter, activation, &mut pending_fds);
                pending.drain(..used);
                if !out.is_empty() {
                    let Ok(mut out_sock) = w.lock() else {
                        return;
                    };
                    if out_sock.write_all(&out).is_err() {
                        return;
                    }
                }
            }
        });
        (
            FakeMutter {
                books,
                sock: server,
                writer,
                thread: Some(thread),
            },
            client,
        )
    }

    pub(super) fn books(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap()
    }

    /// The books themselves, for a test hook that reads them while the bridge runs.
    pub(super) fn books_handle(&self) -> Arc<Mutex<Books>> {
        self.books.clone()
    }

    /// Sends events to the bridge as mutter would. (Tests call this when no
    /// request of the bridge is being answered; the fake's reader thread is
    /// then waiting.)
    fn send(&self, out: &[u8]) {
        self.writer.lock().unwrap().write_all(out).unwrap();
    }

    /// Sends an event (object, opcode, arguments) from the fake compositor.
    pub(super) fn send_event(&self, object: u32, opcode: u16, args: &[u8]) {
        self.send(&message(object, opcode, args));
    }

    /// The frame callbacks kept (`Books::hold_frames`) are done now, as mutter
    /// emits them after the paint; returns how many.
    pub(super) fn release_frames(&self) -> usize {
        let held = std::mem::take(&mut self.books().held_frames);
        for (callback, _) in &held {
            self.send(&message(*callback, 0, &0u32.to_ne_bytes()));
        }
        held.len()
    }

    /// Every committed `wp_presentation_feedback` gets `presented` at
    /// CLOCK_MONOTONIC `us` with the refresh interval `refresh_ns` (or
    /// `discarded` when `us` is None); returns how many.
    pub(super) fn present(&self, us: Option<u64>, refresh_ns: u32) -> usize {
        let fed = {
            let mut b = self.books();
            let fed = std::mem::take(&mut b.feedbacks);
            for (f, _) in &fed {
                b.objects.remove(f);
            }
            fed
        };
        for (f, _) in &fed {
            match us {
                Some(us) => {
                    let sec = us / 1_000_000;
                    let mut a = ((sec >> 32) as u32).to_ne_bytes().to_vec();
                    a.extend_from_slice(&(sec as u32).to_ne_bytes());
                    a.extend_from_slice(&(((us % 1_000_000) * 1000) as u32).to_ne_bytes());
                    a.extend_from_slice(&refresh_ns.to_ne_bytes());
                    a.extend_from_slice(&0u32.to_ne_bytes());
                    a.extend_from_slice(&0u32.to_ne_bytes());
                    a.extend_from_slice(&0u32.to_ne_bytes());
                    self.send(&message(*f, 1, &a));
                }
                None => self.send(&message(*f, 2, &[])),
            }
            self.send(&message(1, 1, &f.to_ne_bytes()));
        }
        fed.len()
    }

    /// `xdg_toplevel.configure` for `toplevel`, with the `xdg_surface.configure`
    /// serial that follows it.
    pub(super) fn toplevel_configure(
        &self,
        toplevel: u32,
        xdg: u32,
        width: i32,
        height: i32,
        states: &[u32],
    ) {
        let mut args = width.to_ne_bytes().to_vec();
        args.extend_from_slice(&height.to_ne_bytes());
        args.extend_from_slice(&((states.len() * 4) as u32).to_ne_bytes());
        for state in states {
            args.extend_from_slice(&state.to_ne_bytes());
        }
        self.send_event(toplevel, 0, &args);
        let serial = {
            let mut books = self.books();
            books.serial += 1;
            let serial = books.serial;
            books.configures.push((xdg, serial));
            serial
        };
        self.send_event(xdg, 0, &serial.to_ne_bytes());
    }

    /// `xdg_popup.configure` for `popup` at `(x, y)`, `width`x`height`.
    pub(super) fn popup_configure(&self, popup: u32, x: i32, y: i32, width: i32, height: i32) {
        let mut args = x.to_ne_bytes().to_vec();
        args.extend_from_slice(&y.to_ne_bytes());
        args.extend_from_slice(&width.to_ne_bytes());
        args.extend_from_slice(&height.to_ne_bytes());
        self.send_event(popup, 0, &args);
    }

    /// `xdg_popup.repositioned` (xdg-shell v3).
    pub(super) fn popup_repositioned(&self, popup: u32, token: u32) {
        self.send_event(popup, 2, &token.to_ne_bytes());
    }

    /// `zwp_locked_pointer_v1.locked` (or `unlocked`) for `object`.
    pub(super) fn lock_event(&self, object: u32, locked: bool) {
        self.send_event(object, u16::from(!locked), &[]);
    }

    /// `zwp_relative_pointer_v1.relative_motion` for `object`, the accelerated
    /// and unaccelerated deltas both `(dx, dy)`.
    pub(super) fn relative_motion(&self, object: u32, dx: f64, dy: f64) {
        let fixed = |v: f64| ((v * 256.0).round() as i32).to_ne_bytes();
        let mut a = Vec::new();
        a.extend_from_slice(&0u32.to_ne_bytes());
        a.extend_from_slice(&0u32.to_ne_bytes());
        for v in [dx, dy, dx, dy] {
            a.extend_from_slice(&fixed(v));
        }
        self.send_event(object, 0, &a);
    }

    /// `wl_data_device.data_offer`: a new offer, its id.
    pub(super) fn data_offer(&self, device: u32) -> u32 {
        let id = {
            let mut books = self.books();
            let id = books.next_server_id;
            books.next_server_id += 1;
            books.objects.insert(id, Kind::DataOffer);
            books.live_offers.insert(id);
            books.data_offers.push(id);
            id
        };
        self.send(&message(device, 0, &id.to_ne_bytes()));
        id
    }

    /// `wl_data_offer.offer`.
    pub(super) fn offer_mime(&self, offer: u32, mime: &str) {
        self.send(&message(offer, 0, &string(mime)));
    }

    /// `wl_data_offer.source_actions`.
    pub(super) fn offer_source_actions(&self, offer: u32, actions: u32) {
        self.send(&message(offer, 1, &actions.to_ne_bytes()));
    }

    /// `wl_data_offer.action`.
    pub(super) fn offer_action(&self, offer: u32, action: u32) {
        self.send(&message(offer, 2, &action.to_ne_bytes()));
    }

    /// `wl_data_device.enter`.
    pub(super) fn enter(
        &self,
        device: u32,
        serial: u32,
        surface: u32,
        x: f64,
        y: f64,
        offer: Option<u32>,
    ) {
        let mut args = serial.to_ne_bytes().to_vec();
        args.extend_from_slice(&surface.to_ne_bytes());
        args.extend_from_slice(&((x * 256.0) as i32).to_ne_bytes());
        args.extend_from_slice(&((y * 256.0) as i32).to_ne_bytes());
        args.extend_from_slice(&offer.unwrap_or(0).to_ne_bytes());
        self.send(&message(device, 1, &args));
    }

    /// `wl_data_device.motion`.
    pub(super) fn motion(&self, device: u32, time: u32, x: f64, y: f64) {
        let mut args = time.to_ne_bytes().to_vec();
        args.extend_from_slice(&((x * 256.0) as i32).to_ne_bytes());
        args.extend_from_slice(&((y * 256.0) as i32).to_ne_bytes());
        self.send(&message(device, 3, &args));
    }

    /// `wl_data_device.leave`.
    pub(super) fn leave(&self, device: u32) {
        self.send(&message(device, 2, &[]));
    }

    /// `wl_data_device.drop`.
    pub(super) fn drop_offer(&self, device: u32) {
        self.send(&message(device, 4, &[]));
    }

    /// `wl_data_device.selection`.
    pub(super) fn selection(&self, device: u32, offer: Option<u32>) {
        self.send(&message(device, 5, &offer.unwrap_or(0).to_ne_bytes()));
    }

    /// `wl_data_source.target`: the mime type a target accepts, or NULL.
    pub(super) fn source_target(&self, source: u32, mime: Option<&str>) {
        let a = mime.map_or_else(|| 0u32.to_ne_bytes().to_vec(), string);
        self.send_event(source, 0, &a);
    }

    /// `wl_data_source.action`.
    pub(super) fn source_action(&self, source: u32, action: u32) {
        self.send_event(source, 5, &action.to_ne_bytes());
    }

    /// `wl_data_source.send`: `mime` with `fd` as its index in the
    /// message's descriptors.
    pub(super) fn source_send(&self, source: u32, mime: &str, fd: RawFd) {
        let mut a = string(mime);
        a.extend_from_slice(&0u32.to_ne_bytes());
        let msg = message(source, 1, &a);
        sendmsg(&self.writer.lock().unwrap(), &msg, fd).unwrap();
    }

    /// `wl_data_source.cancelled`.
    pub(super) fn source_cancelled(&self, source: u32) {
        self.send_event(source, 2, &[]);
    }

    /// `wl_data_source.dnd_drop_performed`.
    #[allow(dead_code)]
    pub(super) fn source_drop_performed(&self, source: u32) {
        self.send_event(source, 3, &[]);
    }

    /// `wl_data_source.dnd_finished`.
    #[allow(dead_code)]
    pub(super) fn source_finished(&self, source: u32) {
        self.send_event(source, 4, &[]);
    }
}

impl Drop for FakeMutter {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A reverse thread's state on a real X server and a fake mutter, and an X client whose windows it shows.
pub(super) struct Bed {
    pub state: State,
    pub queue: EventQueue<State>,
    pub qh: QueueHandle<State>,
    _pings: EventQueue<Pinger>,
    pub wl: WlConnection,
    pub mutter: FakeMutter,
    /// The client whose windows are shown.
    pub client: RustConnection,
    pub root: Window,
    _xvfb: crate::xvfb::tests::TestXvfb,
}

impl Bed {
    /// `mutter`: the fake announces `gtk_shell1`; GNOME's Xwayland waits on the numbers `waiting`. None where
    /// there is no Xvfb.
    pub(super) fn new(mutter: bool, waiting: impl IntoIterator<Item = u32>) -> Option<Bed> {
        Self::with_options(mutter, waiting, true, false)
    }

    /// [`Bed::new`] without the compositor's `xdg_activation_v1` global.
    pub(super) fn without_activation() -> Option<Bed> {
        Self::with_options(false, [], false, false)
    }

    /// [`Bed::new`] with `wl_data_device_manager` announced before `wl_seat`
    /// when `manager_first`.
    pub(super) fn new_ordered(
        mutter: bool,
        waiting: impl IntoIterator<Item = u32>,
        manager_first: bool,
    ) -> Option<Bed> {
        Self::with_options(mutter, waiting, true, manager_first)
    }

    fn with_options(
        mutter: bool,
        waiting: impl IntoIterator<Item = u32>,
        activation: bool,
        manager_first: bool,
    ) -> Option<Bed> {
        Self::with_wm_base_version(mutter, waiting, activation, manager_first, 6)
    }

    /// [`Bed::new`] for a test that needs `wp_cursor_shape_manager_v1` (P2: the
    /// cursor over a window that is not alive); every bed's fake announces it.
    pub(super) fn with_cursor_shape() -> Option<Bed> {
        Self::with_wm_base_version(false, [], true, false, 6)
    }

    /// [`Bed::new`] with the fake compositor's xdg_wm_base at `wm_base_version`
    /// (2: no `suspended`, no popup reposition).
    fn with_wm_base_version(
        mutter: bool,
        waiting: impl IntoIterator<Item = u32>,
        activation: bool,
        manager_first: bool,
        wm_base_version: u32,
    ) -> Option<Bed> {
        Self::build(
            mutter,
            waiting,
            activation,
            manager_first,
            wm_base_version,
            false,
            true,
        )
    }

    /// [`Bed::new`] with the compositor's `wp_presentation` (mutter's), whose
    /// feedback the test answers with [`FakeMutter::present`].
    pub(super) fn with_presentation(mutter: bool) -> Option<Bed> {
        Self::build(mutter, [], true, false, 6, true, true)
    }

    /// [`Bed::new`] with a compositor that has no `wp_viewporter`: the
    /// bridge's surfaces then have no viewport (their buffers are the
    /// surface, buffer scale 1).
    pub(super) fn without_viewporter() -> Option<Bed> {
        Self::build(true, [], true, false, 6, false, false)
    }

    fn build(
        mutter: bool,
        waiting: impl IntoIterator<Item = u32>,
        activation: bool,
        manager_first: bool,
        wm_base_version: u32,
        presentation: bool,
        viewporter: bool,
    ) -> Option<Bed> {
        let xvfb = crate::xvfb::tests::TestXvfb::start()?;
        let x = xvfb.connect();
        x.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let devs = create_master(&x).expect("the reverse master");
        let (fake, sock) =
            FakeMutter::start_with(mutter, waiting, activation, manager_first, wm_base_version);
        fake.books().presentation = presentation;
        fake.books().no_viewporter = !viewporter;
        let wl = WlConnection::from_socket(sock).unwrap();
        let mut queue = wl.new_event_queue::<State>();
        let qh = queue.handle();
        // (nobody reads the ping queue: the fake sends no ping)
        let pings = wl.new_event_queue::<Pinger>();
        wl.display().get_registry(&qh, ());
        let display = xvfb.display.trim_start_matches(':').parse().unwrap();
        let mut state = new_state(
            x,
            0,
            qh.clone(),
            pings.handle(),
            wl.clone(),
            display,
            devs,
            PathBuf::from("/nonexistent/Xauthority"),
            false,
            None,
            false,
            false,
            false,
            Box::new(|_| {}),
            [0; 16],
        )
        .expect("the reverse thread's state");
        // its own tokens: the tests run in parallel and none may hand a token
        // to another test's client slot
        state.tray_tokens = Arc::new(crate::xvfb::tray::tokens::Store::new(
            std::time::Instant::now,
        ));
        queue.roundtrip(&mut state).unwrap();
        queue.roundtrip(&mut state).unwrap();
        let client = xvfb.connect();
        let root = client.setup().roots[0].root;
        Some(Bed {
            state,
            queue,
            qh,
            _pings: pings,
            wl,
            mutter: fake,
            client,
            root,
            _xvfb: xvfb,
        })
    }

    /// [`Bed::new`] on -engine xwayland -showwindows: a rootful Xwayland on the bridge's own compositor, its seat
    /// made by `showwindows_seat` before it started (pointer only, entered at the screen centre), the seat's
    /// devices wired to the reverse master and the desktop's pointer routed through the seat, as `run` does
    /// (`seatwiring`, `seatroute`). None where Xwayland is not installed; an installed one must start and wire.
    pub(super) fn on_xwayland() -> Option<Bed> {
        Self::on_xwayland_as(false)
    }

    /// [`Bed::on_xwayland`] with the fake compositor `mutter` as in [`Bed::new`] (gtk_shell1 announced).
    pub(super) fn on_xwayland_as(mutter: bool) -> Option<Bed> {
        let (xvfb, n) = crate::xvfb::tests::TestXvfb::start_xwayland_showwindows()?;
        let x = xvfb.connect();
        x.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let devs = create_master(&x).expect("the reverse master");
        let (fake, sock) = FakeMutter::start_with(mutter, [], true, false, 6);
        let wl = WlConnection::from_socket(sock).unwrap();
        let mut queue = wl.new_event_queue::<State>();
        let qh = queue.handle();
        let pings = wl.new_event_queue::<Pinger>();
        wl.display().get_registry(&qh, ());
        let display = xvfb.display.trim_start_matches(':').parse().unwrap();
        let mut state = new_state(
            x,
            0,
            qh.clone(),
            pings.handle(),
            wl.clone(),
            display,
            devs,
            PathBuf::from("/nonexistent/Xauthority"),
            false,
            None,
            false,
            false,
            true,
            Box::new(|_| {}),
            [0; 16],
        )
        .expect("the reverse thread's state");
        state.tray_tokens = Arc::new(crate::xvfb::tray::tokens::Store::new(
            std::time::Instant::now,
        ));
        // as `run`: before the registry's binds
        let seat = xvfb.seat().expect("the compositor's seat");
        let root = state.root;
        crate::xvfb::seatwiring::select_hierarchy(&state.x, root).expect("XI_HierarchyChanged");
        state.seat_route = Some(super::seatroute::SeatRoute::new(seat.clone()));
        state.engine_seat = Some((seat, n));
        state.rewire(None);
        queue.roundtrip(&mut state).unwrap();
        queue.roundtrip(&mut state).unwrap();
        let client = xvfb.connect();
        let root = client.setup().roots[0].root;
        let mut bed = Bed {
            state,
            queue,
            qh,
            _pings: pings,
            wl,
            mutter: fake,
            client,
            root,
            _xvfb: xvfb,
        };
        // Xwayland made its devices before it reported its display; they go
        // on the reverse master as the hierarchy events come
        let start = std::time::Instant::now();
        while !bed.state.seat_route.as_ref().is_some_and(|r| r.wired()) {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "the seat's devices were wired"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            bed.state.x.sync().unwrap();
            bed.turn();
            bed.state.rewire(None);
        }
        Some(bed)
    }

    /// [`Bed::new`] with the bridge's decorations on: a framed window gets its header and shadow (`chrome`), as
    /// under a real session (the painter is loaded here; None where cairo or pango is missing).
    pub(super) fn framed(mutter: bool) -> Option<Bed> {
        let mut bed = Bed::new(mutter, [])?;
        bed.state.decorations = true;
        bed.state.decor = crate::xvfb::decor::Painter::load(false).ok();
        bed.state.announce_wm().unwrap();
        Some(bed)
    }

    /// Another connection to the bed's X server (another X client, or the reverse thread's second one).
    pub(super) fn connect(&self) -> RustConnection {
        self._xvfb.connect()
    }

    /// The bed's X server's process id.
    pub(super) fn engine_pid(&self) -> u32 {
        self._xvfb.pid()
    }

    /// One pass of the reverse thread's loop (`run`): the X events, the compositor's, and what they leave to do.
    pub(super) fn turn(&mut self) {
        // (first, as the loop: the generated entries due)
        self.state.pending_entries_due();
        // (the core crossings' fixer as the loop runs it: off unless a test puts one on)
        self.state.crossing.refresh(&self.state.x);
        while let Some((ev, seq)) = self.state.x.poll_for_event_with_sequence().unwrap() {
            self.state.x_event(ev, seq, &self.qh);
        }
        self.state.flush_initial_commits();
        self.state.crossing.flush(&self.state.x);
        self.state.axes_due();
        self.queue.dispatch_pending(&mut self.state).unwrap();
        self.state.after_dispatch(&self.qh);
        while let Some((ev, seq)) = self.state.x.poll_for_event_with_sequence().unwrap() {
            self.state.x_event(ev, seq, &self.qh);
        }
        self.state.crossing.flush(&self.state.x);
        self.state.first_frames_sized();
        self.state.dnd_tick();
        self.state.xsel_pump();
        // (the loop's deadlines that tests rely on)
        self.state.early_entries_due();
        // (as the loop: what its reads pulled in is worked before the flush,
        // which is where the poll would wait)
        while let Some((ev, seq)) = self.state.x.poll_for_event_with_sequence().unwrap() {
            self.state.x_event(ev, seq, &self.qh);
        }
        // (as the loop: a map those reads pulled in)
        self.state.flush_initial_commits();
        self.state.crossing.flush(&self.state.x);
        self.state.x.flush().unwrap();
        self.wl.flush().unwrap();
    }

    /// The X events the bridge has read, worked as `turn` works them, and nothing else (no Wayland dispatch, no
    /// flush): what a map's own handling sends by itself.
    pub(super) fn x_events_only(&mut self) {
        while let Some((ev, seq)) = self.state.x.poll_for_event_with_sequence().unwrap() {
            self.state.x_event(ev, seq, &self.qh);
        }
    }

    /// Until the client's requests are done, the bridge has worked their events, and the fake mutter has handled
    /// what the bridge sent and the bridge has worked its answers.
    pub(super) fn settle(&mut self) {
        self.client.sync().unwrap();
        // the bridge's own events: its X connection has read them once it waited for a reply
        self.state.x.sync().unwrap();
        for _ in 0..3 {
            self.turn();
            self.queue.roundtrip(&mut self.state).unwrap();
        }
        self.turn();
    }

    /// A window of the client at `x`,`y` (outer size `w`x`h`), mapped; override-redirect if `or`; with the
    /// `_NET_WM_STATE` atoms `state` before the map.
    pub(super) fn window(
        &self,
        (x, y, w, h): (i16, i16, u16, u16),
        or: bool,
        state: &[u32],
    ) -> Window {
        let c = &self.client;
        let id = c.generate_id().unwrap();
        c.create_window(
            0,
            id,
            self.root,
            x,
            y,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(u32::from(or)),
        )
        .unwrap();
        if !state.is_empty() {
            let net_wm_state = self.atom(b"_NET_WM_STATE");
            c.change_property32(
                PropMode::REPLACE,
                id,
                net_wm_state,
                x11rb::protocol::xproto::AtomEnum::ATOM,
                state,
            )
            .unwrap();
        }
        c.map_window(id).unwrap();
        id
    }

    /// Sets one of a window's text properties as GTK's GApplication support
    /// does (`UTF8_STRING`).
    pub(super) fn set_property(&self, w: Window, name: &[u8], value: &[u8]) {
        let atom = self.atom(name);
        let utf8 = self.atom(b"UTF8_STRING");
        self.client
            .change_property8(PropMode::REPLACE, w, atom, utf8, value)
            .unwrap();
    }

    pub(super) fn atom(&self, name: &[u8]) -> u32 {
        self.client
            .intern_atom(false, name)
            .unwrap()
            .reply()
            .unwrap()
            .atom
    }

    /// The client's `_NET_WM_STATE` request for `w` (EWMH: to the root), as GTK and Qt send it.
    pub(super) fn ask_state(&self, w: Window, action: u32, first: u32, second: u32) {
        let ev = ClientMessageEvent::new(
            32,
            w,
            self.atom(b"_NET_WM_STATE"),
            [action, first, second, 1, 0],
        );
        self.client
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
    }

    /// The client's `_GTK_SHOW_WINDOW_MENU` for `w` (GTK 3's CSD title bar),
    /// at X root `(x_root, y_root)`.
    pub(super) fn gtk_show_window_menu(&self, w: Window, x_root: i32, y_root: i32) {
        let ev = ClientMessageEvent::new(
            32,
            w,
            self.atom(b"_GTK_SHOW_WINDOW_MENU"),
            [0, x_root as u32, y_root as u32, 0, 0],
        );
        self.client
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
    }

    /// The client's `_NET_ACTIVE_WINDOW` request for `w` (source indication
    /// `source`, X timestamp `x_time`).
    pub(super) fn activate(&self, w: Window, source: u32, x_time: u32) {
        let ev = ClientMessageEvent::new(
            32,
            w,
            self.atom(b"_NET_ACTIVE_WINDOW"),
            [source, x_time, 0, 0, 0],
        );
        self.client
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
    }

    /// The client's `_NET_WM_MOVERESIZE` request for `w`, with `direction`
    /// (`11` is `_NET_WM_MOVERESIZE_CANCEL`).
    pub(super) fn moveresize(&self, w: Window, direction: u32, button: u32) {
        let ev = ClientMessageEvent::new(
            32,
            w,
            self.atom(b"_NET_WM_MOVERESIZE"),
            [10, 10, direction, button, 1],
        );
        self.client
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
    }

    /// The window has painted its first frame (a popup's parent must have one).
    pub(super) fn painted(&mut self, w: Window) {
        let s = self.state.windows.get_mut(&w).expect("shown");
        s.frames = 1;
        s.commit_hold.clear();
    }

    /// The client drew `w` (`DamageNotify` on its DAMAGE object), as the X
    /// server reports it: the content may commit once its size is right.
    pub(super) fn damaged(&mut self, w: Window) {
        if let Some(s) = self.state.windows.get_mut(&w) {
            s.commit_hold.damaged();
            s.dirty = true;
        }
    }

    /// The window `w` is shown on: its popup parent, or None for a toplevel; panics if it is not shown.
    pub(super) fn parent_of(&self, w: Window) -> Option<Window> {
        match &self.state.windows.get(&w).expect("shown").role {
            Role::Popup { parent, .. } => Some(*parent),
            _ => None,
        }
    }

    /// Whether every shown popup touches its parent where its positioner put it (mutter keeps no other).
    pub(super) fn popups_touch_their_parents(&self) -> bool {
        let s = &self.state;
        s.popups.iter().all(|p| {
            let shown = &s.windows[p];
            let Role::Popup { parent, at, .. } = shown.role else {
                return true;
            };
            let (lw, lh) = s.logical_size(i32::from(shown.width), i32::from(shown.height));
            surfaces::popup_touches_parent(
                (at.0, at.1, lw, lh),
                s.surface_logical(&s.windows[&parent]),
            )
        })
    }

    /// Resizes the client's window `w`.
    pub(super) fn resize(&self, w: Window, width: u32, height: u32) {
        self.client
            .configure_window(w, &ConfigureWindowAux::new().width(width).height(height))
            .unwrap();
    }
}

pub(super) mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use surfaces::SURFACE_ID_FLOOR;
    use wayland_client::Proxy as _;

    use crate::util::wire;

    thread_local! {
        static FAKE_MS: Cell<u64> = const { Cell::new(0) };
    }

    /// A clock the commit holds read, advanced by [`advance`].
    fn fake_clock() -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(Instant::now) + Duration::from_millis(FAKE_MS.with(Cell::get))
    }

    fn advance(ms: u64) {
        FAKE_MS.with(|c| c.set(c.get() + ms));
    }

    fn use_fake_clock(bed: &mut Bed) {
        bed.state.commit_clock = fake_clock;
        bed.state.ping_clock = fake_clock;
        bed.state.tray_tokens = Arc::new(crate::xvfb::tray::tokens::Store::new(fake_clock));
    }

    /// GNOME's AppIndicator extension gives the tray `token` for the client
    /// that owns `w`; the fake mutter knows the desktop minted it.
    fn provide_token(bed: &Bed, client: u32, token: &str) {
        assert!(bed.state.tray_tokens.put(client, token));
        bed.mutter.books().external_tokens.insert(token.to_string());
    }

    /// A window on another X connection (another client), which the caller
    /// keeps open.
    fn other_window(bed: &Bed, (x, y, w, h): (i16, i16, u16, u16)) -> (RustConnection, Window) {
        let c = bed._xvfb.connect();
        let id = c.generate_id().unwrap();
        c.create_window(
            0,
            id,
            bed.root,
            x,
            y,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        c.map_window(id).unwrap();
        c.sync().unwrap();
        (c, id)
    }

    /// A WINDOW-list property on the root, as clients (wmctrl, pagers) read it.
    fn root_windows(bed: &Bed, name: &[u8]) -> Vec<Window> {
        let atom = bed.atom(name);
        bed.client
            .get_property(false, bed.root, atom, AtomEnum::WINDOW, 0, 1024)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default()
    }

    /// An ATOM-list property on the root, as clients read `_NET_SUPPORTED`.
    fn root_atoms(bed: &Bed, name: &[u8]) -> Vec<u32> {
        let atom = bed.atom(name);
        bed.client
            .get_property(false, bed.root, atom, AtomEnum::ATOM, 0, 1024)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default()
    }

    /// A pager request sent to the root, as wmctrl and xdotool send it.
    fn pager_request(bed: &Bed, name: &[u8], w: Window, data: [u32; 5]) {
        let ev = ClientMessageEvent::new(32, w, bed.atom(name), data);
        bed.client
            .send_event(
                false,
                bed.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
    }

    macro_rules! bed {
        ($mutter:expr, $waiting:expr) => {
            match Bed::new($mutter, $waiting) {
                Some(b) => b,
                None => {
                    eprintln!("skipped: no Xvfb here");
                    return;
                }
            }
        };
    }

    /// P1 helper: a toplevel of the client, mapped as production maps one
    /// (`ShowWindows` redirects every toplevel's content, MANUAL) and shown.
    /// `kind`: its `_NET_WM_WINDOW_TYPE`, set before the map (as a toolkit
    /// does), if any.
    fn shown_toplevel(
        bed: &mut Bed,
        (x, y, w, h): (i16, i16, u16, u16),
        kind: Option<&[u8]>,
    ) -> Window {
        let id = unmapped_window(bed, (x, y, w, h));
        if let Some(kind) = kind {
            set_window_type(bed, id, &[kind]);
        }
        bed.client.map_window(id).unwrap();
        redirect(bed, id);
        bed.settle();
        id
    }

    /// P1 helper: `w` is about to paint its first frame: it has painted
    /// nothing yet (the testbed's windows paint at their map) and nothing
    /// holds the frame.
    fn before_first_frame(bed: &mut Bed, w: Window) {
        let s = bed.state.windows.get_mut(&w).expect("shown");
        s.frames = 0;
        s.commit_hold = crate::xvfb::reverse::commithold::CommitHold::default();
    }

    /// P1 helper: the client draws the whole of `w` and the bridge paints it
    /// (`try_paint`; its first frame waits for a damage after its map, which
    /// this is).
    fn painted(bed: &mut Bed, w: Window) {
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0xffffff))
            .unwrap();
        let (width, height) = {
            let s = &bed.state.windows[&w];
            (s.width, s.height)
        };
        fill_rects(bed, w, gc, &[(0, 0, width, height)]);
        bed.client.free_gc(gc).unwrap();
        bed.settle();
    }

    /// P1 helper: every `xdg_toplevel.set_parent` the fake mutter took, as
    /// X windows: (whose toplevel, the parent it took).
    #[cfg(feature = "gnome")]
    fn parents_set(bed: &Bed) -> Vec<(Window, Option<Window>)> {
        let toplevels: Vec<(u32, Window)> = bed
            .state
            .windows
            .keys()
            .map(|w| (toplevel_of(bed, *w), *w))
            .collect();
        let xid = |id: u32| toplevels.iter().find(|(t, _)| *t == id).map(|(_, w)| *w);
        bed.mutter
            .books()
            .toplevel_parents
            .iter()
            .filter_map(|&(child, parent)| Some((xid(child)?, parent.and_then(xid))))
            .collect()
    }

    /// v_p1adopt: P1 gives a client's panels (UTILITY, TOOLBAR, DIALOG, MENU,
    /// or a modal window, with no `WM_TRANSIENT_FOR`) its main window as
    /// xdg_toplevel parent. A panel mapped before its main window has painted
    /// waited for one (`p1_waiting`): the main window's first frame then
    /// takes it, where before it was skipped in `show()` (`frames == 0`
    /// there) and nothing retried. The other order (the main window painted
    /// first) is unchanged. Mutation: remove the `self.p1_first_frame(w)`
    /// call at the end of `try_paint`'s first-frame branch (frame.rs): the
    /// panel never gets the parent.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_panel_mapped_before_its_main_window_is_painted_belongs_to_it_once_it_is() {
        let mut bed = bed!(true, []);
        let main = shown_toplevel(&mut bed, (20, 20, 200, 150), None);
        before_first_frame(&mut bed, main);
        let panel = shown_toplevel(
            &mut bed,
            (240, 20, 100, 100),
            Some(b"_NET_WM_WINDOW_TYPE_UTILITY"),
        );
        assert!(!bed.state.windows[&main].p1_grouped);
        assert!(bed.state.windows[&panel].p1_grouped, "a panel");
        // the main window has painted nothing: the panel waits for one
        assert_eq!(bed.state.windows[&main].frames, 0);
        assert!(bed.state.windows[&panel].p1_waiting);
        assert_eq!(bed.state.windows[&panel].parent, None);
        assert_eq!(parents_set(&bed), [], "no parent yet");
        bed.settle();
        assert!(bed.state.windows[&panel].p1_waiting, "still waiting");
        // the main window's first frame: the panel belongs to it now
        painted(&mut bed, main);
        assert_eq!(bed.state.windows[&main].frames, 1, "the first frame");
        assert!(!bed.state.windows[&panel].p1_waiting);
        assert_eq!(bed.state.windows[&panel].parent, Some(main));
        // (one set_parent, of the panel, on the main window's toplevel)
        let panel_toplevel = toplevel_of(&bed, panel);
        let main_toplevel = toplevel_of(&bed, main);
        assert_eq!(
            bed.mutter.books().toplevel_parents,
            [(panel_toplevel, Some(main_toplevel))],
            "the panel's toplevel has the main window's as parent"
        );
        // and it stays so
        painted(&mut bed, panel);
        painted(&mut bed, main);
        assert_eq!(bed.state.windows[&panel].parent, Some(main));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    /// v_p1adopt, the order today has: a main window already painted when the
    /// panel maps gives it its parent at the map (unchanged), and the main
    /// window's frames after the first change nothing.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_panel_mapped_after_its_main_window_has_painted_belongs_to_it_at_once() {
        let mut bed = bed!(true, []);
        let main = shown_toplevel(&mut bed, (20, 20, 200, 150), None);
        before_first_frame(&mut bed, main);
        painted(&mut bed, main);
        assert_eq!(bed.state.windows[&main].frames, 1);
        let panel = shown_toplevel(
            &mut bed,
            (240, 20, 100, 100),
            Some(b"_NET_WM_WINDOW_TYPE_UTILITY"),
        );
        assert!(bed.state.windows[&panel].p1_grouped);
        assert!(!bed.state.windows[&panel].p1_waiting);
        assert_eq!(bed.state.windows[&panel].parent, Some(main));
        assert_eq!(
            parents_set(&bed),
            [(panel, Some(main))],
            "the parent at the panel's map"
        );
        let set = bed.mutter.books().toplevel_parents.len();
        painted(&mut bed, main);
        assert_eq!(bed.state.windows[&main].frames, 2);
        assert_eq!(bed.mutter.books().toplevel_parents.len(), set, "no more");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn the_client_lists_follow_management_order_and_xs_stacking() {
        // W12: wmctrl -l, xdotool search and OBS find the shown windows;
        // _NET_CLIENT_LIST is management order, _NET_CLIENT_LIST_STACKING
        // bottom to top. Without the extension X's own stacking is the truth.
        let mut bed = bed!(false, []);
        bed.state.announce_wm().unwrap();
        assert!(root_windows(&bed, b"_NET_CLIENT_LIST").is_empty());
        let w1 = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let w2 = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST"), [w1, w2]);
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST_STACKING"), [w1, w2]);
        // a raise changes stacking only, not management order
        bed.client
            .configure_window(w1, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .unwrap();
        bed.settle();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST"), [w1, w2]);
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST_STACKING"), [w2, w1]);
        // hidden/destroyed goes; shown again is managed afresh at the end
        bed.client.unmap_window(w1).unwrap();
        bed.settle();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST"), [w2]);
        bed.client.map_window(w1).unwrap();
        bed.settle();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST"), [w2, w1]);
        // a popup is not a toplevel and stays out of both lists
        let popup = bed.window((60, 60, 80, 60), true, &[]);
        bed.settle();
        assert!(
            !root_windows(&bed, b"_NET_CLIENT_LIST").contains(&popup),
            "a popup is not a managed toplevel"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_extensions_true_stacking_list_is_the_stacking_list() {
        // W12/D10: with `Stacking` the desktop's true order is published, not
        // the hidden-first order `Restacked` needs for X hit testing
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        bed.state.announce_wm().unwrap();
        let w1 = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let w2 = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        let w3 = bed.window((60, 60, 200, 150), false, &[]);
        bed.settle();
        let sync = bed.state.sync.as_mut().unwrap();
        sync.available = true;
        sync.features = vec!["stacking".to_owned(), "restacked".to_owned()];
        sync.order = vec![w3, w2, w1];
        sync.stacking = vec![w2, w1, w3];
        let s = bed.state.sync.as_ref().unwrap();
        assert!(s.available);
        assert!(s.has("stacking"));
        assert_eq!(s.stacking, [w2, w1, w3]);
        assert_eq!(bed.state.client_stacking(&[w1, w2, w3]), [w2, w1, w3]);
        bed.state.publish_client_list();
        bed.state.x.sync().unwrap();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST"), [w1, w2, w3]);
        assert_eq!(
            root_windows(&bed, b"_NET_CLIENT_LIST_STACKING"),
            [w2, w1, w3]
        );
        // an older extension has only the hidden-first order; the list says so
        bed.state.sync.as_mut().unwrap().features = vec!["restacked".to_owned()];
        bed.state.publish_client_list();
        bed.state.x.sync().unwrap();
        assert_eq!(
            root_windows(&bed, b"_NET_CLIENT_LIST_STACKING"),
            [w3, w2, w1]
        );
    }

    #[cfg(feature = "gnome")]
    fn sync_features(bed: &mut Bed, features: &[&str]) {
        let sync = bed.state.sync.as_mut().expect("set_sync_scale first");
        sync.available = true;
        sync.on = true;
        sync.features = features.iter().map(|f| (*f).to_owned()).collect();
    }

    #[cfg(feature = "gnome")]
    fn sync_workspaces(bed: &mut Bed, n: usize) {
        use crate::xvfb::winsync::{Rect, WorkspaceInfo, Workspaces};
        let list = (0..n)
            .map(|i| WorkspaceInfo {
                name: format!("Workspace {}", i + 1),
                area: Rect::new(0, 0, 640, 480),
                monitors: vec![Rect::new(0, 0, 640, 480)],
            })
            .collect();
        bed.state.sync.as_mut().unwrap().workspaces = Some(Workspaces {
            active: 0,
            showing_desktop: None,
            list,
        });
    }

    #[cfg(feature = "gnome")]
    fn send_client_message(bed: &Bed, window: Window, atom: &[u8], data: [u32; 5]) {
        let ev = ClientMessageEvent::new(32, window, bed.atom(atom), data);
        bed.client
            .send_event(
                false,
                bed.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            )
            .unwrap();
        bed.client.flush().unwrap();
    }

    #[cfg(feature = "gnome")]
    fn state_atoms(bed: &Bed, w: Window) -> Vec<u32> {
        bed.client
            .get_property(false, w, bed.atom(b"_NET_WM_STATE"), AtomEnum::ATOM, 0, 64)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default()
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn workspaces_changed_asks_for_the_workspaces_and_publishes_their_root_and_window_properties() {
        use crate::xvfb::winsync::{self, Event, Request, WorkspaceInfo, Workspaces, st};

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["move-resize", "workspaces"]);
        // a MockExtension's WorkspacesChanged: the bridge asks GetWorkspaces
        bed.state.sync_event_from(Event::WorkspacesChanged(1));
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::GetWorkspaces)
        );
        // a longer workspace list was published before: D2 and D3 stay stale
        let d2 = bed.atom(b"_GTK_WORKAREAS_D2");
        let d3 = bed.atom(b"_GTK_WORKAREAS_D3");
        for atom in [d2, d3] {
            bed.client
                .change_property32(
                    PropMode::REPLACE,
                    bed.root,
                    atom,
                    AtomEnum::CARDINAL,
                    &[9, 9, 9, 9],
                )
                .unwrap();
        }
        bed.client.sync().unwrap();
        bed.state.sync.as_mut().unwrap().workspace_slots = 4;
        // its answer: two workspaces, the second on two monitors
        let ws = Workspaces {
            active: 0,
            showing_desktop: None,
            list: vec![
                WorkspaceInfo {
                    name: "First".into(),
                    area: winsync::Rect::new(0, 32, 1280, 688),
                    monitors: vec![winsync::Rect::new(0, 32, 1280, 688)],
                },
                WorkspaceInfo {
                    name: "Ünïcode".into(),
                    area: winsync::Rect::new(0, 0, 2304, 800),
                    monitors: vec![
                        winsync::Rect::new(0, 0, 1280, 800),
                        winsync::Rect::new(1280, 0, 1024, 800),
                    ],
                },
            ],
        };
        bed.state.sync_event_from(Event::Workspaces(ws.clone()));
        bed.state.x.sync().unwrap();
        let card = |name: &[u8]| -> Vec<u32> {
            bed.client
                .get_property(false, bed.root, bed.atom(name), AtomEnum::CARDINAL, 0, 64)
                .unwrap()
                .reply()
                .unwrap()
                .value32()
                .map(|v| v.collect())
                .unwrap_or_default()
        };
        assert_eq!(card(b"_NET_NUMBER_OF_DESKTOPS"), [2]);
        assert!(
            bed.client
                .get_property(
                    false,
                    bed.root,
                    bed.atom(b"_NET_CURRENT_DESKTOP"),
                    AtomEnum::ANY,
                    0,
                    4
                )
                .unwrap()
                .reply()
                .unwrap()
                .value32()
                .is_none_or(|mut v| v.next().is_none()),
            "mutter leaves _NET_CURRENT_DESKTOP unset until the first switch"
        );
        assert_eq!(
            card(b"_NET_WORKAREA"),
            [0, 32, 1280, 688, 0, 0, 2304, 800],
            "one rectangle per workspace"
        );
        assert_eq!(card(b"_GTK_WORKAREAS_D0"), [0, 32, 1280, 688]);
        assert_eq!(
            card(b"_GTK_WORKAREAS_D1"),
            [0, 0, 1280, 800, 1280, 0, 1024, 800]
        );
        let gone = |atom| {
            bed.client
                .get_property(false, bed.root, atom, AtomEnum::ANY, 0, 64)
                .unwrap()
                .reply()
                .unwrap()
                .type_
                == 0
        };
        assert!(
            gone(d2) && gone(d3),
            "the stale D<i> properties are deleted"
        );
        assert_eq!(
            card(b"_NET_DESKTOP_GEOMETRY"),
            [u32::from(bed.state.screen.0), u32::from(bed.state.screen.1)]
        );
        assert_eq!(card(b"_NET_DESKTOP_VIEWPORT"), [0, 0]);
        let names = bed
            .client
            .get_property(
                false,
                bed.root,
                bed.atom(b"_NET_DESKTOP_NAMES"),
                AtomEnum::ANY,
                0,
                1024,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(names.value, b"First\0\xc3\x9cn\xc3\xafcode\0");
        // the first workspace switch publishes _NET_CURRENT_DESKTOP (mutter
        // leaves it unset until then, whatever the first answer's index)
        let mut switched = ws.clone();
        switched.active = 1;
        bed.state.sync_event_from(Event::WorkspaceSwitched);
        bed.state.sync_event_from(Event::Workspaces(switched));
        bed.state.x.sync().unwrap();
        assert_eq!(
            bed.client
                .get_property(
                    false,
                    bed.root,
                    bed.atom(b"_NET_CURRENT_DESKTOP"),
                    AtomEnum::CARDINAL,
                    0,
                    4
                )
                .unwrap()
                .reply()
                .unwrap()
                .value32()
                .map(|v| v.collect::<Vec<_>>()),
            Some(vec![1])
        );

        // and a Changed's workspace is the window's _NET_WM_DESKTOP; all
        // workspaces is the 0xFFFFFFFF sentinel
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.state.sync_event_from(Event::Changed {
            xid: w,
            rect: winsync::Rect::new(20, 20, 200, 150),
            monitor: 0,
            workspace: -1,
            flags: 0,
            serial: 1,
            wire: 1,
        });
        fn desktop_at(bed: &Bed, w: Window) -> Option<Vec<u32>> {
            let r = bed
                .client
                .get_property(
                    false,
                    w,
                    bed.atom(b"_NET_WM_DESKTOP"),
                    AtomEnum::CARDINAL,
                    0,
                    4,
                )
                .unwrap()
                .reply()
                .unwrap();
            (r.type_ != 0).then(|| r.value32().unwrap().collect())
        }
        bed.state.x.sync().unwrap();
        assert_eq!(desktop_at(&bed, w), Some(vec![u32::MAX]));
        bed.state.sync_event_from(Event::Changed {
            xid: w,
            rect: winsync::Rect::new(20, 20, 200, 150),
            monitor: 0,
            workspace: 1,
            flags: 0,
            serial: 2,
            wire: 2,
        });
        bed.state.x.sync().unwrap();
        assert_eq!(desktop_at(&bed, w), Some(vec![1]));
        let _ = st::FOCUSED;
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_windows_desktop_request_moves_it_and_the_all_sentinel_sticks_it() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &["move-resize", "workspaces", "workspace-requests", "sticky"],
        );
        sync_workspaces(&mut bed, 3);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();

        send_client_message(&bed, w, b"_NET_WM_DESKTOP", [1, 2, 0, 0, 0]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetWorkspace { xid: w, index: 1 }),
            "an index request goes to the extension"
        );

        bed.state.sync.as_mut().unwrap().sent.clear();
        send_client_message(&bed, w, b"_NET_WM_DESKTOP", [u32::MAX, 2, 0, 0, 0]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::Stick { xid: w, on: true }),
            "0xFFFFFFFF sticks it"
        );

        // an index that does not exist is ignored, and logged once
        bed.state.sync.as_mut().unwrap().sent.clear();
        send_client_message(&bed, w, b"_NET_WM_DESKTOP", [99, 2, 0, 0, 0]);
        send_client_message(&bed, w, b"_NET_WM_DESKTOP", [98, 2, 0, 0, 0]);
        bed.settle();
        assert!(
            bed.state.sync.as_ref().unwrap().sent.is_empty(),
            "out-of-range workspaces send nothing: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_sticky_state_request_toggles_from_the_current_request_and_publishes_sticky() {
        use crate::xvfb::winsync::{Request, st};
        use crate::xvfb::wmstate;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["move-resize", "sticky"]);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let sticky = bed.atom(b"_NET_WM_STATE_STICKY");
        assert!(!state_atoms(&bed, w).contains(&sticky));

        // the desktop's first report says it is not sticky (this is not the
        // user's change); then ADD asks for it
        bed.state.desktop_state(w, 0, 1);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.ask_state(w, wmstate::ADD, sticky, 0);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::Stick { xid: w, on: true })
        );
        // the extension reports the request: _NET_WM_STATE_STICKY follows
        bed.state.desktop_state(w, st::STICKY, 2);
        bed.state.x.sync().unwrap();
        assert!(
            state_atoms(&bed, w).contains(&sticky),
            "the requested sticky is in _NET_WM_STATE"
        );

        // TOGGLE tests that current request, not the property alone
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.ask_state(w, wmstate::TOGGLE, sticky, 0);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::Stick { xid: w, on: false })
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn root_workspace_messages_activate_set_the_count_and_rename() {
        use crate::xvfb::winsync::Request;
        use x11rb::protocol::xproto::{Property, PropertyNotifyEvent};

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &["move-resize", "workspaces", "workspace-requests", "sticky"],
        );
        sync_workspaces(&mut bed, 3);
        bed.state.sync.as_mut().unwrap().sent.clear();

        send_client_message(&bed, bed.root, b"_NET_CURRENT_DESKTOP", [1, 1234, 0, 0, 0]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::ActivateWorkspace {
                index: 1,
                timestamp: 1234
            })
        );

        // an index that does not exist is ignored
        send_client_message(&bed, bed.root, b"_NET_CURRENT_DESKTOP", [99, 1234, 0, 0, 0]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::ActivateWorkspace {
                index: 1,
                timestamp: 1234
            })
        );

        send_client_message(&bed, bed.root, b"_NET_NUMBER_OF_DESKTOPS", [4, 0, 0, 0, 0]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetNumWorkspaces { count: 4 })
        );

        // a client's write of the names is a request; the mirror's own write
        // (the same bytes) is not
        let atom = bed.atom(b"_NET_DESKTOP_NAMES");
        bed.client
            .change_property8(
                PropMode::REPLACE,
                bed.root,
                atom,
                bed.atom(b"UTF8_STRING"),
                b"One\0Two\0Three\0",
            )
            .unwrap();
        bed.client.sync().unwrap();
        let ev = x11rb::protocol::Event::PropertyNotify(PropertyNotifyEvent {
            response_type: x11rb::protocol::xproto::PROPERTY_NOTIFY_EVENT,
            sequence: 0,
            window: bed.root,
            atom,
            time: 0,
            state: Property::NEW_VALUE,
        });
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.property_notify(ev, &bed.qh);
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetWorkspaceNames {
                names: vec!["One".into(), "Two".into(), "Three".into()]
            })
        );
        // GNOME took the names and the mirror republished them: the
        // property event for that write is not another request
        let ws = bed
            .state
            .sync
            .as_mut()
            .unwrap()
            .workspaces
            .as_mut()
            .unwrap();
        ws.list[0].name = "One".into();
        ws.list[1].name = "Two".into();
        ws.list[2].name = "Three".into();
        let ev = x11rb::protocol::Event::PropertyNotify(PropertyNotifyEvent {
            response_type: x11rb::protocol::xproto::PROPERTY_NOTIFY_EVENT,
            sequence: 0,
            window: bed.root,
            atom,
            time: 0,
            state: Property::NEW_VALUE,
        });
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.property_notify(ev, &bed.qh);
        assert!(
            bed.state.sync.as_ref().unwrap().sent.is_empty(),
            "the mirror's own names write asks for nothing: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
    }

    /// E9/W13: the extension's show-desktop flag is the root's
    /// `_NET_SHOWING_DESKTOP` (CARDINAL 0/1), published with the mirror's
    /// first answer (mutter writes it when its X11 display starts) and then
    /// written only when it changes, as mutter writes it only on
    /// `showing-desktop-changed`. An extension without `showing-desktop`
    /// leaves it unpublished, and a retired mirror deletes it.
    #[cfg(feature = "gnome")]
    #[test]
    fn the_show_desktop_flag_is_the_roots_net_showing_desktop_written_when_it_changes() {
        use crate::xvfb::winsync::{Event, Rect, WorkspaceInfo, Workspaces};

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["move-resize", "workspaces", "showing-desktop"]);
        let atom = bed.atom(b"_NET_SHOWING_DESKTOP");
        let read = |bed: &Bed| -> Option<(u32, Vec<u32>)> {
            let r = bed
                .client
                .get_property(false, bed.root, atom, AtomEnum::ANY, 0, 4)
                .unwrap()
                .reply()
                .unwrap();
            (r.type_ != 0).then(|| {
                (
                    r.type_,
                    r.value32().map(|v| v.collect()).unwrap_or_default(),
                )
            })
        };
        let ws = |showing_desktop| Workspaces {
            active: 0,
            showing_desktop,
            list: vec![WorkspaceInfo {
                name: "One".into(),
                area: Rect::new(0, 0, 640, 480),
                monitors: vec![Rect::new(0, 0, 640, 480)],
            }],
        };
        let answer = |bed: &mut Bed, showing| {
            bed.state.sync_event_from(Event::Workspaces(ws(showing)));
            bed.state.x.sync().unwrap();
        };
        let cardinal = u32::from(AtomEnum::CARDINAL);
        answer(&mut bed, Some(false));
        assert_eq!(
            read(&bed),
            Some((cardinal, vec![0])),
            "published with the first answer"
        );
        // a client may overwrite it, as on R; an answer with the same flag
        // (a rename, a work area change) does not write it again
        bed.client
            .change_property32(PropMode::REPLACE, bed.root, atom, AtomEnum::CARDINAL, &[7])
            .unwrap();
        bed.client.sync().unwrap();
        answer(&mut bed, Some(false));
        assert_eq!(
            read(&bed),
            Some((cardinal, vec![7])),
            "written only when it changes"
        );
        answer(&mut bed, Some(true));
        assert_eq!(read(&bed), Some((cardinal, vec![1])), "shown");
        answer(&mut bed, Some(false));
        assert_eq!(read(&bed), Some((cardinal, vec![0])), "unshown");
        // an extension without the feature: nothing to say, nothing published
        sync_features(&mut bed, &["move-resize", "workspaces"]);
        answer(&mut bed, Some(true));
        assert_eq!(read(&bed), None, "no showing-desktop: not published");
        answer(&mut bed, None);
        assert_eq!(read(&bed), None);
        // the feature back, then the mirror retired (the extension went)
        sync_features(&mut bed, &["move-resize", "workspaces", "showing-desktop"]);
        answer(&mut bed, Some(true));
        assert_eq!(read(&bed), Some((cardinal, vec![1])));
        bed.state.sync.as_mut().unwrap().available = false;
        bed.state.publish_work_area();
        bed.state.x.sync().unwrap();
        assert_eq!(read(&bed), None, "the retired mirror deletes it");
        // and comes back: published again at its first answer
        bed.state.sync.as_mut().unwrap().available = true;
        answer(&mut bed, Some(true));
        assert_eq!(read(&bed), Some((cardinal, vec![1])));
    }

    /// E9/W13: an X client's `_NET_SHOWING_DESKTOP` request goes to a desktop
    /// that can show the desktop (`show-desktop`: data[0] != 0 shows, 0
    /// unshows, as mutter's handler reads it) and is ignored otherwise (GNOME
    /// 50.1: mutter exports no way to), logged once and never emulated by
    /// minimising the windows.
    #[cfg(feature = "gnome")]
    #[test]
    fn net_showing_desktop_requests_go_to_a_desktop_that_can_and_are_ignored_otherwise() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        let base = [
            "move-resize",
            "workspaces",
            "workspace-requests",
            "minimize",
            "showing-desktop",
        ];
        sync_features(&mut bed, &base);
        sync_workspaces(&mut bed, 2);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w));
        bed.state.sync.as_mut().unwrap().sent.clear();
        for data0 in [1, 0, 1] {
            send_client_message(&bed, bed.root, b"_NET_SHOWING_DESKTOP", [data0, 0, 0, 0, 0]);
            bed.settle();
        }
        let asked = |bed: &Bed| -> Vec<Request> {
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .filter(|r| matches!(r, Request::ShowDesktop { .. } | Request::Minimize { .. }))
                .cloned()
                .collect()
        };
        assert_eq!(asked(&bed), [], "ignored: no request, no minimise");
        assert!(bed.state.showing_desktop_ignored, "logged");

        let mut can = base.to_vec();
        can.push("show-desktop");
        sync_features(&mut bed, &can);
        send_client_message(&bed, bed.root, b"_NET_SHOWING_DESKTOP", [2, 1234, 0, 0, 0]);
        bed.settle();
        send_client_message(&bed, bed.root, b"_NET_SHOWING_DESKTOP", [0, 1234, 0, 0, 0]);
        bed.settle();
        assert_eq!(
            asked(&bed),
            [
                Request::ShowDesktop { on: true },
                Request::ShowDesktop { on: false }
            ]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_with_an_initial_desktop_opens_on_it_before_its_first_show() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &[
                "move-resize",
                "workspaces",
                "workspace-requests",
                "sticky",
                "initial-state",
            ],
        );
        sync_workspaces(&mut bed, 3);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_DESKTOP"),
                AtomEnum::CARDINAL,
                &[1],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .any(|r| matches!(
                    r,
                    Request::SetInitialState {
                        workspace: Some(1),
                        ..
                    }
                )),
            "the initial workspace goes with SetInitialState: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );

        // 0xFFFFFFFF and a pre-map STICKY both ask for all workspaces
        for (desktop, sticky) in [(Some(u32::MAX), false), (None, true)] {
            let w = unmapped_window(&bed, (40, 20, 200, 150));
            if let Some(v) = desktop {
                bed.client
                    .change_property32(
                        PropMode::REPLACE,
                        w,
                        bed.atom(b"_NET_WM_DESKTOP"),
                        AtomEnum::CARDINAL,
                        &[v],
                    )
                    .unwrap();
            }
            if sticky {
                bed.client
                    .change_property32(
                        PropMode::REPLACE,
                        w,
                        bed.atom(b"_NET_WM_STATE"),
                        AtomEnum::ATOM,
                        &[bed.atom(b"_NET_WM_STATE_STICKY")],
                    )
                    .unwrap();
            }
            bed.client.map_window(w).unwrap();
            bed.settle();
            assert!(
                bed.state
                    .sync
                    .as_ref()
                    .unwrap()
                    .sent
                    .iter()
                    .any(|r| matches!(
                        r,
                        Request::SetInitialState {
                            workspace: Some(-1),
                            ..
                        }
                    )),
                "initial all-workspaces asks SetInitialState workspace -1: {:?}",
                bed.state.sync.as_ref().unwrap().sent
            );
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_workspace_mirror_a_work_area_change_replaces_net_workarea_once() {
        use crate::xvfb::winsync::{self, Event};
        use x11rb::protocol::xproto::Property;

        // the no-feature path must stay byte-for-byte the parent's: one
        // PropertyNotify (NewValue) for _NET_WORKAREA, no Delete first
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["work-area"]);
        let r = winsync::Rect::new(0, 0, 1280, 800);
        {
            let sync = bed.state.sync.as_mut().unwrap();
            sync.monitors = Some(vec![winsync::MonitorInfo {
                index: 0,
                rect: r,
                work_area: r,
                scale: 1.0,
                primary: true,
            }]);
            sync.work_area_value = Some(r);
        }
        bed.state.sync_event_from(Event::WorkArea(r));
        bed.state.x.sync().unwrap();
        while bed.client.poll_for_event().unwrap().is_some() {}
        bed.client
            .change_window_attributes(
                bed.root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap();
        bed.client.sync().unwrap();
        let workarea = bed.atom(b"_NET_WORKAREA");
        bed.state
            .sync_event_from(Event::WorkArea(winsync::Rect::new(0, 32, 1280, 768)));
        bed.state.x.sync().unwrap();
        let mut changes = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            if let x11rb::protocol::Event::PropertyNotify(e) = ev
                && e.window == bed.root
                && e.atom == workarea
            {
                changes.push(e.state);
            }
        }
        assert_eq!(
            changes,
            vec![Property::NEW_VALUE],
            "_NET_WORKAREA is replaced in place, with no Delete"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_workspaces_answer_the_mirror_stops_announcing_the_work_area() {
        use crate::xvfb::winsync::{self, Event};

        // the single path published _NET_WORKAREA for an older extension;
        // when the extension offers `workspaces` but GetWorkspaces has not
        // answered yet, the mirror deletes what it can and must not keep
        // announcing the work-area hints in _NET_SUPPORTED
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["work-area"]);
        let r = winsync::Rect::new(0, 0, 1280, 800);
        {
            let sync = bed.state.sync.as_mut().unwrap();
            sync.monitors = Some(vec![winsync::MonitorInfo {
                index: 0,
                rect: r,
                work_area: r,
                scale: 1.0,
                primary: true,
            }]);
            sync.work_area_value = Some(r);
        }
        bed.state.sync_event_from(Event::WorkArea(r));
        bed.state.x.sync().unwrap();
        let workarea = bed.atom(b"_NET_WORKAREA");
        let d0 = bed.atom(b"_GTK_WORKAREAS_D0");
        let supported = root_atoms(&bed, b"_NET_SUPPORTED");
        assert!(
            supported.contains(&workarea) && supported.contains(&d0),
            "the single path announces its work area: {supported:?}"
        );
        // the extension now offers the mirror; no GetWorkspaces answer yet
        sync_features(&mut bed, &["work-area", "workspaces"]);
        bed.state
            .sync_event_from(Event::WorkArea(winsync::Rect::new(0, 32, 1280, 768)));
        bed.state.x.sync().unwrap();
        let supported = root_atoms(&bed, b"_NET_SUPPORTED");
        assert!(
            !supported.contains(&workarea) && !supported.contains(&d0),
            "the mirror without an answer announces no work area: {supported:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_hidden_report_sets_wm_state_iconic_and_hidden_and_a_visible_one_clears_them() {
        use crate::xvfb::winsync::st;

        // W7: the desktop's HIDDEN bit makes the app iconic with
        // _NET_WM_STATE_HIDDEN; VISIBLE again is Normal without it.
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above", "hidden"]);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let state = bed.atom(b"_NET_WM_STATE");
        let wm_state = bed.atom(b"WM_STATE");
        let hidden = bed.atom(b"_NET_WM_STATE_HIDDEN");
        let read = |bed: &Bed, atom| -> Option<Vec<u32>> {
            let r = bed
                .client
                .get_property(false, w, atom, AtomEnum::ANY, 0, 16)
                .unwrap()
                .reply()
                .unwrap();
            (r.type_ != 0).then(|| r.value32().unwrap().collect())
        };
        assert_eq!(read(&bed, wm_state), Some(vec![1, 0]), "Normal at map");
        bed.state.desktop_state(w, st::HIDDEN, 1);
        bed.state.x.sync().unwrap();
        assert_eq!(read(&bed, wm_state), Some(vec![3, 0]), "Iconic");
        assert_eq!(read(&bed, state), Some(vec![hidden]), "HIDDEN");
        bed.state.desktop_state(w, st::VISIBLE, 2);
        bed.state.x.sync().unwrap();
        assert_eq!(read(&bed, wm_state), Some(vec![1, 0]), "Normal again");
        assert_eq!(read(&bed, state), Some(Vec::new()), "HIDDEN cleared");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_hidden_feature_a_minimise_leaves_wm_state_normal() {
        use crate::xvfb::winsync::st;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above"]);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let state = bed.atom(b"_NET_WM_STATE");
        let wm_state = bed.atom(b"WM_STATE");
        let read = |bed: &Bed, atom| -> Option<Vec<u32>> {
            let r = bed
                .client
                .get_property(false, w, atom, AtomEnum::ANY, 0, 16)
                .unwrap()
                .reply()
                .unwrap();
            (r.type_ != 0).then(|| r.value32().unwrap().collect())
        };
        let before = read(&bed, state);
        bed.state.desktop_state(w, st::HIDDEN, 1);
        bed.state.x.sync().unwrap();
        assert_eq!(read(&bed, wm_state), Some(vec![1, 0]), "still Normal");
        assert_eq!(read(&bed, state), before, "nothing published");
    }

    #[cfg(feature = "gnome")]
    fn window_state_atoms(bed: &Bed, w: Window) -> Vec<u32> {
        let state = bed.atom(b"_NET_WM_STATE");
        bed.client
            .get_property(false, w, state, AtomEnum::ATOM, 0, 64)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default()
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_mapped_below_is_told_once_and_its_property_says_below() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["below"]);
        bed.state.announce_wm().unwrap();
        let below = bed.atom(b"_NET_WM_STATE_BELOW");
        let w = bed.window((20, 20, 200, 150), false, &[below]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetBelow { xid: w, on: true }],
            "pre-map BELOW is told before the first frame"
        );
        assert_eq!(
            window_state_atoms(&bed, w),
            vec![below],
            "the property says BELOW"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn above_and_below_are_both_told_and_published() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above", "below", "initial-state"]);
        bed.state.announce_wm().unwrap();
        let above = bed.atom(b"_NET_WM_STATE_ABOVE");
        let below = bed.atom(b"_NET_WM_STATE_BELOW");
        let w = bed.window((20, 20, 200, 150), false, &[above, below]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialState {
                    xid: w,
                    workspace: None,
                    above: true,
                    attention: false,
                    type_: 0,
                    skip_taskbar: None,
                    user_time: None,
                    no_input: None,
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
                Request::SetBelow { xid: w, on: true },
            ],
            "both layers are told (the extension has ABOVE win)"
        );
        assert_eq!(
            window_state_atoms(&bed, w),
            vec![above, below],
            "the property has both, in mutter's order"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn opacity_at_map_is_mutters_value_told_before_the_first_frame() {
        use crate::xvfb::winsync::Request;

        // E11: _NET_WM_WINDOW_OPACITY 0x7fffffff is mutter's 127, told to the
        // extension at map (before the surface's first commit, and so before
        // its first frame), as mutter applies it at manage
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["opacity"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let atom = bed.atom(b"_NET_WM_WINDOW_OPACITY");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                atom,
                AtomEnum::CARDINAL,
                &[0x7fff_ffff],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .contains(&Request::SetOpacity {
                    xid: w,
                    opacity: 127
                }),
            "127 told at map: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_translucent_window_is_told_its_opacity_again_when_the_extension_comes_back() {
        use crate::xvfb::winsync::Request;

        // E11: a new extension (disabled and enabled, or a shell restart)
        // holds no opacity: the bridge tells it again
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["opacity"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let atom = bed.atom(b"_NET_WM_WINDOW_OPACITY");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                atom,
                AtomEnum::CARDINAL,
                &[0x7fff_ffff],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        bed.state.sync_available(false);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_available(true);
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .contains(&Request::SetOpacity {
                    xid: w,
                    opacity: 127
                }),
            "127 told again: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn opacity_changes_within_a_frame_are_one_update_with_the_last_value() {
        use crate::xvfb::winsync::{FRAME_INTERVAL, Request};
        use std::time::{Duration, Instant};

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["opacity"]);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let atom = bed.atom(b"_NET_WM_WINDOW_OPACITY");
        let sync = bed.state.sync.as_mut().unwrap();
        sync.sent.clear();
        // The 30 changes are in one frame: the last send is paced to one
        // frame later. Put that send far enough in the future that a loaded
        // machine cannot turn the events past the due time under us; the test
        // controls the frame boundary instead of sleeping and hoping the
        // scheduler stayed inside it.
        let sent_at = Instant::now() + Duration::from_secs(1);
        let due = sent_at + FRAME_INTERVAL;
        sync.opacity_sent_at.insert(w, sent_at);
        for i in 0..30u32 {
            let v = if i == 29 {
                0xffff_fffe
            } else {
                i * 0x0800_0000
            };
            bed.client
                .change_property32(PropMode::REPLACE, w, atom, AtomEnum::CARDINAL, &[v])
                .unwrap();
        }
        // Both round trips prove the server applied the writes and the bridge
        // has the PropertyNotify events before the frame's due time is checked.
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        assert!(
            Instant::now() < due,
            "turning the events took past the frame's pacing time"
        );
        bed.state.sync_poll();
        assert!(
            !bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .any(|r| matches!(r, Request::SetOpacity { .. })),
            "nothing goes before the frame's pacing time"
        );
        while Instant::now() < due {
            std::thread::sleep(Duration::from_millis(1));
        }
        bed.state.sync_poll();
        let ops: Vec<u8> = bed
            .state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter_map(|r| match r {
                Request::SetOpacity { opacity, .. } => Some(*opacity),
                _ => None,
            })
            .collect();
        assert_eq!(ops, [254], "one update, with the last value");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn below_client_messages_add_remove_and_toggle_are_told_and_published() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["below"]);
        bed.state.announce_wm().unwrap();
        let below = bed.atom(b"_NET_WM_STATE_BELOW");
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new());
        let mut step = |action: u32, on: bool, property: Vec<u32>| {
            bed.state.sync.as_mut().unwrap().sent.clear();
            bed.ask_state(w, action, below, 0);
            bed.settle();
            assert_eq!(
                bed.state.sync.as_ref().unwrap().sent,
                [Request::SetBelow { xid: w, on }],
                "action {action}: SetBelow({on})"
            );
            assert_eq!(
                window_state_atoms(&bed, w),
                property,
                "action {action}: the property"
            );
        };
        step(1, true, vec![below]); // ADD
        step(0, false, vec![]); // REMOVE
        step(2, true, vec![below]); // TOGGLE on
        step(2, false, vec![]); // TOGGLE off
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_below_feature_a_below_request_is_not_told_or_published() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above"]);
        bed.state.announce_wm().unwrap();
        let below = bed.atom(b"_NET_WM_STATE_BELOW");
        let w = bed.window((20, 20, 200, 150), false, &[below]);
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .all(|r| !matches!(r, Request::SetBelow { .. })),
            "an old extension gets no SetBelow"
        );
        assert_eq!(
            window_state_atoms(&bed, w),
            Vec::<u32>::new(),
            "not in the property"
        );
        assert!(
            !root_atoms(&bed, b"_NET_SUPPORTED").contains(&below),
            "not in _NET_SUPPORTED"
        );
        // after map the request changes nothing either
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.ask_state(w, 1, below, 0);
        bed.settle();
        assert!(bed.state.sync.as_ref().unwrap().sent.is_empty());
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_mapped_above_asks_its_initial_state_once_before_the_first_frame() {
        use crate::xvfb::winsync::Request;

        // with `initial-state` the state at map goes in one SetInitialState,
        // so the extension applies it before the window's first show; the
        // map's sync_flags finds it told and sends no SetAbove
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above", "demands-attention", "initial-state"]);
        bed.state.announce_wm().unwrap();
        let above = bed.atom(b"_NET_WM_STATE_ABOVE");
        let w = bed.window((20, 20, 200, 150), false, &[above]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: true,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }],
            "one SetInitialState at map, and no SetAbove"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_mapped_maximised_is_told_its_own_rectangle_to_restore_to() {
        use crate::xvfb::winsync::{Rect, Request};

        // V26, UX-06: mutter saves the rectangle it places a toplevel at
        // before maximising it. The bridge sends the window's own requested
        // rectangle with the initial state, so the desktop can place it
        // there first and the first unmaximise restores to it.
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "initial-restore"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((200, 150, 400, 300), false, &[vert, horz]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: Some(Rect::new(200, 150, 400, 300)),
                minimized: None,
                maximize_axes: None,
            }],
            "the window's own rectangle goes with the initial state"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_initial_restore_a_maximised_map_is_told_no_restore_rectangle() {
        use crate::xvfb::winsync::Request;

        // V26: an extension without the feature keeps today's behaviour: no
        // restore_rect key (mutter's placement is the first unmaximise)
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((200, 150, 400, 300), false, &[vert, horz]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }],
            "no restore_rect without the feature"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_one_axis_maximised_map_asks_that_axis_before_the_first_frame() {
        use crate::xvfb::winsync::Request;

        // E10: with `maximize-axes` a pre-map maximise on one axis goes to
        // SetInitialState as Meta.MaximizeFlags, after its own position (an
        // unhinted window too: mutter places no window maximised on an
        // axis), and the property mirrors exactly that axis, as mutter
        // writes it
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        for (asked, axes) in [(vert, 2), (horz, 1)] {
            bed.state.sync.as_mut().unwrap().sent.clear();
            let w = bed.window((20, 20, 200, 150), false, &[asked]);
            bed.settle();
            assert_eq!(
                bed.state.sync.as_ref().unwrap().sent,
                [
                    Request::SetInitialPosition {
                        xid: w,
                        x: 20,
                        y: 20
                    },
                    Request::SetInitialState {
                        xid: w,
                        above: false,
                        attention: false,
                        type_: 0,
                        skip_taskbar: None,
                        user_time: None,
                        no_input: None,
                        restore_rect: None,
                        minimized: None,
                        maximize_axes: Some(axes),
                        workspace: None,
                    }
                ],
                "asked {asked:?}: its position, then the axis before the first frame"
            );
            assert_eq!(
                window_state_atoms(&bed, w),
                vec![asked],
                "asked {asked:?}: the property follows the axis"
            );
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_both_axes_maximise_stays_xdg_set_maximized_with_the_feature() {
        use crate::xvfb::winsync::Request;

        // E10, review 4 item 5: both axes are xdg_toplevel.set_maximized
        // before the initial commit, ordered by the protocol before the first
        // configure; the extension's key is only for one axis. An unhinted
        // window is placed by the desktop, as before (no initial position)
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 200, 150), false, &[vert, horz]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
                workspace: None,
            }],
            "no maximize_axes key for both axes"
        );
        assert!(
            bed.state.windows[&w].maximized,
            "the compositor's first configure answers set_maximized"
        );
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert]);
        assert_eq!(bed.state.windows[&w].first_axes, None, "no E10 hold");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_axis_survives_the_desktops_first_report_before_its_flags() {
        use crate::xvfb::winsync::st;

        // E10: an axis asked before map waits for a report that carries it
        // (`wmstate::AskedAxes`): the desktop's first report without it
        // (flushed before the extension applied the axis) does not clear it
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        for (asked, flags) in [(vert, st::MAX_VERT), (horz, st::MAX_HORZ)] {
            let w = bed.window((20, 20, 200, 150), false, &[asked]);
            bed.settle();
            assert_eq!(window_state_atoms(&bed, w), vec![asked], "at map");
            // its first show (the extension reports nothing before it)
            bed.painted(w);
            // the desktop's first report, before its flags: the axis must stay
            report(&mut bed, w, 0, 1);
            bed.state.x.sync().unwrap();
            assert_eq!(
                window_state_atoms(&bed, w),
                vec![asked],
                "the first report does not clear the requested axis"
            );
            // the desktop confirms the axis: still there, no second write
            report(&mut bed, w, flags, 2);
            bed.state.x.sync().unwrap();
            assert_eq!(window_state_atoms(&bed, w), vec![asked], "confirmed");
            assert_eq!(writes(&bed, w), vec![vec![asked]], "one write");
        }
    }

    /// The toplevel's and its xdg_surface's object numbers, for the fake's
    /// configures.
    #[cfg(feature = "gnome")]
    fn toplevel_ids(bed: &Bed, w: Window) -> (u32, u32) {
        let s = &bed.state.windows[&w];
        let Role::Toplevel(t) = &s.role else {
            panic!("not a toplevel");
        };
        (t.id().protocol_id(), s.xdg_surface.id().protocol_id())
    }

    /// The buffer sizes committed on `w`'s surface, in order.
    #[cfg(feature = "gnome")]
    fn buffer_commits(bed: &Bed, w: Window) -> Vec<(i32, i32)> {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.mutter
            .books()
            .commits
            .iter()
            .filter(|c| c.surface == surface)
            .filter_map(|c| c.buffer)
            .collect()
    }

    /// Every `_NET_WM_STATE` the bridge wrote on `w`, in order.
    #[cfg(feature = "gnome")]
    fn writes(bed: &Bed, w: Window) -> Vec<Vec<u32>> {
        bed.state.windows[&w].property.written.clone()
    }

    /// The desktop's report of `w` (`Changed`'s state bits `flags`, order
    /// stamp `wire`) as the window extension sends one: never before the
    /// window's first show, which needs its first buffer (its `_flush` skips a
    /// tracked window that has not shown, extension.js), except a window
    /// minimised before it (it never shows, and is reported: V26). E10's tests
    /// drive no report production cannot send.
    #[cfg(feature = "gnome")]
    fn report(bed: &mut Bed, w: Window, flags: u32, wire: u32) {
        use crate::xvfb::winsync::st;

        let shown = bed.state.windows.get(&w).is_some_and(|s| s.frames > 0);
        assert!(
            shown || flags & st::MINIMIZED != 0,
            "the extension reports no window before its first show: {w:#x}"
        );
        bed.state.desktop_state(w, flags, wire);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_one_axis_first_commit_waits_for_the_configure_that_carries_its_axis() {
        // E10, review 4 item 3: mutter 50.1 (WAYLAND_DEBUG, 1280x720, work
        // area 1280x688) answers the initial commit of a pre-map VERT window
        // with configure_bounds 1280x688 and `0x0 []` when the extension's
        // set_maximize_flags comes after it, then `0x720 [TILED_TOP
        // TILED_BOTTOM]`; HORZ `1280x0 [TILED_RIGHT TILED_LEFT]`. Only the
        // tiled configure sizes the axis (the untiled one keeps the client's
        // size and the hold), its own dimension cut to the bounds (720 is
        // the monitor's height, 688 the work area's), the other the client's
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        assert_eq!(bed.mutter.books().bounds, Some((1280, 688)));
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        for (asked, tiled, states, settled) in [
            (vert, (0, 720), [7, 8], (220, 688)),
            (horz, (1280, 0), [6, 5], (1280, 140)),
        ] {
            let w = bed.window((20, 20, 220, 140), false, &[asked]);
            redirect(&bed, w);
            bed.settle();
            assert_eq!(bed.state.windows[&w].frames, 0);
            // the initial 0x0 configure (with the bounds) came and changed
            // nothing: the client draws at its own size, no frame goes
            bed.damaged(w);
            bed.settle();
            assert_eq!(
                x_size(&bed, w),
                (220, 140),
                "an untiled configure sizes nothing"
            );
            assert_eq!(
                buffer_commits(&bed, w),
                Vec::<(i32, i32)>::new(),
                "the client's own size is not painted before the tiled configure"
            );
            let (toplevel, xdg) = toplevel_ids(&bed, w);
            bed.mutter
                .toplevel_configure(toplevel, xdg, tiled.0, tiled.1, &states);
            bed.settle();
            assert_eq!(
                x_size(&bed, w),
                (settled.0 as u16, settled.1 as u16),
                "X has the tiled size"
            );
            bed.damaged(w);
            bed.settle();
            assert_eq!(
                buffer_commits(&bed, w),
                vec![settled],
                "the first frame is the tiled rectangle"
            );
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_one_axis_never_configured_is_shown_at_its_own_size_at_the_bound() {
        // E10, review 4 item 3: a compositor that never sends the tiled
        // configure (the extension lists maximize-axes but ignores the key)
        // gets the window at its own size at FIRST_AXES_HOLD (500 ms), from
        // the main loop's bound: the client need not draw again. Logged once.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let ((), lines) = crate::logcap::capture(|| {
            let w = bed.window((20, 20, 220, 140), false, &[vert]);
            redirect(&bed, w);
            bed.settle();
            bed.damaged(w);
            bed.settle();
            assert_eq!(buffer_commits(&bed, w), Vec::<(i32, i32)>::new());
            advance(499);
            bed.settle();
            assert_eq!(
                buffer_commits(&bed, w),
                Vec::<(i32, i32)>::new(),
                "still within the bound"
            );
            advance(1);
            bed.settle();
            assert_eq!(
                buffer_commits(&bed, w),
                vec![(220, 140)],
                "at the bound: its own size, without a new damage"
            );
            advance(1000);
            bed.settle();
        });
        let said = lines
            .iter()
            .filter(|(_, l)| l.contains("was not configured within 500 ms"))
            .count();
        assert_eq!(said, 1, "logged once: {lines:?}");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_one_axis_window_already_at_its_size_is_not_held() {
        // E10, verifier M2: a client already as tall as the work area gets a
        // tiled configure that resizes nothing; its first frame goes at once
        // (it drew since its map and is not resized), as on GNOME's own
        // Xwayland, and nothing says it was not configured
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let ((), lines) = crate::logcap::capture(|| {
            let w = bed.window((20, 20, 220, 688), false, &[vert]);
            redirect(&bed, w);
            bed.settle();
            bed.damaged(w);
            bed.settle();
            assert_eq!(buffer_commits(&bed, w), Vec::<(i32, i32)>::new());
            let (toplevel, xdg) = toplevel_ids(&bed, w);
            bed.mutter
                .toplevel_configure(toplevel, xdg, 0, 720, &[7, 8]);
            bed.settle();
            assert_eq!(x_size(&bed, w), (220, 688), "no resize");
            assert_eq!(
                buffer_commits(&bed, w),
                vec![(220, 688)],
                "the first frame goes with the configure, no bound waited"
            );
        });
        assert!(
            !lines.iter().any(|(_, l)| l.contains("was not configured")),
            "{lines:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_decorated_pre_map_one_axis_window_keeps_its_own_size_on_the_free_axis() {
        // E10, verifier M1: the tiled configure is window geometry (header
        // and content); the axis it does not size is the client's own size
        // as geometry, so the X content keeps its height (HORZ: 140, not
        // 140 minus the header), and the tiled height holds the header (VERT:
        // 688 geometry, 642 content)
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        for (asked, tiled, states, content) in [
            (horz, (1280, 0), [6, 5], (1280, 140)),
            (vert, (0, 720), [7, 8], (220, 642)),
        ] {
            let w = bed.window((20, 80, 220, 140), false, &[asked]);
            bed.settle();
            assert!(bed.state.windows[&w].frame.is_framed(), "framed");
            let (toplevel, xdg) = toplevel_ids(&bed, w);
            bed.mutter
                .toplevel_configure(toplevel, xdg, tiled.0, tiled.1, &states);
            bed.settle();
            assert_eq!(x_size(&bed, w), content, "asked {asked}");
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_tiled_configure_never_clears_an_asked_axis() {
        use crate::xvfb::winsync::st;
        use crate::xvfb::wmstate::ADD;

        // E10, review 4 item 1 (i): mutter's configure for a one-axis
        // maximise has no MAXIMIZED, only the tiled edges; the axis is the
        // request's and then the report's, written once, as mutter writes it
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        // up: its first frame is out (these are requests at run time)
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        let from = writes(&bed, w).len();
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 220, 688, &[7, 8]);
        bed.settle();
        assert_eq!(x_size(&bed, w), (220, 688));
        report(&mut bed, w, st::MAX_VERT, 2);
        bed.state.x.sync().unwrap();
        assert_eq!(writes(&bed, w)[from..], [vec![vert]], "every write since");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn removing_one_of_two_axes_writes_the_other_once() {
        use crate::xvfb::winsync::st;
        use crate::xvfb::wmstate::ADD;

        // E10, review 4 item 1 (ii): both on, REMOVE HORZ, the configure
        // that unmaximises it (tiles 12, no MAXIMIZED), the report: [VERT]
        // only
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        // up: its first frame is out (these are requests at run time)
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        bed.ask_state(w, ADD, vert, horz);
        bed.settle();
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 1280, 688, &[1, 5, 6, 7, 8]);
        bed.settle();
        report(&mut bed, w, st::MAXIMIZED | st::MAX_HORZ | st::MAX_VERT, 2);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert]);
        let from = writes(&bed, w).len();
        bed.ask_state(w, 0, horz, 0);
        bed.settle();
        bed.mutter
            .toplevel_configure(toplevel, xdg, 220, 688, &[7, 8]);
        bed.settle();
        report(&mut bed, w, st::MAX_VERT, 3);
        bed.state.x.sync().unwrap();
        assert_eq!(writes(&bed, w)[from..], [vec![vert]], "every write since");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_report_flushed_before_the_request_does_not_undo_it() {
        use crate::xvfb::winsync::st;
        use crate::xvfb::wmstate::ADD;

        // E10, review 4 item 1 (iii), with the verifier's C3: the extension
        // reads the window's state when it flushes its report, so a report
        // flushed before it handled SetMaximized has a NEWER stamp than every
        // one taken and the old axes. It must not undo the request; the one
        // that carries the axis confirms it. A report that never carries an
        // asked axis lands at the bound (a refusal).
        let mut bed = bed!(false, []);
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        // up: its first frame is out (these are requests at run time)
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        let from = writes(&bed, w).len();
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        report(&mut bed, w, 0, 2);
        bed.state.x.sync().unwrap();
        report(&mut bed, w, st::MAX_VERT, 3);
        bed.state.x.sync().unwrap();
        assert_eq!(writes(&bed, w)[from..], [vec![vert]], "never []");
        // ADD HORZ, which the desktop never carries out
        bed.ask_state(w, ADD, horz, 0);
        bed.settle();
        report(&mut bed, w, st::MAX_VERT, 4);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert], "asked");
        advance(499);
        bed.settle();
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert], "in bound");
        advance(1);
        bed.settle();
        assert_eq!(
            window_state_atoms(&bed, w),
            vec![vert],
            "at the bound: the last report's axes"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_maximise_request_the_extension_refuses_leaves_the_property() {
        use crate::xvfb::winsync::{Event, Request};
        use crate::xvfb::wmstate::ADD;

        // E10: a SetMaximized the extension answered with an error did
        // nothing: the asked axis gives way to the desktop's last report at
        // once (no Changed comes for a state that did not change)
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        // up: its first frame is out (these are requests at run time)
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetMaximized {
                xid: w,
                axes: 2,
                on: true
            }]
        );
        assert_eq!(window_state_atoms(&bed, w), vec![vert], "at once");
        bed.state.sync_event(Event::Failed {
            xid: w,
            method: "SetMaximized",
            error: "org.freedesktop.DBus.Error.Failed: refused".into(),
            answered: true,
        });
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new(), "undone");
        // NoSuchWindow on a window the desktop reported already: told again
        // once (its reply can come after the report: other thread); a
        // second one undoes it, without a loop
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        let no_window = || Event::Failed {
            xid: w,
            method: "SetMaximized",
            error: "org.xwlbridge.Windows1.Error.NoSuchWindow: no window".into(),
            answered: true,
        };
        bed.state.sync_event(no_window());
        bed.state.x.sync().unwrap();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetMaximized {
                xid: w,
                axes: 2,
                on: true
            }],
            "told again"
        );
        assert_eq!(window_state_atoms(&bed, w), vec![vert], "kept");
        bed.state.sync_event(no_window());
        bed.state.x.sync().unwrap();
        assert_eq!(bed.state.sync.as_ref().unwrap().sent.len(), 1, "once");
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new(), "undone");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_horizontal_maximise_of_a_side_tiled_window_drops_the_tile_in_one_write() {
        use crate::xvfb::winsync::{Request, st};
        use crate::xvfb::wmstate::ADD;

        // E10, verifier (not blocking): GNOME's left half tile is the
        // vertical axis with the left edge (tiles left, top, bottom); mutter's
        // set_maximize_flags on a tiled window drops the tile and its
        // vertical axis first (window.c:2912-2920), so ADD HORZ writes [HORZ]
        // once, never [HORZ VERT]. A window maximised vertically only (no
        // side edge) keeps its vertical axis
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        for (tiled, states, after) in [
            (true, &[5, 7, 8][..], vec![horz]),
            (false, &[7, 8][..], vec![horz, vert]),
        ] {
            let w = bed.window((80, 80, 220, 140), false, &[]);
            bed.settle();
            bed.painted(w);
            report(&mut bed, w, 0, 1);
            let (toplevel, xdg) = toplevel_ids(&bed, w);
            bed.mutter
                .toplevel_configure(toplevel, xdg, 640, 688, states);
            bed.settle();
            report(&mut bed, w, st::MAX_VERT, 2);
            bed.state.x.sync().unwrap();
            assert_eq!(window_state_atoms(&bed, w), vec![vert], "tiled {tiled}");
            let from = writes(&bed, w).len();
            bed.state.sync.as_mut().unwrap().sent.clear();
            bed.ask_state(w, ADD, horz, 0);
            bed.settle();
            assert_eq!(
                bed.state.sync.as_ref().unwrap().sent,
                [Request::SetMaximized {
                    xid: w,
                    axes: 1,
                    on: true
                }]
            );
            // a report the extension flushed before it handled the request
            report(&mut bed, w, st::MAX_VERT, 3);
            bed.state.x.sync().unwrap();
            let reported = if tiled {
                st::MAX_HORZ
            } else {
                st::MAX_HORZ | st::MAX_VERT
            };
            report(&mut bed, w, reported, 4);
            bed.state.x.sync().unwrap();
            assert_eq!(
                writes(&bed, w)[from..].to_vec(),
                vec![after],
                "tiled {tiled}: one write"
            );
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_maximise_and_a_restore_back_to_back_leave_no_axis_after_the_restore() {
        use crate::xvfb::winsync::st;
        use crate::xvfb::wmstate::ADD;

        // E10, verifier V1: ADD both and REMOVE both in one flush. The
        // property follows each request at once; then the desktop's reports
        // (one flushed between the two requests, with both axes, then the
        // restored one) are taken before mutter's configures for them (the
        // main loop takes reports first), a maximised one (tiles 15) and
        // the restored one. No configure may write an axis back: every write
        // after the REMOVE's has no MAXIMIZED atom
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        let from = writes(&bed, w).len();
        bed.ask_state(w, ADD, horz, vert);
        bed.ask_state(w, 0, horz, vert);
        bed.settle();
        report(&mut bed, w, st::MAXIMIZED | st::MAX_HORZ | st::MAX_VERT, 2);
        report(&mut bed, w, 0, 3);
        bed.state.x.sync().unwrap();
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 1280, 688, &[1, 5, 6, 7, 8]);
        bed.settle();
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[]);
        bed.settle();
        assert_eq!(
            writes(&bed, w)[from..],
            [vec![horz, vert], vec![]],
            "every write since the ADD"
        );
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_restore_asked_in_the_maps_turn_goes_with_the_map_so_the_first_frame_is_normal() {
        use crate::xvfb::winsync::Request;

        // E10, verifier V2 (Wine: SW_SHOWMAXIMIZED, then SetWindowPlacement):
        // a window maximised before map whose client restores it in the
        // flush of the map. Both requests go in the Wayland batch of the map
        // (xdg-shell), so mutter answers both before the first buffer: no
        // buffer at the maximised size, unset_maximized before any buffer,
        // and no D-Bus SetMaximized (which reaches the shell apart from that
        // batch, after its maximised configure)
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 220, 140), false, &[vert, horz]);
        redirect(&bed, w);
        bed.ask_state(w, 0, horz, vert);
        bed.settle();
        // v_firsthold: the restore's configure keeps X's size and is the state the client asked for, so the draw
        // at its map is the first frame, with that configure (no draw comes for it: the first frame waited the
        // whole FIRST_HOLD for one, run_max_axes.sh's Wine case)
        assert_eq!(
            buffer_commits(&bed, w),
            vec![(220, 140)],
            "the first frame is the client's own size"
        );
        bed.damaged(w);
        bed.settle();
        assert!(
            buffer_commits(&bed, w).iter().all(|b| *b == (220, 140)),
            "never the maximised size: {:?}",
            buffer_commits(&bed, w)
        );
        let (toplevel, _) = toplevel_ids(&bed, w);
        let books = bed.mutter.books();
        let first_buffer = books
            .commits
            .iter()
            .position(|c| {
                c.buffer.is_some() && c.surface == bed.state.windows[&w].surface.id().protocol_id()
            })
            .expect("a buffer commit");
        assert!(
            books
                .state_requests
                .iter()
                .any(|&(t, op, before)| t == toplevel && op == 10 && before <= first_buffer),
            "unset_maximized before the first buffer: {:?}",
            books.state_requests
        );
        drop(books);
        assert!(
            !bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .any(|r| matches!(r, Request::SetMaximized { .. })),
            "no SetMaximized: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_maximise_asked_in_the_maps_turn_goes_with_the_map_so_the_first_frame_is_maximised() {
        use crate::xvfb::winsync::Request;
        use crate::xvfb::wmstate::ADD;

        // E10, verifier V2, the mirror case (Java: setVisible(true), then
        // setExtendedState(MAXIMIZED_BOTH); Wine): ADD both in the flush of
        // the map goes in the Wayland batch of the map, so the first buffer
        // is already the maximised size, never the client's own
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.ask_state(w, ADD, horz, vert);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            vec![(1280, 688)],
            "the first frame is the maximised size"
        );
        assert!(
            !bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .any(|r| matches!(r, Request::SetMaximized { .. })),
            "no SetMaximized: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert]);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn while_the_extension_is_away_a_maximise_goes_to_xdg_shell() {
        use crate::xvfb::winsync::Request;
        use crate::xvfb::wmstate::ADD;

        // E10, verifier F1: at the lock screen (the extension's metadata
        // has no session-modes) or with the extension disabled, window state
        // does not sync and a SetMaximized would be dropped: a maximise goes
        // to xdg-shell as without the feature, both axes for one too
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        bed.state.sync_available(false);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        let (toplevel, _) = toplevel_ids(&bed, w);
        let before = bed.mutter.books().state_requests.len();
        bed.ask_state(w, ADD, horz, vert);
        bed.settle();
        bed.ask_state(w, 0, horz, vert);
        bed.settle();
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        let ops: Vec<u16> = bed.mutter.books().state_requests[before..]
            .iter()
            .filter(|r| r.0 == toplevel)
            .map(|r| r.1)
            .collect();
        assert_eq!(ops, [9, 10, 9], "set, unset, set (one axis: both)");
        assert!(
            !bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .any(|r| matches!(r, Request::SetMaximized { .. })),
            "no SetMaximized: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_maximise_that_overtook_the_tag_is_told_again_after_a_roundtrip_or_at_the_first_report() {
        use crate::xvfb::winsync::{Event, Request, st};
        use crate::xvfb::wmstate::ADD;

        // E10, verifier F2: a SetMaximized told before the desktop knew the
        // window got NoSuchWindow. Its axis stays in the property (no bound
        // while it waits) and it is told again once: after one Wayland
        // roundtrip (mutter has the window's tag by its done, review item 3),
        // or at the desktop's first report if that comes first, which
        // predates it and so does not undo it; the report that carries it
        // confirms it (one write in all)
        let mut bed = bed!(false, []);
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let no_window = |xid| Event::Failed {
            xid,
            method: "SetMaximized",
            error: "org.xwlbridge.Windows1.Error.NoSuchWindow: no window".into(),
            answered: true,
        };
        let sent = |bed: &Bed| bed.state.sync.as_ref().unwrap().sent.clone();
        let vert_on = |xid| Request::SetMaximized {
            xid,
            axes: 2,
            on: true,
        };
        // no report before the roundtrip: told again at its done
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_event(no_window(w));
        assert_eq!(sent(&bed), [], "not before mutter has the tag");
        bed.settle();
        assert_eq!(sent(&bed), [vert_on(w)], "told again after one roundtrip");
        assert_eq!(window_state_atoms(&bed, w), vec![vert], "kept");
        // the first report comes first: told again there, and not again at
        // the roundtrip
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        let from = writes(&bed, w).len();
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_event(no_window(w));
        advance(2000);
        bed.state.axes_due();
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![vert], "kept, unbounded");
        assert_eq!(sent(&bed), [], "not yet");
        report(&mut bed, w, 0, 1);
        bed.state.x.sync().unwrap();
        assert_eq!(sent(&bed), [vert_on(w)], "told again at the first report");
        assert_eq!(
            window_state_atoms(&bed, w),
            vec![vert],
            "the report predates it"
        );
        bed.settle();
        assert_eq!(sent(&bed), [vert_on(w)], "once");
        report(&mut bed, w, st::MAX_VERT, 2);
        bed.state.x.sync().unwrap();
        assert_eq!(writes(&bed, w)[from..], [vec![vert]], "one write");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_fullscreen_asked_right_after_a_maximise_through_the_extension_waits_for_its_answer() {
        use crate::xvfb::winsync::{Event, Request};
        use crate::xvfb::wmstate::ADD;

        // E10 (run_bridge_sync.sh state: a normal window asks for a maximise
        // and fullscreen back to back): the maximise of a window the desktop
        // reported goes to the extension (D-Bus), the fullscreen to
        // xdg-shell, and the shell reads the two apart. A fullscreen window
        // cannot be maximised (mutter's recalc_features; the extension
        // unmaximises it instead): measured, the fullscreen overtook the
        // maximise and the window ended fullscreen and not maximised, where
        // GNOME's own Xwayland has both, in the client's order. The
        // fullscreen request goes once the extension answered the maximise;
        // the property has FULLSCREEN from the request on, and the
        // maximise's configure meanwhile does not take it out
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let full = bed.atom(b"_NET_WM_STATE_FULLSCREEN");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        let fullscreens = |bed: &Bed| {
            bed.mutter
                .books()
                .state_requests
                .iter()
                .filter(|r| r.0 == toplevel && r.1 == 11)
                .count()
        };
        bed.ask_state(w, ADD, horz, vert);
        bed.ask_state(w, ADD, full, 0);
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .contains(&Request::SetMaximized {
                    xid: w,
                    axes: 3,
                    on: true
                }),
            "the maximise goes to the extension"
        );
        assert_eq!(fullscreens(&bed), 0, "not before the maximise's answer");
        assert!(
            window_state_atoms(&bed, w).contains(&full),
            "the property has it at once"
        );
        // the extension maximises it (mutter's configure), then answers
        bed.mutter
            .toplevel_configure(toplevel, xdg, 1280, 688, &[1, 5, 6, 7, 8]);
        bed.settle();
        assert!(
            window_state_atoms(&bed, w).contains(&full),
            "the maximise's configure does not take it out"
        );
        bed.state.sync_event(Event::Maximized { xid: w });
        bed.settle();
        assert_eq!(fullscreens(&bed), 1, "after the answer");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_maximise_that_overtook_the_tag_before_the_first_frame_is_told_again_before_any_buffer() {
        use crate::xvfb::winsync::{Event, Request};
        use crate::xvfb::wmstate::ADD;

        // E10, review item 3: a one-axis request in the flush of the map
        // whose SetMaximized reached the shell before the window's tag
        // (NoSuchWindow) cannot wait for the desktop's first report: the
        // extension reports a window only once it has shown. It is told
        // again one roundtrip after the answer (the map's batch, the tag
        // included, is ahead of that roundtrip, and the extension tracks the
        // window as its tag is set), before any buffer, so the first buffer
        // is the state asked for: not the client's own size (ADD), nor the
        // maximised size the request undoes (pre-map both, REMOVE HORZ). The
        // fake clock stays short of the bound
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let no_window = |xid| Event::Failed {
            xid,
            method: "SetMaximized",
            error: "org.xwlbridge.Windows1.Error.NoSuchWindow: no window".into(),
            answered: true,
        };
        let sent = |bed: &Bed| bed.state.sync.as_ref().unwrap().sent.clone();
        // ADD VERT in the map's flush
        let w = bed.window((20, 20, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_event(no_window(w));
        assert_eq!(sent(&bed), [], "not before mutter has the tag");
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            sent(&bed),
            [Request::SetMaximized {
                xid: w,
                axes: 2,
                on: true
            }],
            "told again after one roundtrip"
        );
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "before any buffer"
        );
        assert_eq!(window_state_atoms(&bed, w), vec![vert], "kept");
        // the extension carries it out: mutter's tiled configure, its answer
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 220, 688, &[7, 8]);
        bed.state.sync_event(Event::Maximized { xid: w });
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            vec![(220, 688)],
            "the first buffer is the axis asked for"
        );
        // pre-map both (xdg-shell, in the map's batch), REMOVE HORZ in the
        // map's flush
        let w = bed.window((40, 40, 220, 140), false, &[vert, horz]);
        redirect(&bed, w);
        bed.ask_state(w, 0, horz, 0);
        bed.settle();
        assert_eq!(x_size(&bed, w), (1280, 688), "the at-map maximise came");
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_event(no_window(w));
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            sent(&bed),
            [Request::SetMaximized {
                xid: w,
                axes: 1,
                on: false
            }],
            "told again after one roundtrip"
        );
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "not the maximised frame the request undoes"
        );
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 0, 688, &[7, 8]);
        bed.state.sync_event(Event::Maximized { xid: w });
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(buffer_commits(&bed, w), vec![(220, 688)]);
        assert_eq!(window_state_atoms(&bed, w), vec![vert]);
        // ADD VERT told again, then REMOVE VERT before the first frame: the
        // retold call is answered first, and the frame waits for the
        // REMOVE's answer too (every call told is counted)
        let w = bed.window((60, 60, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        bed.state.sync_event(no_window(w));
        bed.settle();
        bed.ask_state(w, 0, vert, 0);
        bed.damaged(w);
        bed.settle();
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 220, 688, &[7, 8]);
        bed.state.sync_event(Event::Maximized { xid: w });
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "the REMOVE is not answered yet"
        );
        bed.mutter.toplevel_configure(toplevel, xdg, 220, 140, &[]);
        bed.state.sync_event(Event::Maximized { xid: w });
        bed.settle();
        bed.damaged(w);
        bed.settle();
        let commits = buffer_commits(&bed, w);
        assert!(
            !commits.is_empty() && commits.iter().all(|c| *c == (220, 140)),
            "its own size: {commits:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_one_axis_restore_in_the_maps_turn_of_a_maximised_window_waits_for_the_other_axis_alone() {
        use crate::xvfb::winsync::Request;

        // E10, verifier V2: a window maximised before map (xdg-shell, both
        // axes) whose client restores one axis in the flush of the map: the
        // first frame waits for the configure that carries exactly the axis
        // left (VERT: tiled top and bottom, no MAXIMIZED), not the at-map
        // maximised one, which the request undoes. That configure leaves the
        // width to the client (mutter saved no rectangle for a window
        // maximised before its first commit): the client's own width, not
        // the work area's it has from the at-map maximise (GNOME's own
        // Xwayland: 220x688, measured)
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // (the bound never passes here: `axes_due` is tested on its own)
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 220, 140), false, &[vert, horz]);
        redirect(&bed, w);
        bed.ask_state(w, 0, horz, 0);
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .contains(&Request::SetMaximized {
                    xid: w,
                    axes: 1,
                    on: false
                }),
            "one axis: the extension"
        );
        assert_eq!(x_size(&bed, w), (1280, 688), "the at-map maximise came");
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "not the maximised frame the request undoes"
        );
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 0, 688, &[7, 8]);
        bed.settle();
        assert_eq!(x_size(&bed, w), (220, 688), "its own width");
        bed.damaged(w);
        bed.settle();
        assert_eq!(buffer_commits(&bed, w), vec![(220, 688)]);
        assert_eq!(window_state_atoms(&bed, w), vec![vert]);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_one_axis_maximise_asked_in_the_maps_turn_holds_the_first_frame_for_its_configure() {
        use crate::xvfb::winsync::{Event, Request};
        use crate::xvfb::wmstate::ADD;

        // E10, verifier V2: a one-axis ADD in the flush of the map (it can
        // only go to the extension) waits, as a pre-map one-axis maximise
        // does, for the configure that carries its axis, so the client's own
        // size is never painted first. The window has no position hints, so
        // mutter places it (on GNOME's own Xwayland too: it places the X
        // window at manage, before the request; measured, centred on the
        // free axis): no position is told
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // (the bound never passes here: `axes_due` is tested on its own)
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((20, 20, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        let sent: Vec<Request> = bed
            .state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Request::SetInitialPosition { .. } | Request::SetMaximized { .. }
                )
            })
            .cloned()
            .collect();
        assert_eq!(
            sent,
            [Request::SetMaximized {
                xid: w,
                axes: 2,
                on: true
            }],
            "the axis, and no position"
        );
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "not at its own size before the axis is configured"
        );
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        bed.mutter
            .toplevel_configure(toplevel, xdg, 220, 688, &[7, 8]);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(buffer_commits(&bed, w), vec![(220, 688)]);
        // and a REMOVE of it before the first frame (both in the map's
        // flush): no configure says no axis, and the extension reports no
        // window before its first show. The frame waits for the extension's
        // answers to both calls (it carries a call out before it answers it,
        // mutter's configures for it then) and one roundtrip after the last,
        // then goes at its own size; the fake clock stays short of the bound
        let w2 = bed.window((40, 40, 220, 140), false, &[]);
        redirect(&bed, w2);
        bed.ask_state(w2, ADD, vert, 0);
        bed.ask_state(w2, 0, vert, 0);
        bed.settle();
        assert!(
            bed.state.windows[&w2]
                .first_axes
                .is_some_and(|(a, _)| a == 0)
        );
        bed.damaged(w2);
        bed.settle();
        assert_eq!(buffer_commits(&bed, w2), Vec::<(i32, i32)>::new());
        let (toplevel, xdg) = toplevel_ids(&bed, w2);
        // the ADD carried out and answered: its tiled configure, its answer
        bed.mutter
            .toplevel_configure(toplevel, xdg, 220, 688, &[7, 8]);
        bed.state.sync_event(Event::Maximized { xid: w2 });
        bed.settle();
        bed.damaged(w2);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w2),
            Vec::<(i32, i32)>::new(),
            "the REMOVE is not answered yet"
        );
        // the REMOVE: mutter's untiled configure, then its answer
        bed.mutter.toplevel_configure(toplevel, xdg, 220, 140, &[]);
        bed.state.sync_event(Event::Maximized { xid: w2 });
        bed.settle();
        bed.damaged(w2);
        bed.settle();
        let commits = buffer_commits(&bed, w2);
        assert!(
            !commits.is_empty() && commits.iter().all(|c| *c == (220, 140)),
            "its own size: {commits:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_axis_taken_back_in_the_maps_turn_waits_for_the_extensions_answer_and_a_roundtrip()
    {
        use crate::xvfb::winsync::{Event, Request};

        // E10, verifier V2 and review item 1 (measured: the request's D-Bus
        // call can reach the shell after the extension applied the pre-map
        // axis at track time): pre-map VERT, REMOVE VERT in the flush of the
        // map. mutter's tiled configure for the pre-map axis can come first,
        // no configure says the axis is gone, and the extension reports no
        // window before its first show. The extension carries the request out
        // before it answers it, and mutter sends the configures for it then
        // (meta_window_wayland_configure): the first frame waits for that
        // answer and one roundtrip after it (`AxesMark`), then goes at the
        // client's own size, never the tiled one, long before the bound (the
        // fake clock stays short of it)
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((20, 20, 220, 140), false, &[vert]);
        redirect(&bed, w);
        bed.ask_state(w, 0, vert, 0);
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .contains(&Request::SetMaximized {
                    xid: w,
                    axes: 2,
                    on: false
                })
        );
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new(), "at once");
        bed.damaged(w);
        bed.settle();
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        // the pre-map axis, applied at track time
        bed.mutter
            .toplevel_configure(toplevel, xdg, 0, 720, &[7, 8]);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "not the tiled size"
        );
        // the request carried out: mutter's untiled configure
        bed.mutter.toplevel_configure(toplevel, xdg, 220, 140, &[]);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "nothing before the extension's answer"
        );
        // its answer: one roundtrip more, not at the answer itself
        bed.state.sync_event(Event::Maximized { xid: w });
        assert!(
            bed.state.windows[&w].first_axes.is_some(),
            "held until the roundtrip"
        );
        bed.settle();
        bed.damaged(w);
        bed.settle();
        let commits = buffer_commits(&bed, w);
        assert!(
            !commits.is_empty() && commits.iter().all(|c| *c == (220, 140)),
            "only its own size: {commits:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_one_axis_maximise_the_desktop_answered_without_carrying_it_out_shows_the_first_frame() {
        use crate::xvfb::winsync::Event;
        use crate::xvfb::wmstate::ADD;

        // E10, review item 1: one roundtrip after the extension's answer
        // every configure for the request is in, so a first frame held for
        // axes no configure carried (mutter unmaximises a window it cannot
        // maximise instead, the extension's _setMaximized) goes as the
        // desktop has it, the client's own size, and does not wait for the
        // bound (the fake clock stays short of it)
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((20, 20, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "held for the axis"
        );
        bed.state.sync_event(Event::Maximized { xid: w });
        bed.settle();
        bed.damaged(w);
        bed.settle();
        let commits = buffer_commits(&bed, w);
        assert!(
            !commits.is_empty() && commits.iter().all(|c| *c == (220, 140)),
            "as the desktop has it: {commits:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_half_tile_from_full_maximise_goes_straight_to_the_vertical_axis() {
        use crate::xvfb::winsync::st;

        // E10, review 4 item 1 (iv): GNOME tiles a maximised window to the
        // left half (keybindings.c:2126, meta_window_tile): one
        // set_net_wm_state, [H V] to [V]. Its configure has the edges
        // left+top+bottom (13) and no MAXIMIZED: the property waits for the
        // report instead of clearing both axes
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((80, 80, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        report(&mut bed, w, 0, 1);
        let (toplevel, xdg) = toplevel_ids(&bed, w);
        // the desktop maximises it (a double click on its header)
        bed.mutter
            .toplevel_configure(toplevel, xdg, 1280, 688, &[1, 5, 6, 7, 8]);
        bed.settle();
        report(&mut bed, w, st::MAXIMIZED | st::MAX_HORZ | st::MAX_VERT, 2);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert]);
        let from = writes(&bed, w).len();
        bed.mutter
            .toplevel_configure(toplevel, xdg, 640, 688, &[5, 7, 8]);
        bed.settle();
        assert_eq!(x_size(&bed, w), (640, 688));
        report(&mut bed, w, st::MAX_VERT, 3);
        bed.state.x.sync().unwrap();
        assert_eq!(writes(&bed, w)[from..], [vec![vert]], "[H V] -> [V]");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_maximize_axes_configures_still_say_the_axes() {
        use crate::xvfb::winsync::st;

        // E10, review 4 item 1 (v): an extension without the feature, and a
        // window the extension has never reported, keep today's behaviour:
        // the configure's MAXIMIZED is both axes, on and off
        for features in [&["state"][..], &["state", "maximize-axes"][..]] {
            let mut bed = bed!(false, []);
            set_sync_scale(&mut bed, 1);
            sync_features(&mut bed, features);
            bed.state.announce_wm().unwrap();
            let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
            let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
            let w = bed.window((80, 80, 220, 140), false, &[]);
            bed.settle();
            if features.len() == 1 {
                bed.painted(w);
                report(&mut bed, w, 0, 1);
            }
            let (toplevel, xdg) = toplevel_ids(&bed, w);
            bed.mutter
                .toplevel_configure(toplevel, xdg, 1280, 688, &[1, 5, 6, 7, 8]);
            bed.settle();
            assert_eq!(
                window_state_atoms(&bed, w),
                vec![horz, vert],
                "{features:?}"
            );
            bed.mutter
                .toplevel_configure(toplevel, xdg, 640, 688, &[5, 7, 8]);
            bed.settle();
            assert_eq!(
                window_state_atoms(&bed, w),
                Vec::<u32>::new(),
                "{features:?}: the configure clears both"
            );
            if features.len() == 1 {
                // and the extension's axis bits are not its feature's
                report(&mut bed, w, st::MAX_VERT, 2);
                bed.state.x.sync().unwrap();
                assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new());
            }
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_maximize_axes_a_one_axis_map_keeps_todays_behaviour() {
        use crate::xvfb::winsync::Request;

        // E10: an extension without the feature gets no maximize_axes key
        // and the one-axis request is still not carried out (as before)
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((20, 20, 200, 150), false, &[vert]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
                workspace: None,
            }],
            "no maximize_axes key without the feature"
        );
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn runtime_maximize_requests_keep_each_axis_apart() {
        use crate::xvfb::winsync::Request;
        use crate::xvfb::wmstate::{ADD, TOGGLE};

        // E10, as mutter measured: ADD/REMOVE/TOGGLE name the axis they
        // carry out and leave the other alone; TOGGLE tests the horizontal
        // axis but removes only the named one
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        // up: its first frame is out (these are requests at run time)
        bed.painted(w);
        let step = |bed: &mut Bed, action, atom, sent: Request, atoms: Vec<u32>| {
            bed.state.sync.as_mut().unwrap().sent.clear();
            bed.ask_state(w, action, atom, 0);
            bed.settle();
            assert_eq!(bed.state.sync.as_ref().unwrap().sent, [sent]);
            assert_eq!(window_state_atoms(bed, w), atoms);
        };
        step(
            &mut bed,
            ADD,
            vert,
            Request::SetMaximized {
                xid: w,
                axes: 2,
                on: true,
            },
            vec![vert],
        );
        step(
            &mut bed,
            ADD,
            horz,
            Request::SetMaximized {
                xid: w,
                axes: 1,
                on: true,
            },
            vec![horz, vert],
        );
        // both axes on: TOGGLE VERT tests HORZ (on) and so removes VERT only
        step(
            &mut bed,
            TOGGLE,
            vert,
            Request::SetMaximized {
                xid: w,
                axes: 2,
                on: false,
            },
            vec![horz],
        );
        step(
            &mut bed,
            0,
            horz,
            Request::SetMaximized {
                xid: w,
                axes: 1,
                on: false,
            },
            Vec::new(),
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn desktop_maximize_bits_follow_each_atom_both_ways() {
        use crate::xvfb::winsync::st;

        // E10: each Changed bit maps to its own atom, so the property mirrors
        // the desktop exactly (a half tile reports only VERT), and a desktop
        // without the feature changes nothing
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(w);
        report(&mut bed, w, st::MAX_VERT, 1);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![vert], "VERT only");
        report(&mut bed, w, st::MAX_HORZ, 2);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![horz], "HORZ only");
        report(&mut bed, w, st::MAX_HORZ | st::MAX_VERT, 3);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert], "both axes");
        report(&mut bed, w, 0, 4);
        bed.state.x.sync().unwrap();
        assert_eq!(window_state_atoms(&bed, w), Vec::<u32>::new(), "neither");

        let mut old = bed!(false, []);
        set_sync_scale(&mut old, 1);
        sync_features(&mut old, &["state"]);
        old.state.announce_wm().unwrap();
        let vert = old.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = old.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = old.window((20, 20, 200, 150), false, &[]);
        old.settle();
        old.painted(w);
        report(&mut old, w, st::MAX_VERT | st::MAX_HORZ, 1);
        old.state.x.sync().unwrap();
        assert_eq!(
            window_state_atoms(&old, w),
            Vec::<u32>::new(),
            "old extension: no axis bits"
        );
        let _ = (vert, horz);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_maximize_axes_a_runtime_one_axis_request_still_maximises_both() {
        use crate::xvfb::winsync::Request;
        use crate::xvfb::wmstate::ADD;

        // E10: an extension without the feature gets no SetMaximized and the
        // window maximises whole, as before
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.ask_state(w, ADD, vert, 0);
        bed.settle();
        assert!(
            !bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .any(|r| matches!(r, Request::SetMaximized { .. })),
            "no SetMaximized without the feature: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
        assert_eq!(window_state_atoms(&bed, w), vec![horz, vert]);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_iconic_map_is_minimised_before_its_first_frame_and_not_again_after() {
        use crate::xvfb::winsync::Request;

        // V26, UX-07: a WM_HINTS IconicState window must not paint a frame.
        // With `initial-minimized` the initial state asks the desktop to
        // minimise it before its first show, and E6's after-first-frame
        // minimise is skipped for it.
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "initial-minimized"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_wm_hints_iconic(&bed, w);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: Some(true),
                maximize_axes: None,
            }],
            "the initial state asks for the pre-map minimise"
        );
        // let the first frame be painted: the after-first-frame minimise
        // must not come
        redirect(&bed, w);
        {
            let s = bed.state.windows.get_mut(&w).unwrap();
            s.frames = 0;
            s.first_size = false;
            s.commit_hold.clear();
            s.dirty = true;
        }
        bed.settle();
        bed.state.paint(w);
        bed.settle();
        assert!(
            bed.mutter.books().minimizes.is_empty(),
            "no second minimise after the first frame: {:?}",
            bed.mutter.books().minimizes
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_initial_minimized_an_iconic_map_is_still_minimised_after_its_first_frame() {
        use crate::xvfb::winsync::Request;

        // V26: an extension without the feature keeps E6's behaviour (the
        // initial state carries no minimized key, the first frame then
        // minimises)
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_wm_hints_iconic(&bed, w);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }],
            "no minimized key without the feature"
        );
        redirect(&bed, w);
        {
            let s = bed.state.windows.get_mut(&w).unwrap();
            s.frames = 0;
            s.first_size = false;
            s.commit_hold.clear();
            s.dirty = true;
        }
        bed.settle();
        bed.state.paint(w);
        bed.settle();
        let toplevel = match &bed.state.windows[&w].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };
        assert_eq!(
            bed.mutter.books().minimizes,
            [toplevel],
            "E6 minimises it after the first frame"
        );
    }

    /// `_NET_WM_ALLOWED_ACTIONS` of `w` on the X server.
    fn allowed_action_atoms(bed: &Bed, w: Window) -> Vec<u32> {
        let prop = bed.atom(b"_NET_WM_ALLOWED_ACTIONS");
        bed.client
            .get_property(false, w, prop, AtomEnum::ATOM, 0, 64)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .map(|v| v.collect())
            .unwrap_or_default()
    }

    /// Sets `WM_NORMAL_HINTS`' minimum and maximum size (`0`: none).
    fn set_size_hints(bed: &Bed, w: Window, min: (u32, u32), max: (u32, u32)) {
        let flags = (1 << 4) | (1 << 5);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &[flags, 0, 0, 0, 0, min.0, min.1, max.0, max.1],
            )
            .unwrap();
    }

    /// Sets `_MOTIF_WM_HINTS.functions` (flags 1, the given function bits).
    fn set_motif_functions(bed: &Bed, w: Window, funcs: u32) {
        let prop = bed.atom(b"_MOTIF_WM_HINTS");
        bed.client
            .change_property32(PropMode::REPLACE, w, prop, prop, &[1, funcs, 0, 0, 0])
            .unwrap();
    }

    #[test]
    fn a_fixed_size_dialog_publishes_no_resize_or_maximize_actions() {
        // S4/W10: the bridge publishes mutter's allowed actions; a DIALOG
        // that declared a fixed size may not be resized or maximised
        // (nor minimised: mutter's dialog rule)
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let resize = bed.atom(b"_NET_WM_ACTION_RESIZE");
        let max_horz = bed.atom(b"_NET_WM_ACTION_MAXIMIZE_HORZ");
        let max_vert = bed.atom(b"_NET_WM_ACTION_MAXIMIZE_VERT");
        let minimize = bed.atom(b"_NET_WM_ACTION_MINIMIZE");
        let close = bed.atom(b"_NET_WM_ACTION_CLOSE");
        let dialog = bed.atom(b"_NET_WM_WINDOW_TYPE_DIALOG");
        let w = unmapped_window(&bed, (20, 20, 200, 120));
        let prop = bed.atom(b"_NET_WM_WINDOW_TYPE");
        bed.client
            .change_property32(PropMode::REPLACE, w, prop, AtomEnum::ATOM, &[dialog])
            .unwrap();
        set_size_hints(&bed, w, (200, 120), (200, 120));
        bed.client.map_window(w).unwrap();
        bed.settle();
        let allowed = allowed_action_atoms(&bed, w);
        assert!(allowed.contains(&close), "{allowed:?}");
        for atom in [resize, max_horz, max_vert, minimize] {
            assert!(!allowed.contains(&atom), "allowed actions: {allowed:?}");
        }
        // a maximise request for it is refused: the window stays normal
        let (vert, horz) = (
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
        );
        bed.ask_state(w, 1, vert, horz);
        bed.settle();
        assert!(!bed.state.windows[&w].maximized, "not maximised");
        assert!(!bed.state.windows[&w].wm.max_horz);
        assert!(!bed.state.windows[&w].wm.max_vert);
    }

    #[test]
    fn a_skip_taskbar_window_has_no_minimize_button() {
        // W6/S4: a skip-taskbar window loses the minimise function, so its
        // title bar has no minimise button (it would be lost otherwise)
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let skip = bed.atom(b"_NET_WM_STATE_SKIP_TASKBAR");
        let w = bed.window((20, 20, 220, 140), false, &[skip]);
        bed.settle();
        let d = bed.state.windows[&w].decision;
        assert!(!d.minimize, "no minimise button: {d:?}");
        assert!(d.close && d.maximize && d.move_ && d.resize, "{d:?}");
        let min = bed.atom(b"_NET_WM_ACTION_MINIMIZE");
        assert!(!allowed_action_atoms(&bed, w).contains(&min));
    }

    #[test]
    fn motif_no_maximize_removes_the_button_and_the_atoms() {
        // S4/W10: Motif's MWM_FUNC_ALL removes the listed functions; the
        // header and _NET_WM_ALLOWED_ACTIONS follow the same features, also
        // when the hint changes after the map
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 220, 140), false, &[]);
        bed.settle();
        let (vert, horz) = (
            bed.atom(b"_NET_WM_ACTION_MAXIMIZE_VERT"),
            bed.atom(b"_NET_WM_ACTION_MAXIMIZE_HORZ"),
        );
        assert!(allowed_action_atoms(&bed, w).contains(&horz));
        assert!(bed.state.windows[&w].decision.maximize);
        let all = 1;
        let maximize = 1 << 4;
        set_motif_functions(&bed, w, all | maximize);
        bed.settle();
        let d = bed.state.windows[&w].decision;
        assert!(!d.maximize, "no maximise button: {d:?}");
        assert!(d.close && d.minimize && d.resize && d.move_, "{d:?}");
        let allowed = allowed_action_atoms(&bed, w);
        assert!(
            !allowed.contains(&horz) && !allowed.contains(&vert),
            "{allowed:?}"
        );
        for atom in [
            b"_NET_WM_ACTION_CLOSE".as_slice(),
            b"_NET_WM_ACTION_MINIMIZE".as_slice(),
            b"_NET_WM_ACTION_RESIZE".as_slice(),
        ] {
            assert!(allowed.contains(&bed.atom(atom)), "{allowed:?}");
        }
    }

    #[test]
    fn configure_bounds_clamp_the_first_size_of_an_over_tall_window() {
        // S9b: mutter sends the work area (1280x688) as configure_bounds
        // before the first configure; GNOME's own Xwayland cuts an over-tall
        // window's first size to it at manage (measured on R: 1000x2000 ->
        // 1000x688, 1280x2000 -> 1280x688, 3000x400 -> 1280x400, before its
        // later maximise configure). The X window is told that size with a
        // ConfigureWindow (its ConfigureNotify is the size read back here).
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        for (asked, expected) in [
            ((20, 20, 1000, 2000), (1000, 688)),
            ((20, 20, 1280, 2000), (1280, 688)),
            ((20, 20, 3000, 400), (1280, 400)),
            ((20, 20, 1290, 400), (1280, 400)),
            // inside the bounds: no shrink
            ((20, 20, 1000, 600), (1000, 600)),
        ] {
            let w = bed.window(asked, false, &[]);
            bed.settle();
            assert_eq!(x_size(&bed, w), expected, "asked {asked:?}");
            bed.client.destroy_window(w).unwrap();
            bed.settle();
        }
    }

    #[test]
    fn a_v3_compositor_leaves_an_over_tall_window_at_its_size() {
        // S9b: without configure_bounds (xdg-shell v3) the first size is the
        // client's, as before
        let Some(mut bed) = Bed::with_wm_base_version(true, [], true, false, 3) else {
            return;
        };
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 1280, 2000), false, &[]);
        bed.settle();
        assert_eq!(x_size(&bed, w), (1280, 2000));
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn configure_bounds_counts_the_header_in_x_pixels_at_hidpi() {
        // S9b: the window geometry cut to the bounds is in X pixels, so the
        // header adds its X size (46 logical -> 92 X at S=2), not its logical
        // size. Bounds 500x300 logical are 1000x600 X: this window's geometry
        // is 500x612, so only the header is cut (content 500x508).
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 2);
        bed.mutter.books().bounds = Some((500, 300));
        let w = bed.window((20, 20, 500, 520), false, &[]);
        bed.settle();
        assert_eq!(x_size(&bed, w), (500, 508));
    }

    #[test]
    fn wm_capabilities_gate_the_buttons_and_allowed_actions() {
        // S9b: mutter 50.1 announces all four; a compositor that does not
        // announce maximize has no maximise button and no MAXIMIZE_* atom.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        // window_menu, fullscreen, minimize: no maximize
        bed.mutter.books().capabilities = Some(vec![1, 3, 4]);
        let w = unmapped_window(&bed, (20, 20, 220, 140));
        // WM_NORMAL_HINTS makes mutter (and the bridge) write the hint
        set_size_hints(&bed, w, (0, 0), (0, 0));
        bed.client.map_window(w).unwrap();
        bed.settle();
        let d = bed.state.windows[&w].decision;
        assert!(!d.maximize, "no maximise button: {d:?}");
        assert!(d.minimize && d.close && d.move_ && d.resize, "{d:?}");
        let allowed = allowed_action_atoms(&bed, w);
        let (horz, vert) = (
            bed.atom(b"_NET_WM_ACTION_MAXIMIZE_HORZ"),
            bed.atom(b"_NET_WM_ACTION_MAXIMIZE_VERT"),
        );
        assert!(
            !allowed.contains(&horz) && !allowed.contains(&vert),
            "{allowed:?}"
        );
        for atom in [
            b"_NET_WM_ACTION_MINIMIZE".as_slice(),
            b"_NET_WM_ACTION_FULLSCREEN".as_slice(),
            b"_NET_WM_ACTION_CLOSE".as_slice(),
        ] {
            assert!(allowed.contains(&bed.atom(atom)), "{allowed:?}");
        }
    }

    #[test]
    fn a_v4_compositor_does_not_gate_wm_capabilities() {
        // S9b: v4 has configure_bounds but no wm_capabilities; a capability
        // list sent by mistake is ignored, so the buttons stay as before.
        let Some(mut bed) = Bed::with_wm_base_version(true, [], true, false, 4) else {
            return;
        };
        bed.state.announce_wm().unwrap();
        bed.mutter.books().capabilities = Some(Vec::new());
        bed.mutter.books().capabilities_any_version = true;
        let w = unmapped_window(&bed, (20, 20, 1280, 2000));
        set_size_hints(&bed, w, (0, 0), (0, 0));
        bed.client.map_window(w).unwrap();
        bed.settle();
        // v4 bounds still clamp the first size
        assert_eq!(x_size(&bed, w), (1280, 688));
        let d = bed.state.windows[&w].decision;
        assert!(d.maximize && d.minimize, "{d:?}");
        let allowed = allowed_action_atoms(&bed, w);
        assert!(
            allowed.contains(&bed.atom(b"_NET_WM_ACTION_MAXIMIZE_HORZ")),
            "{allowed:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_plain_window_has_no_allowed_actions_hint_as_on_mutter() {
        // S4: mutter writes _NET_WM_ALLOWED_ACTIONS only when the actions
        // differ from its cached default (every action): a plain window has
        // none on GNOME's own Xwayland (measured); a restriction writes it,
        // and lifting it again writes the full list
        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["below", "workspace", "initial-state"]);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 220, 140), false, &[]);
        bed.settle();
        assert_eq!(allowed_action_atoms(&bed, w), Vec::<u32>::new(), "no hint");
        set_motif_functions(&bed, w, 1 | (1 << 4));
        bed.settle();
        let horz = bed.atom(b"_NET_WM_ACTION_MAXIMIZE_HORZ");
        let restricted = allowed_action_atoms(&bed, w);
        assert!(
            !restricted.is_empty() && !restricted.contains(&horz),
            "{restricted:?}"
        );
        set_motif_functions(&bed, w, 1);
        bed.settle();
        assert!(
            allowed_action_atoms(&bed, w).contains(&horz),
            "the full list again"
        );
        // a client that set WM_NORMAL_HINTS (every Xt/GTK/Qt app) gets the
        // hint at manage, with every action, as mutter's initial
        // recalc_features writes it (measured: xlogo, a one-axis-fixed window)
        let hinted = unmapped_window(&bed, (300, 20, 220, 140));
        set_size_hints(&bed, hinted, (220, 0), (220, 0));
        bed.client.map_window(hinted).unwrap();
        bed.settle();
        assert!(
            allowed_action_atoms(&bed, hinted).contains(&horz),
            "WM_NORMAL_HINTS set: written at manage, with maximise"
        );
    }

    /// Sets `_NET_WM_WINDOW_TYPE` (before the map) to the atoms `names`.
    #[cfg(feature = "gnome")]
    fn set_window_type(bed: &Bed, w: Window, names: &[&[u8]]) {
        let prop = bed.atom(b"_NET_WM_WINDOW_TYPE");
        let atoms: Vec<u32> = names.iter().map(|n| bed.atom(n)).collect();
        bed.client
            .change_property32(PropMode::REPLACE, w, prop, AtomEnum::ATOM, &atoms)
            .unwrap();
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_utility_window_is_told_its_type_before_the_first_frame() {
        use crate::xvfb::winsync::Request;

        // E2/BL-3: the declared type goes in the one initial state the
        // extension applies before the first show, so a panel does not take
        // the keyboard when it maps
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "window-type"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_window_type(&bed, w, &[b"_NET_WM_WINDOW_TYPE_UTILITY"]);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialPosition {
                    xid: w,
                    x: 20,
                    y: 20,
                },
                Request::SetInitialState {
                    xid: w,
                    workspace: None,
                    above: false,
                    attention: false,
                    type_: 1,
                    skip_taskbar: None,
                    user_time: None,
                    no_input: None,
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
            ],
            "UTILITY as type 1, before the first show"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_normal_window_is_not_told_a_type() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "window-type"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_window_type(&bed, w, &[b"_NET_WM_WINDOW_TYPE_NORMAL"]);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }],
            "NORMAL is 0: no key"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_window_type_feature_no_type_is_sent() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "skip-taskbar"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_window_type(&bed, w, &[b"_NET_WM_WINDOW_TYPE_UTILITY"]);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialPosition {
                    xid: w,
                    x: 20,
                    y: 20,
                },
                Request::SetInitialState {
                    xid: w,
                    workspace: None,
                    above: false,
                    attention: false,
                    type_: 0,
                    skip_taskbar: Some(true),
                    user_time: None,
                    no_input: None,
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
            ],
            "an old extension: no type key, but the type's skip is told"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn skip_taskbar_at_map_is_told_with_the_initial_state() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "skip-taskbar"]);
        bed.state.announce_wm().unwrap();
        let skip = bed.atom(b"_NET_WM_STATE_SKIP_TASKBAR");
        let w = bed.window((20, 20, 200, 150), false, &[skip]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: Some(true),
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }]
        );
    }

    /// The `SetShowDesktopHides` the bridge sent, in order.
    #[cfg(feature = "gnome")]
    fn desktop_hides_sent(bed: &Bed) -> Vec<(Window, bool)> {
        use crate::xvfb::winsync::Request;
        bed.state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter_map(|r| match *r {
                Request::SetShowDesktopHides { xid, hides } => Some((xid, hides)),
                _ => None,
            })
            .collect()
    }

    #[cfg(feature = "gnome")]
    fn transient_for(bed: &Bed, w: Window, parent: Window) {
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[parent],
            )
            .unwrap();
    }

    /// E9b: at map the window extension is told whether showing the desktop
    /// hides the window on GNOME's own Xwayland: every managed window but a
    /// desktop component (DESKTOP or DOCK), asked of its transient ancestors
    /// when it has any, of itself when not (mutter 50.1 core/window.c,
    /// is_desktop_or_dock_foreach then meta_window_foreach_ancestor), whatever
    /// its skip-taskbar; only with `show-desktop-hides`.
    #[cfg(feature = "gnome")]
    #[test]
    fn show_desktop_hides_is_told_at_map_for_what_gnomes_own_xwayland_hides() {
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &[
                "initial-state",
                "window-type",
                "skip-taskbar",
                "show-desktop-hides",
            ],
        );
        bed.state.announce_wm().unwrap();
        let skip = bed.atom(b"_NET_WM_STATE_SKIP_TASKBAR");
        let main = bed.window((20, 20, 200, 150), false, &[]);
        let conky = bed.window((240, 20, 100, 100), false, &[skip]);
        bed.settle();
        let typed = |bed: &mut Bed, kind: &[u8], parent: Option<Window>| {
            let w = unmapped_window(bed, (20, 200, 100, 60));
            set_window_type(bed, w, &[kind]);
            if let Some(p) = parent {
                transient_for(bed, w, p);
            }
            bed.client.map_window(w).unwrap();
            bed.settle();
            w
        };
        let splash = typed(&mut bed, b"_NET_WM_WINDOW_TYPE_SPLASH", None);
        let palette = typed(&mut bed, b"_NET_WM_WINDOW_TYPE_UTILITY", Some(main));
        let dialog = typed(&mut bed, b"_NET_WM_WINDOW_TYPE_DIALOG", Some(conky));
        let dock = typed(&mut bed, b"_NET_WM_WINDOW_TYPE_DOCK", None);
        let settings = typed(&mut bed, b"_NET_WM_WINDOW_TYPE_DIALOG", Some(dock));
        let docked = typed(&mut bed, b"_NET_WM_WINDOW_TYPE_DOCK", Some(main));
        assert_eq!(
            desktop_hides_sent(&bed),
            [
                (main, true),
                (conky, true),
                (splash, true),
                (palette, true),
                (dialog, true),
                (dock, false),
                (settings, false),
                (docked, true),
            ],
            "a skip-taskbar window, a splash, a palette and a dialog of a skip-taskbar window hide; a \
             dock and its dialog stay; a dock that is a plain window's transient hides"
        );

        // an extension without the feature is not told
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "skip-taskbar"]);
        bed.state.announce_wm().unwrap();
        bed.window((240, 20, 100, 100), false, &[skip]);
        bed.settle();
        assert_eq!(
            desktop_hides_sent(&bed),
            [],
            "no show-desktop-hides: nothing"
        );
    }

    /// E9b: a new transient parent (or type) is a new answer, told; one that
    /// does not change it tells nothing.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_new_transient_parent_tells_what_showing_the_desktop_now_does() {
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &[
                "initial-state",
                "window-type",
                "skip-taskbar",
                "show-desktop-hides",
            ],
        );
        bed.state.announce_wm().unwrap();
        let main = bed.window((20, 20, 200, 150), false, &[]);
        let dock = unmapped_window(&bed, (20, 400, 200, 40));
        set_window_type(&bed, dock, &[b"_NET_WM_WINDOW_TYPE_DOCK"]);
        bed.client.map_window(dock).unwrap();
        let dialog = unmapped_window(&bed, (40, 40, 100, 60));
        set_window_type(&bed, dialog, &[b"_NET_WM_WINDOW_TYPE_DIALOG"]);
        transient_for(&bed, dialog, main);
        bed.client.map_window(dialog).unwrap();
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        transient_for(&bed, dialog, dock);
        bed.settle();
        assert_eq!(
            desktop_hides_sent(&bed),
            [(dialog, false)],
            "a dock's dialog now"
        );
        bed.state.sync.as_mut().unwrap().sent.clear();
        set_window_type(&bed, dialog, &[b"_NET_WM_WINDOW_TYPE_UTILITY"]);
        bed.settle();
        assert_eq!(desktop_hides_sent(&bed), [], "still a dock's transient");
    }

    /// E9b: an extension that comes back (the lock screen) knows neither the
    /// window-list exemptions mutter keeps on the windows nor what showing
    /// the desktop hides: both are told again.
    #[cfg(feature = "gnome")]
    #[test]
    fn the_extension_back_is_told_skip_taskbar_and_show_desktop_hides_again() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &["initial-state", "skip-taskbar", "show-desktop-hides"],
        );
        bed.state.announce_wm().unwrap();
        let skip = bed.atom(b"_NET_WM_STATE_SKIP_TASKBAR");
        let main = bed.window((20, 20, 200, 150), false, &[]);
        let conky = bed.window((240, 20, 100, 100), false, &[skip]);
        bed.settle();
        bed.state.sync_available(false);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_available(true);
        bed.settle();
        let sent = &bed.state.sync.as_ref().unwrap().sent;
        for r in [
            Request::SetSkipTaskbar {
                xid: conky,
                on: true,
            },
            Request::SetSkipTaskbar {
                xid: main,
                on: false,
            },
            Request::SetShowDesktopHides {
                xid: conky,
                hides: true,
            },
            Request::SetShowDesktopHides {
                xid: main,
                hides: true,
            },
        ] {
            assert!(sent.contains(&r), "{r:?} told again: {sent:?}");
        }
    }

    /// E9b: an override-redirect toplevel is never hidden by showing the
    /// desktop (mutter recalculates managed windows only), and it is on every
    /// workspace from its map: with the extension's workspace key it is asked
    /// with the initial state, which waits for the window, not with a `Stick`
    /// that reaches an extension that does not know the window yet.
    #[cfg(feature = "gnome")]
    #[test]
    fn an_override_redirect_toplevel_stays_with_the_desktop_on_every_workspace() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        let mut features = OR_FEATURES.to_vec();
        features.extend(["sticky", "show-desktop-hides"]);
        sync_features(&mut bed, &features);
        bed.state.announce_wm().unwrap();
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        assert!(bed.state.windows[&w].or_toplevel);
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialPosition {
                    xid: w,
                    x: 400,
                    y: 30,
                },
                Request::SetInitialState {
                    xid: w,
                    workspace: Some(-1),
                    above: true,
                    attention: false,
                    type_: 0,
                    skip_taskbar: Some(true),
                    user_time: None,
                    no_input: Some(true),
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
                Request::SetShowDesktopHides {
                    xid: w,
                    hides: false,
                },
            ],
            "on every workspace with the initial state (no Stick), and left by show desktop"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_utility_window_skips_the_taskbar_without_a_hint() {
        use crate::xvfb::winsync::Request;

        // W6: UTILITY/TOOLBAR/S... force skip-taskbar, as mutter's type
        // recalculation does; the window leaves Alt+Tab and the dash
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "skip-taskbar"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_window_type(&bed, w, &[b"_NET_WM_WINDOW_TYPE_UTILITY"]);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialPosition {
                    xid: w,
                    x: 20,
                    y: 20,
                },
                Request::SetInitialState {
                    xid: w,
                    workspace: None,
                    above: false,
                    attention: false,
                    type_: 0,
                    skip_taskbar: Some(true),
                    user_time: None,
                    no_input: None,
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
            ],
            "no WINDOW_TYPE feature, but the type still forces the skip"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_initial_state_feature_a_window_mapped_above_is_told_today() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above", "demands-attention"]);
        bed.state.announce_wm().unwrap();
        let above = bed.atom(b"_NET_WM_STATE_ABOVE");
        let w = bed.window((20, 20, 200, 150), false, &[above]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetAbove { xid: w, on: true }],
            "an old extension: today's SetAbove"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn urgency_at_map_is_asked_as_initial_attention() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above", "demands-attention", "initial-state"]);
        bed.state.announce_wm().unwrap();
        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        // flags: InputHint | UrgencyHint; input: yes
        bed.client
            .change_property32(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[0x101, 1, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        bed.client.map_window(id).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetInitialState {
                xid: id,
                workspace: None,
                above: false,
                attention: true,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }],
            "WM_HINTS urgency is attention at map, and no SetDemandsAttention"
        );
    }

    /// Sets `w`'s `_NET_WM_USER_TIME` before the map.
    #[cfg(feature = "gnome")]
    fn set_user_time(bed: &Bed, w: Window, time: u32) {
        let prop = bed.atom(b"_NET_WM_USER_TIME");
        bed.client
            .change_property32(PropMode::REPLACE, w, prop, AtomEnum::CARDINAL, &[time])
            .unwrap();
    }

    /// Sets `w`'s WM_HINTS initial_state to IconicState (StateHint present).
    #[cfg(feature = "gnome")]
    fn set_wm_hints_iconic(bed: &Bed, w: Window) {
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[2, 0, 3, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
    }

    /// Sets `w`'s WM_HINTS input bit (InputHint always present).
    #[cfg(feature = "gnome")]
    fn set_wm_hints_input(bed: &Bed, w: Window, input: bool) {
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, u32::from(input), 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_with_user_time_zero_is_told_not_to_take_the_focus() {
        use crate::xvfb::winsync::Request;

        // W11: _NET_WM_USER_TIME 0 is the property's "do not focus on map";
        // it goes with the initial state, before the first show
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "map-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_user_time(&bed, w, 0);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: Some(0),
                no_input: Some(false),
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }),
            "user_time 0 goes to the extension"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_recent_user_time_is_translated_to_compositor_time() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "map-focus"]);
        bed.state.announce_wm().unwrap();
        // the last input's paired clocks: X 5000 == compositor 10000
        bed.state.last_input = Some(crate::xvfb::activation::Input {
            app: 1,
            c_ms: 10_000,
            x_ms: 5_000,
        });
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_user_time(&bed, w, 5_500);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: Some(10_500),
                no_input: Some(false),
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }),
            "the property is translated with the last input's clocks"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_user_time_is_read_through_the_user_time_window() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "map-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                -1,
                -1,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        let utw = bed.atom(b"_NET_WM_USER_TIME_WINDOW");
        bed.client
            .change_property32(PropMode::REPLACE, w, utw, AtomEnum::WINDOW, &[child])
            .unwrap();
        set_user_time(&bed, child, 0);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: Some(0),
                no_input: Some(false),
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }),
            "the time on _NET_WM_USER_TIME_WINDOW is the window's"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_input_false_window_is_told_it_takes_no_input() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "map-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        // InputHint, input False
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 0, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: Some(true),
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }),
            "WM_HINTS input false without WM_TAKE_FOCUS is no_input"
        );
    }

    // ---- S8: _NET_WM_SYNC_REQUEST and the frame messages (framesync.rs) ----

    use super::super::{framesync, monotonic_ns};
    use x11rb::protocol::xproto::CreateGCAux;

    fn int64(v: u64) -> x11rb::protocol::sync::Int64 {
        x11rb::protocol::sync::Int64 {
            hi: (v >> 32) as i32,
            lo: v as u32,
        }
    }

    /// A SYNC counter of the client, as GTK 3 and Qt make theirs.
    fn sync_counter(bed: &Bed, value: u64) -> u32 {
        let c = bed.client.generate_id().unwrap();
        x11rb::protocol::sync::create_counter(&bed.client, c, int64(value))
            .unwrap()
            .check()
            .unwrap();
        c
    }

    /// The client writes its counter (`SetCounter`), as GTK 3 does around a
    /// frame and to answer a request.
    fn set_counter(bed: &Bed, c: u32, value: u64) {
        x11rb::protocol::sync::set_counter(&bed.client, c, int64(value))
            .unwrap()
            .check()
            .unwrap();
    }

    fn query_counter(bed: &Bed, c: u32) -> u64 {
        let v = x11rb::protocol::sync::query_counter(&bed.client, c)
            .unwrap()
            .reply()
            .unwrap()
            .counter_value;
        u64::from(v.lo) | (u64::from(v.hi as u32) << 32)
    }

    /// An unmapped window of the client with `_NET_WM_SYNC_REQUEST_COUNTER`
    /// set (one basic counter, or for `extended` two: the second paces
    /// frames) at `value`, its StructureNotify selected (the client's own
    /// ConfigureNotify): (window, the counter the WM paces).
    fn unmapped_sync_window(bed: &Bed, or: bool, extended: bool, value: u64) -> (Window, u32) {
        let rect = if or {
            (400, 30, 200, 100)
        } else {
            (20, 20, 220, 140)
        };
        let w = if or {
            unmapped_or_window(bed, rect)
        } else {
            unmapped_window(bed, rect)
        };
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap();
        let paced = sync_counter(bed, value);
        let counters = if extended {
            vec![sync_counter(bed, 0), paced]
        } else {
            vec![paced]
        };
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_SYNC_REQUEST_COUNTER"),
                AtomEnum::CARDINAL,
                &counters,
            )
            .unwrap();
        (w, paced)
    }

    /// [`unmapped_sync_window`], mapped and shown with its first frame done.
    fn sync_window(bed: &mut Bed, extended: bool, value: u64) -> (Window, u32) {
        let (w, c) = unmapped_sync_window(bed, false, extended, value);
        bed.client.map_window(w).unwrap();
        redirect(bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        client_events(bed, w);
        (w, c)
    }

    /// What reached the client about `w`, in order: ClientMessages (type,
    /// data) and ConfigureNotify sizes.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum ClientEv {
        Msg(u32, [u32; 5]),
        Configure(u16, u16),
    }

    fn client_events(bed: &Bed, w: Window) -> Vec<ClientEv> {
        // the bridge's requests are done, then the client has their events
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut out = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            match ev {
                x11rb::protocol::Event::ClientMessage(e) if e.window == w => {
                    out.push(ClientEv::Msg(e.type_, e.data.as_data32()))
                }
                x11rb::protocol::Event::ConfigureNotify(e) if e.window == w => {
                    out.push(ClientEv::Configure(e.width, e.height))
                }
                _ => {}
            }
        }
        out
    }

    /// The sync requests among `ev`: their data.
    fn requests(bed: &Bed, ev: &[ClientEv]) -> Vec<[u32; 5]> {
        let (protocols, sync) = (bed.atom(b"WM_PROTOCOLS"), bed.atom(b"_NET_WM_SYNC_REQUEST"));
        ev.iter()
            .filter_map(|e| match e {
                ClientEv::Msg(t, d) if *t == protocols && d[0] == sync => Some(*d),
                _ => None,
            })
            .collect()
    }

    /// `_NET_WM_FRAME_DRAWN` (`timings` false) or `_NET_WM_FRAME_TIMINGS`
    /// messages among `ev`.
    fn frame_msgs(bed: &Bed, ev: &[ClientEv], timings: bool) -> Vec<[u32; 5]> {
        let atom = bed.atom(if timings {
            b"_NET_WM_FRAME_TIMINGS"
        } else {
            b"_NET_WM_FRAME_DRAWN"
        });
        ev.iter()
            .filter_map(|e| match e {
                ClientEv::Msg(t, d) if *t == atom => Some(*d),
                _ => None,
            })
            .collect()
    }

    fn configures(ev: &[ClientEv]) -> Vec<(u16, u16)> {
        ev.iter()
            .filter_map(|e| match e {
                ClientEv::Configure(w, h) => Some((*w, *h)),
                _ => None,
            })
            .collect()
    }

    /// The buffer commits of `w`'s surface from the `from`th on.
    fn content_commits(bed: &Bed, w: Window, from: usize) -> Vec<Commit> {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.mutter
            .books()
            .commits
            .iter()
            .filter(|c| c.surface == surface && c.attached)
            .skip(from)
            .cloned()
            .collect()
    }

    fn content_count(bed: &Bed, w: Window) -> usize {
        content_commits(bed, w, 0).len()
    }

    /// The desktop configures `w` during its interactive resize (the
    /// `resizing` state, 3), at `size`; returns the configure's serial.
    fn drag_configure(bed: &mut Bed, w: Window, (width, height): (i32, i32)) -> u32 {
        configure_states(bed, w, (width, height), &[3])
    }

    fn configure_states(
        bed: &mut Bed,
        w: Window,
        (width, height): (i32, i32),
        states: &[u32],
    ) -> u32 {
        let toplevel = toplevel_of(bed, w);
        let xdg = bed.state.windows[&w].xdg_surface.id().protocol_id();
        bed.mutter
            .toplevel_configure(toplevel, xdg, width, height, states);
        let serial = bed.mutter.books().serial;
        bed.settle();
        serial
    }

    /// Makes `w` a window of whole `inc` cells (`WM_NORMAL_HINTS` PResizeInc,
    /// base 0), as Emacs's GTK 3 build.
    fn set_resize_inc(bed: &Bed, w: Window, (inc_w, inc_h): (u32, u32)) {
        let mut hints = [0u32; 18];
        hints[0] = 1 << 6;
        (hints[9], hints[10]) = (inc_w, inc_h);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            )
            .unwrap();
        bed.client.sync().unwrap();
    }

    #[test]
    fn a_drag_sends_the_sync_request_before_its_configure_and_commits_at_the_answer() {
        // mutter's move_resize during its own resize drag: the request
        // (WM_PROTOCOLS, data[0] _NET_WM_SYNC_REQUEST, X time 0 as on R, wait
        // = serial + 240, extended 1) before the ConfigureWindow; the window
        // is frozen until the counter reaches the wait value, and its commit
        // then comes at once (no damage needed: this client answers without
        // drawing), not at V10's 100 ms bound
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (400, 300));
        let ev = client_events(&bed, w);
        let (protocols, sync) = (bed.atom(b"WM_PROTOCOLS"), bed.atom(b"_NET_WM_SYNC_REQUEST"));
        assert_eq!(
            ev,
            vec![
                ClientEv::Msg(protocols, [sync, 0, 240, 0, 1]),
                ClientEv::Configure(400, 300)
            ],
            "the request, then its ConfigureNotify"
        );
        assert_eq!(content_count(&bed, w), before, "frozen until the answer");
        advance(50);
        bed.settle();
        assert_eq!(content_count(&bed, w), before, "still frozen");
        set_counter(&bed, c, 240);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1, "one commit at the answer");
        assert_eq!(after[0].buffer, Some((400, 300)));
        assert!(!bed.state.windows[&w].frame_sync.has_wait());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_maximise_and_a_restore_send_no_sync_request() {
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, _) = sync_window(&mut bed, true, 0);
        configure_states(&mut bed, w, (1280, 688), &[1]);
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "maximise: {ev:?}");
        assert_eq!(configures(&ev).last(), Some(&(1280, 688)), "{ev:?}");
        configure_states(&mut bed, w, (220, 140), &[]);
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "restore: {ev:?}");
        assert_eq!(configures(&ev).last(), Some(&(220, 140)), "{ev:?}");
        assert!(!bed.state.windows[&w].frame_sync.has_wait());
    }

    #[test]
    fn a_drag_does_not_resize_x_again_until_the_answered_frames_callback() {
        // mutter's update_resize returns while a request is unanswered; the
        // next step is after the paint of the answered frame (after_paint ->
        // check_update_resize) with the newest pointer position
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        let before = content_count(&bed, w);
        let n = drag_configure(&mut bed, w, (300, 200));
        let ev = client_events(&bed, w);
        assert_eq!(requests(&bed, &ev).len(), 1);
        assert_eq!(configures(&ev), vec![(300, 200)]);
        // two newer drag steps while unanswered: X keeps its size
        drag_configure(&mut bed, w, (310, 210));
        let n1 = drag_configure(&mut bed, w, (320, 220));
        let ev = client_events(&bed, w);
        assert_eq!(ev, vec![], "no resize and no request while unanswered");
        // the frame callbacks of commits made before the answer send nothing
        bed.mutter.release_frames();
        bed.settle();
        assert_eq!(
            client_events(&bed, w),
            vec![],
            "an earlier commit's callback"
        );
        // the answer: the frame at 300x200 commits, acking configure n
        set_counter(&bed, c, 240);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].buffer, Some((300, 200)));
        assert_eq!(after[0].acked, Some(n), "the configure X has");
        assert_eq!(
            client_events(&bed, w),
            vec![],
            "not before its frame callback"
        );
        // that commit's frame callback: the newest step goes, with its request
        assert!(bed.mutter.release_frames() > 0);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(requests(&bed, &ev)[0][2], 480, "serial 240 + 240");
        assert_eq!(configures(&ev), vec![(320, 220)], "the newest step only");
        set_counter(&bed, c, 480);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].buffer, Some((320, 220)));
        assert_eq!(after[1].acked, Some(n1), "acks in order");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn the_held_step_waits_for_the_callback_of_the_answered_frames_own_commit() {
        // a commit made before the request is still in flight when the answer
        // comes: its callback lets the answered frame commit, and only that
        // commit's callback lets the held step go (not the earlier one)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x0000ff))
            .unwrap();
        let before = content_count(&bed, w);
        fill_rects(&bed, w, gc, &[(0, 0, 10, 10)]);
        bed.settle();
        assert_eq!(content_count(&bed, w), before + 1, "a commit in flight");
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        set_counter(&bed, c, 240);
        bed.settle();
        assert_eq!(
            content_count(&bed, w),
            before + 1,
            "behind the commit in flight"
        );
        // the earlier commit's callback: the answered frame commits now
        bed.mutter.release_frames();
        bed.settle();
        let after = content_commits(&bed, w, before + 1);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].buffer, Some((300, 200)));
        assert_eq!(
            client_events(&bed, w),
            vec![],
            "not at the earlier callback"
        );
        // its own callback
        bed.mutter.release_frames();
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(configures(&ev), vec![(320, 220)]);
    }

    #[test]
    fn a_drag_step_after_the_answer_goes_at_once_and_the_held_one_never() {
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        client_events(&bed, w);
        set_counter(&bed, c, 240);
        bed.settle();
        // a third step after the answer and before the frame callback: it
        // goes now, as mutter's next pointer motion does
        drag_configure(&mut bed, w, (340, 240));
        let ev = client_events(&bed, w);
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(configures(&ev), vec![(340, 240)]);
        let mut seen = Vec::new();
        for value in [480, 720] {
            bed.mutter.release_frames();
            bed.settle();
            set_counter(&bed, c, value);
            bed.settle();
            bed.mutter.release_frames();
            bed.settle();
            seen.extend(configures(&client_events(&bed, w)));
        }
        assert!(
            !seen.contains(&(320, 220)),
            "the held step never goes: {seen:?}"
        );
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        assert_eq!((g.width, g.height), (340, 240));
    }

    /// The client names a new extended counter pair for `w` (its
    /// `_NET_WM_SYNC_REQUEST_COUNTER` changes): the new paced counter, at 0.
    fn new_counters(bed: &Bed, w: Window) -> u32 {
        let paced = sync_counter(bed, 0);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_SYNC_REQUEST_COUNTER"),
                AtomEnum::CARDINAL,
                &[sync_counter(bed, 0), paced],
            )
            .unwrap();
        bed.client.sync().unwrap();
        paced
    }

    #[test]
    fn a_held_step_still_goes_at_the_answered_frames_callback_after_a_counter_change() {
        // the counter property changes between the answer and the callback
        // of the answered frame's commit (the drag's last motion before the
        // release): the window must not stay one step short. mutter sends the
        // step at that paint (after_paint's check_update_resize) when the new
        // counter's value has reached the old wait, and otherwise freezes the
        // window until it does; the bridge's new counter state has no wait
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        set_counter(&bed, c, 240);
        bed.settle();
        new_counters(&bed, w);
        bed.settle();
        assert_eq!(client_events(&bed, w), vec![], "not before the callback");
        bed.mutter.release_frames();
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(320, 220)], "the held step: {ev:?}");
        assert_eq!(requests(&bed, &ev).len(), 1, "on the new counter: {ev:?}");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_held_step_still_goes_by_the_requests_bound_after_a_counter_change() {
        // the counter property changes while the request is unanswered: on R
        // the request's 1 s timeout (kept across set_counter) sends the resize
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, _) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        new_counters(&bed, w);
        bed.settle();
        advance(999);
        bed.settle();
        bed.mutter.release_frames();
        bed.settle();
        assert_eq!(client_events(&bed, w), vec![], "not before the bound");
        advance(1);
        bed.settle();
        bed.mutter.release_frames();
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(320, 220)], "the held step: {ev:?}");
        assert_eq!(requests(&bed, &ev).len(), 1, "on the new counter: {ev:?}");
        bed.mutter.release_frames();
        bed.settle();
        assert_eq!(configures(&client_events(&bed, w)), vec![], "once");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_held_step_waits_at_the_answered_frames_callback_while_the_counter_is_odd_again() {
        // ux_s8small 6 (S8 verifier 3.1): the client answers, then begins its
        // next frame (an odd value) before the callback of the answered
        // frame's commit. mutter's after_paint -> check_update_resize returns
        // while meta_sync_counter_is_waiting (window-x11.c:4428-4443; odd:
        // meta-sync-counter.c:336-338), so the step goes at the after_paint
        // of the paint the even write makes at once (no_delay_frame). Here
        // the callback while odd sends nothing, and the even write's paint
        // is followed by the step
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        set_counter(&bed, c, 240);
        bed.settle();
        assert_eq!(
            content_commits(&bed, w, before).len(),
            1,
            "the answered frame"
        );
        set_counter(&bed, c, 241);
        bed.settle();
        assert!(bed.state.windows[&w].frame_sync.frozen(), "odd again");
        bed.mutter.release_frames();
        bed.settle();
        let ev = client_events(&bed, w);
        assert!(
            configures(&ev).is_empty() && requests(&bed, &ev).is_empty(),
            "no step while the counter is odd: {ev:?}"
        );
        set_counter(&bed, c, 242);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 2, "the frame at the even write");
        assert_eq!(
            after[1].buffer,
            Some((300, 200)),
            "the paint, then the step"
        );
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(320, 220)], "the held step: {ev:?}");
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(requests(&bed, &ev)[0][2], 482, "serial 242 + 240");
        // that paint's callback sends nothing more
        bed.mutter.release_frames();
        bed.settle();
        assert_eq!(configures(&client_events(&bed, w)), vec![], "once");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_held_step_waits_at_the_requests_bound_while_the_counter_is_odd() {
        // ux_s8small 6, the request's bound: mutter's sync_request_timeout
        // calls check_update_resize too (meta-sync-counter.c:209-215), which
        // returns while the counter is odd; the step goes after the paint of
        // the even write, with a request again (the write re-enabled the
        // alarm, 305-309)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        // a frame begun and not finished within the request's second
        set_counter(&bed, c, 1);
        bed.settle();
        advance(1000);
        bed.settle();
        bed.mutter.release_frames();
        bed.settle();
        let ev = client_events(&bed, w);
        assert!(
            configures(&ev).is_empty(),
            "no step at the bound while odd: {ev:?}"
        );
        assert!(!bed.state.windows[&w].frame_sync.has_wait(), "it timed out");
        set_counter(&bed, c, 2);
        bed.settle();
        assert_eq!(
            content_commits(&bed, w, before).len(),
            1,
            "the frame at the write"
        );
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(320, 220)], "the held step: {ev:?}");
        assert_eq!(requests(&bed, &ev).len(), 1, "re-enabled: {ev:?}");
        assert_eq!(requests(&bed, &ev)[0][2], 242, "serial 2 + 240");
        bed.mutter.release_frames();
        bed.settle();
        assert_eq!(configures(&client_events(&bed, w)), vec![], "once");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_held_step_of_a_covered_window_goes_at_the_even_write_after_an_odd_one() {
        // ux_s8small 6, a covered window (its frame callbacks do not come):
        // the answered frame's step goes when its callback misses its
        // deadline, but not while the counter is odd again; it goes at the
        // even write (whose paint can make no commit here: the callback is
        // still outstanding), as mutter's after_paint of the stage paint
        // after the write sends it for an obscured window too
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        set_counter(&bed, c, 240);
        bed.settle();
        set_counter(&bed, c, 241);
        bed.settle();
        advance(101);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(
            drawn_serials(&bed, &ev),
            [240],
            "the missed callback's frame"
        );
        assert!(
            configures(&ev).is_empty(),
            "no step at the missed callback while odd: {ev:?}"
        );
        set_counter(&bed, c, 242);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(320, 220)], "the held step: {ev:?}");
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_maximise_while_a_drag_step_waits_drops_that_step() {
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        assert_eq!(configures(&client_events(&bed, w)), vec![(300, 200)]);
        configure_states(&mut bed, w, (1280, 688), &[1]);
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "{ev:?}");
        assert_eq!(configures(&ev).last(), Some(&(1280, 688)), "{ev:?}");
        set_counter(&bed, c, 240);
        bed.settle();
        for _ in 0..2 {
            bed.mutter.release_frames();
            bed.settle();
        }
        let ev = client_events(&bed, w);
        assert!(
            configures(&ev).is_empty(),
            "X never gets the held step: {ev:?}"
        );
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        assert_eq!((g.width, g.height), (1280, 688));
    }

    #[test]
    fn a_drag_back_to_the_size_x_has_drops_the_held_step() {
        // the verifier's M2: a step that asks for X's own size returns early
        // in configure_size; it still replaces the held one
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        drag_configure(&mut bed, w, (300, 200));
        client_events(&bed, w);
        set_counter(&bed, c, 240);
        bed.settle();
        for _ in 0..2 {
            bed.mutter.release_frames();
            bed.settle();
        }
        let ev = client_events(&bed, w);
        assert!(configures(&ev).is_empty(), "{ev:?}");
        assert!(requests(&bed, &ev).is_empty(), "{ev:?}");
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        assert_eq!((g.width, g.height), (300, 200), "X stays at N");
    }

    #[test]
    fn a_snapped_drag_to_xs_size_sends_no_request_and_does_not_freeze() {
        // D1: 225x145 on a 10x20 grid snaps to X's 220x140. A
        // ConfigureWindow of X's own size sends no ConfigureNotify, so a
        // request sent before it could never be answered: none goes, and
        // nothing waits for the 1 s timeout
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        set_resize_inc(&bed, w, (10, 20));
        bed.settle();
        drag_configure(&mut bed, w, (225, 145));
        let before = content_count(&bed, w);
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "{ev:?}");
        assert!(configures(&ev).is_empty(), "{ev:?}");
        assert!(
            !bed.state.windows[&w].frame_sync.has_wait(),
            "no request: not frozen"
        );
        // a damage commits at once (V10's hold, not a 1 s freeze)
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x0000ff))
            .unwrap();
        fill_rects(&bed, w, gc, &[(0, 0, 10, 10)]);
        bed.settle();
        assert!(content_count(&bed, w) > before, "a damage commits");
        // a step across a cell: exactly one request, its ConfigureNotify, and
        // one commit at the answer
        drag_configure(&mut bed, w, (235, 165));
        let ev = client_events(&bed, w);
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(configures(&ev), vec![(230, 160)], "snapped to whole cells");
        set_counter(&bed, c, 240);
        bed.settle();
        let last = content_commits(&bed, w, 0).last().cloned().unwrap();
        assert_eq!(last.buffer, Some((230, 160)), "the answered frame");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_snapped_drag_to_xs_size_sends_no_request_for_a_basic_counter() {
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, _) = sync_window(&mut bed, false, 0);
        set_resize_inc(&bed, w, (10, 20));
        drag_configure(&mut bed, w, (225, 145));
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "{ev:?}");
        assert!(configures(&ev).is_empty(), "{ev:?}");
        assert!(!bed.state.windows[&w].frame_sync.has_wait());
        assert_eq!(
            bed.state.windows[&w].frame_sync.alarm(),
            None,
            "no request, so no first-use alarm"
        );
        drag_configure(&mut bed, w, (235, 165));
        let ev = client_events(&bed, w);
        let sync = bed.atom(b"_NET_WM_SYNC_REQUEST");
        assert_eq!(
            requests(&bed, &ev),
            vec![[sync, 0, 240, 0, 0]],
            "the next step crosses a cell"
        );
    }

    #[test]
    fn a_snap_to_the_size_of_the_outstanding_request_leaves_no_held_step() {
        // N's request is out; a step back to N (inside its cell) sends
        // nothing and leaves nothing for N's answered frame's callback
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        set_resize_inc(&bed, w, (10, 20));
        bed.settle();
        bed.mutter.books().hold_frames = true;
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        assert_eq!(requests(&bed, &client_events(&bed, w)).len(), 1);
        drag_configure(&mut bed, w, (305, 205));
        let ev = client_events(&bed, w);
        assert!(
            requests(&bed, &ev).is_empty() && configures(&ev).is_empty(),
            "{ev:?}"
        );
        set_counter(&bed, c, 240);
        bed.settle();
        let commits = content_commits(&bed, w, before);
        assert_eq!(commits.len(), 1, "{commits:?}");
        assert_eq!(commits[0].buffer, Some((300, 200)), "the answered frame");
        assert!(
            bed.mutter.release_frames() > 0,
            "the answered commit's callback"
        );
        bed.settle();
        for _ in 0..3 {
            if bed.mutter.release_frames() == 0 {
                break;
            }
            bed.settle();
        }
        let ev = client_events(&bed, w);
        assert!(
            requests(&bed, &ev).is_empty() && configures(&ev).is_empty(),
            "nothing was held: {ev:?}"
        );
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        assert_eq!((g.width, g.height), (300, 200), "X stays at N");
    }

    #[test]
    fn a_framed_window_dragged_back_to_xs_size_sends_nothing() {
        // the framed geometry always passes configure_size's early return
        // (it includes the header); N, N+1 held, N again must still send
        // nothing at N+1's callback (no request with a ConfigureWindow that
        // changes nothing)
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_sync_window(&bed, false, true, 0);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        client_events(&bed, w);
        bed.mutter.books().hold_frames = true;
        drag_configure(&mut bed, w, (300, 200));
        let n_size = bed.state.windows[&w].x_size();
        assert_eq!(
            requests(&bed, &client_events(&bed, w)).len(),
            1,
            "N's request"
        );
        drag_configure(&mut bed, w, (320, 220));
        assert!(client_events(&bed, w).is_empty());
        drag_configure(&mut bed, w, (300, 200));
        let ev = client_events(&bed, w);
        assert!(
            requests(&bed, &ev).is_empty() && configures(&ev).is_empty(),
            "{ev:?}"
        );
        set_counter(&bed, c, 240);
        bed.settle();
        for _ in 0..2 {
            bed.mutter.release_frames();
            bed.settle();
        }
        let ev = client_events(&bed, w);
        assert!(
            requests(&bed, &ev).is_empty() && configures(&ev).is_empty(),
            "the held step never goes: {ev:?}"
        );
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        assert_eq!((g.width, g.height), n_size, "X stays at N");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_copy_of_a_held_drag_step_is_acked_after_it_never_before() {
        // D2: a state-change configure (a Copy: no size of its own) of the
        // held size arrives while N+1 waits. N's answered commit acks only
        // the configure X has; the Copy's serial is acked after N+1's resize
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        let before = content_count(&bed, w);
        let n = drag_configure(&mut bed, w, (300, 200));
        assert_eq!(requests(&bed, &client_events(&bed, w)).len(), 1);
        let n1 = drag_configure(&mut bed, w, (320, 220));
        let copy = configure_states(&mut bed, w, (320, 220), &[]);
        assert_ne!(n1, copy);
        client_events(&bed, w);
        // the answer: the frame at 300x200 commits and acks n, not the Copy
        set_counter(&bed, c, 240);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].buffer, Some((300, 200)));
        assert_eq!(after[0].acked, Some(n), "the configure X has");
        // the held step goes at that commit's callback; its answer acks the
        // Copy's serial, which is the newest configure
        assert!(bed.mutter.release_frames() > 0);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(320, 220)], "{ev:?}");
        set_counter(&bed, c, 480);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].buffer, Some((320, 220)));
        assert_eq!(after[1].acked, Some(copy), "the Copy, not the held n1");
        let acked: Vec<u32> = after.iter().filter_map(|c| c.acked).collect();
        assert!(acked.windows(2).all(|w| w[0] < w[1]), "{acked:?}");
    }

    #[test]
    fn a_counter_re_read_answers_the_outstanding_request_without_the_timeout() {
        // D4: the client answered while the old alarm was gone for the new
        // one; the re-read value is that answer, not a 1 s timeout
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        assert_eq!(requests(&bed, &client_events(&bed, w)).len(), 1);
        set_counter(&bed, c, 240);
        // the property is re-read before the bridge works the AlarmNotify
        bed.state.framesync_read(w, false);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1, "the re-read value is the answer");
        assert_eq!(after[0].buffer, Some((300, 200)));
        assert!(!bed.state.windows[&w].frame_sync.has_wait());
    }

    #[test]
    fn a_basic_counter_is_zeroed_at_its_first_drag_and_answers_at_once() {
        // mutter's create_sync_alarm at grab_op_began: a basic counter is set
        // to 0 (serial 0) with its alarm; a Qt window re-shown with its counter
        // at a later value then answers wait 240 with no 1 s freeze
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, false, 2400);
        assert_eq!(
            bed.state.windows[&w].frame_sync.alarm(),
            None,
            "no alarm at show"
        );
        for (round, size) in [(0, (300, 200)), (1, (320, 220))] {
            if round == 1 {
                // hidden and shown again: the counter keeps its value
                bed.client.unmap_window(w).unwrap();
                bed.settle();
                assert_eq!(query_counter(&bed, c), 240);
                bed.client.map_window(w).unwrap();
                bed.settle();
                bed.painted(w);
                bed.settle();
                client_events(&bed, w);
            }
            let before = content_count(&bed, w);
            drag_configure(&mut bed, w, size);
            let ev = client_events(&bed, w);
            let sync = bed.atom(b"_NET_WM_SYNC_REQUEST");
            assert_eq!(
                requests(&bed, &ev),
                vec![[sync, 0, 240, 0, 0]],
                "round {round}"
            );
            assert_eq!(query_counter(&bed, c), 0, "the bridge set the counter to 0");
            set_counter(&bed, c, 240);
            bed.settle();
            let after = content_commits(&bed, w, before);
            assert_eq!(after.len(), 1, "round {round}: the answer commits at once");
            assert_eq!(after[0].buffer, Some(size));
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_dead_counter_gives_no_request_and_the_damage_hold() {
        // a property naming a counter that does not exist: no counter and no
        // alarm (mutter's set_counter with a failed QueryCounter/CreateAlarm);
        // the drag is V10's (the commit at 100 ms with no damage)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let w = unmapped_window(&bed, (20, 20, 220, 140));
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )
            .unwrap();
        let dead = bed.client.generate_id().unwrap();
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_SYNC_REQUEST_COUNTER"),
                AtomEnum::CARDINAL,
                &[sync_counter(&bed, 0), dead],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        client_events(&bed, w);
        assert_eq!(bed.state.windows[&w].frame_sync.mode(), None, "no counter");
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "{ev:?}");
        assert_eq!(configures(&ev), vec![(300, 200)]);
        advance(99);
        bed.settle();
        assert_eq!(content_count(&bed, w), before, "V10's hold");
        advance(1);
        bed.settle();
        assert_eq!(content_count(&bed, w), before + 1, "V10's 100 ms bound");
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn an_unanswered_request_thaws_at_one_second_and_requests_stop_until_the_counter_moves() {
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        assert_eq!(requests(&bed, &client_events(&bed, w)).len(), 1);
        advance(999);
        bed.settle();
        assert_eq!(
            content_count(&bed, w),
            before,
            "frozen for the whole second"
        );
        advance(1);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1, "the 1 s timeout thaws");
        assert_eq!(after[0].buffer, Some((300, 200)));
        // disabled: the next step resizes X with no request
        drag_configure(&mut bed, w, (320, 220));
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "disabled: {ev:?}");
        assert_eq!(configures(&ev), vec![(320, 220)]);
        // a counter update re-enables requests
        set_counter(&bed, c, 2);
        bed.settle();
        drag_configure(&mut bed, w, (340, 240));
        let ev = client_events(&bed, w);
        let r = requests(&bed, &ev);
        assert_eq!(r.len(), 1, "{ev:?}");
        assert_eq!(r[0][2], 242, "serial 2 + 240");
    }

    #[test]
    fn an_odd_counter_at_map_shows_nothing_until_it_turns_even() {
        // mutter: frozen while odd, with no time limit (the supervisor's
        // decision for B too); on R the first frame and FRAME_DRAWN for 2 came
        // about 10 ms after the write of 2 (TIMINGS from a real presentation)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_sync_window(&bed, false, true, 1);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x0000ff))
            .unwrap();
        fill_rects(&bed, w, gc, &[(0, 0, 220, 140)]);
        bed.settle();
        bed.mutter.books().hold_frames = true;
        for _ in 0..4 {
            advance(100);
            bed.settle();
        }
        assert_eq!(bed.state.windows[&w].frames, 0, "nothing shown while odd");
        assert_eq!(content_count(&bed, w), 0);
        let ev = client_events(&bed, w);
        assert!(
            frame_msgs(&bed, &ev, false).is_empty(),
            "no frame queued at map"
        );
        set_counter(&bed, c, 2);
        bed.settle();
        assert_eq!(
            content_count(&bed, w),
            1,
            "the first frame right after the write"
        );
        assert!(frame_msgs(&bed, &client_events(&bed, w), false).is_empty());
        bed.mutter.release_frames();
        bed.settle();
        let ev = client_events(&bed, w);
        let drawn = frame_msgs(&bed, &ev, false);
        assert_eq!(drawn.len(), 1, "{ev:?}");
        assert_eq!(
            drawn[0][..2],
            [2, 0],
            "FRAME_DRAWN for 2 after its callback"
        );
    }

    /// The main loop's turns over a simulated second: each turn sleeps for
    /// the poll timeout `commit_timeout_ms` gives (1000 ms for none) and is
    /// then worked; a timeout of 0 spins without the clock moving. Capped at
    /// 1000 turns (a spin), so a failing run ends.
    fn loop_turns_over_a_second(bed: &mut Bed) -> u32 {
        let (mut turns, mut virtual_ms) = (0u32, 0u64);
        while virtual_ms < 1000 && turns < 1000 {
            let timeout = bed.state.commit_timeout_ms().unwrap_or(1000);
            let ms = u64::try_from(timeout.max(0)).unwrap_or(1000);
            advance(ms);
            bed.settle();
            virtual_ms += ms;
            turns += 1;
        }
        turns
    }

    #[test]
    fn an_odd_counter_at_map_does_not_spin_the_main_loop_past_the_first_frame_hold() {
        // review B1: the window is frozen by its odd counter, so
        // try_paint returns before CommitHold::blocked and its 250 ms
        // first-frame hold cannot end; once that bound has passed it must not
        // be a poll timeout of 0 on every turn (a whole core until the even
        // write: the suite's `odd` case, GTK 3 painting late after map)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_sync_window(&bed, false, true, 1);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        assert!(bed.state.windows[&w].frame_sync.frozen());
        assert!(
            bed.state.windows[&w].commit_hold.holding(),
            "the 250 ms hold"
        );
        advance(300);
        bed.settle();
        assert!(bed.state.windows[&w].frame_sync.frozen(), "still odd");
        assert_ne!(
            bed.state.commit_timeout_ms(),
            Some(0),
            "a frozen window's expired hold is not a poll timeout"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(
            turns < 100,
            "an odd-frozen window spun the loop {turns} times over a second"
        );
        assert_eq!(bed.state.windows[&w].frames, 0, "nothing shown while odd");
        // the even write thaws it: the hold is looked at again and the first
        // frame goes at once (its bound passed while frozen)
        set_counter(&bed, c, 2);
        bed.settle();
        assert_eq!(content_count(&bed, w), 1, "the first frame at the write");
        assert_eq!(bed.state.commit_timeout_ms(), None, "the hold is over");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_dialog_of_an_odd_counter_window_does_not_spin_the_main_loop() {
        // B1's other face: a transient child's first frame waits for its
        // parent's (try_paint returns before CommitHold::blocked, review F4).
        // A parent frozen by its odd counter has none for as long as it stays
        // odd; it is placed with an invisible first commit (v_frozendialog),
        // which lets the child through, so the child's own 250 ms first-frame
        // hold is the poll's deadline again (exactly: the parent's odd-freeze
        // log at 1 s is in the minimum too) and a child that never draws
        // gets its first frame at that bound, while the parent is odd
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, c) = unmapped_sync_window(&bed, false, true, 1);
        bed.client.map_window(p).unwrap();
        redirect(&bed, p);
        bed.settle();
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        bed.settle();
        assert_eq!(bed.state.windows[&w].parent, Some(p), "the dialog's parent");
        assert!(!bed.state.windows[&w].frame_sync.frozen(), "no counter");
        assert_eq!(
            blanks_of(&bed, p).len(),
            1,
            "the parent is placed invisibly"
        );
        let now = (bed.state.commit_clock)();
        let left = bed.state.windows[&w]
            .commit_hold
            .remaining(now)
            .expect("the dialog's first-frame hold");
        let timeout = bed.state.commit_timeout_ms();
        assert!(
            timeout
                .is_some_and(|t| t <= 250 && (i64::from(t) - left.as_millis() as i64).abs() <= 1),
            "the dialog's own hold is the poll's deadline: {timeout:?} vs {left:?}"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(
            turns < 100,
            "a dialog of an odd-frozen window spun the loop {turns} times over a second"
        );
        assert_eq!(
            content_count(&bed, w),
            1,
            "the dialog's first frame at its own hold's bound, while its parent is odd"
        );
        assert_eq!(bed.state.windows[&p].frames, 0, "the parent is still odd");
        // the parent's even write: its first frame replaces the blank
        set_counter(&bed, c, 2);
        bed.settle();
        assert_eq!(content_count(&bed, p), 2, "the blank and the first frame");
        assert_eq!(content_count(&bed, w), 1, "the dialog's one frame");
        assert_eq!(bed.state.commit_timeout_ms(), None, "the holds are over");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// v_frozendialog: an extended sync window of the client, odd at map
    /// (frozen), mapped, redirected and settled: (window, its counter).
    fn frozen_at_map(bed: &mut Bed) -> (Window, u32) {
        let (p, c) = unmapped_sync_window(bed, false, true, 1);
        bed.client.map_window(p).unwrap();
        redirect(bed, p);
        bed.settle();
        assert!(bed.state.windows[&p].frame_sync.frozen(), "odd at map");
        assert_eq!(content_count(bed, p), 0, "nothing at map");
        (p, c)
    }

    /// A window of the client with WM_TRANSIENT_FOR `p` (no counter) that
    /// has not drawn, mapped and redirected, not settled.
    fn map_transient_of(bed: &mut Bed, p: Window, rect: (i16, i16, u16, u16)) -> Window {
        let w = unmapped_window(bed, rect);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[p],
            )
            .unwrap();
        // as `undrawn_window`: the redirect after the bridge's DAMAGE, so the
        // map is no draw (its first frame waits for one, `draw_all`)
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        redirect(bed, w);
        bed.client.map_window(w).unwrap();
        w
    }

    /// The client draws all of `w` (one damage).
    fn draw_all(bed: &Bed, w: Window) {
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0xcc6633))
            .unwrap();
        fill_rects(bed, w, gc, &[(0, 0, g.width, g.height)]);
    }

    /// `w`'s invisible first commits (the shared 1x1 buffer), in order.
    fn blanks_of(bed: &Bed, w: Window) -> Vec<Commit> {
        content_commits(bed, w, 0)
            .into_iter()
            .filter(|c| c.buffer == Some((1, 1)))
            .collect()
    }

    /// The batches before `batch` that left `surface` (a synchronized
    /// subsurface) with a buffer, by their last commit of it: mutter merges
    /// the commits cached before a parent commit into one state (a later
    /// attach replaces an earlier buffer, meta_wayland_surface_state_merge_into),
    /// so a batch shows the last of them.
    fn chrome_shown_before(books: &Books, surface: u32, batch: u64) -> Vec<Commit> {
        let mut last = std::collections::BTreeMap::new();
        for c in books
            .commits
            .iter()
            .filter(|c| c.surface == surface && c.batch < batch)
        {
            last.insert(c.batch, c);
        }
        last.into_values()
            .filter(|c| c.buffer_id.is_some())
            .cloned()
            .collect()
    }

    /// A framed window's header and shadow surface numbers.
    fn chrome_surfaces(bed: &Bed, w: Window) -> (u32, u32) {
        let c = bed.state.windows[&w].chrome.as_ref().expect("its chrome");
        (
            c.surface.id().protocol_id(),
            c.shadow_surface.id().protocol_id(),
        )
    }

    #[test]
    fn a_dialog_of_an_odd_counter_window_places_the_parent_invisibly_and_shows_before_the_even_write()
     {
        // v_frozendialog: R (mutter 50.1) places, shows and focuses an X
        // window at map whether or not it drew (window.c:1855-1871,
        // 2423-2472, 2580-2592), so a dialog of a window an odd counter
        // freezes is centred on it and shown during the freeze. The bridge
        // places the frozen parent with an invisible first commit: the shared
        // 1x1 transparent buffer scaled to its first frame's surface, that
        // frame's window geometry, no input (R's frozen frame takes no
        // click), no opaque region, no chrome, the pending configure's ack,
        // and no frame (no FRAME_DRAWN). The dialog's first frame follows it;
        // the even write's first frame replaces it in place.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        let (p, c) = frozen_at_map(&mut bed);
        assert!(bed.state.windows[&p].frame.is_framed(), "a framed parent");
        assert!(
            bed.state.windows[&p].ack.pending(),
            "its configure waits for an ack"
        );
        let xdg = bed.state.windows[&p].xdg_surface.id().protocol_id();
        let configured = bed
            .mutter
            .books()
            .configures
            .iter()
            .rev()
            .find(|(x, _)| *x == xdg)
            .map(|(_, serial)| *serial);
        let (header, shadow) = chrome_surfaces(&bed, p);
        let ps = bed.state.windows[&p].surface.id().protocol_id();
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        let ws = bed.state.windows[&w].surface.id().protocol_id();
        let blank = {
            let b = blanks_of(&bed, p);
            assert_eq!(b.len(), 1, "one invisible first commit");
            assert_eq!(content_count(&bed, p), 1, "and nothing else: {b:?}");
            b[0].clone()
        };
        assert_eq!(blank.input, Some(Vec::new()), "no input");
        assert_eq!(blank.opaque, None, "no opaque region");
        assert!(
            blank.acked.is_some() && blank.acked == configured,
            "it acks the pending configure: {:?} vs {configured:?}",
            blank.acked
        );
        assert!(!bed.state.windows[&p].ack.pending(), "acked");
        {
            let books = bed.mutter.books();
            let at = books
                .commits
                .iter()
                .position(|x| x.surface == ps && x.buffer == Some((1, 1)))
                .unwrap();
            // (what the blank's batch left on them: mutter merges what was
            // cached before it, `chrome_shown_before`)
            let chrome: Vec<_> = [header, shadow]
                .into_iter()
                .flat_map(|c| chrome_shown_before(&books, c, blank.batch + 1))
                .filter(|x| x.batch == blank.batch)
                .collect();
            assert!(chrome.is_empty(), "no header or shadow with it: {chrome:?}");
            let first = books
                .commits
                .iter()
                .position(|x| x.surface == ws && x.attached)
                .expect("the dialog's first frame");
            assert!(
                at < first,
                "the parent is placed before the dialog shows ({at} > {first})"
            );
        }
        assert_eq!(
            content_count(&bed, w),
            1,
            "the dialog is shown while its parent is odd"
        );
        assert_eq!(bed.state.windows[&p].frames, 0, "the blank is no frame");
        assert!(
            frame_msgs(&bed, &client_events(&bed, p), false).is_empty(),
            "no frame message for the parent"
        );
        // the even write: the parent's first frame, where the blank was
        set_counter(&bed, c, 2);
        bed.settle();
        let after = content_commits(&bed, p, 0);
        assert_eq!(after.len(), 2, "the blank and the first frame: {after:?}");
        let first = &after[1];
        assert_ne!(first.buffer, Some((1, 1)), "the first frame's own buffer");
        assert_eq!(
            first.destination, blank.destination,
            "the same surface size"
        );
        assert_eq!(first.geometry, blank.geometry, "the same window geometry");
        assert!(
            first.input.as_ref().is_some_and(|r| !r.is_empty()),
            "its input region is back: {:?}",
            first.input
        );
        let books = bed.mutter.books();
        assert!(
            books
                .commits
                .iter()
                .any(|x| x.surface == header && x.batch == first.batch && x.buffer_id.is_some()),
            "the header comes with the first frame"
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parents_staged_chrome_is_taken_off_by_its_invisible_commit() {
        // v_frozendialog x v_firstframe A4: a framed window's header and
        // shadow are painted right after its initial commit, staged on their
        // synchronized subsurfaces before any buffer. The invisible first
        // commit is a parent commit and would apply them: a header and
        // shadow around an invisible window, which R never shows. It
        // detaches both first; the first frame stages them again.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        let (p, c) = frozen_at_map(&mut bed);
        // what A4 does after the initial commit (a no-op if that ran it)
        bed.state.paint_chrome(p);
        assert!(
            bed.state.windows[&p].chrome.as_ref().unwrap().shown,
            "the header is staged"
        );
        let (header, shadow) = chrome_surfaces(&bed, p);
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        let blank = blanks_of(&bed, p);
        assert_eq!(blank.len(), 1, "the blank");
        assert_eq!(content_count(&bed, w), 1, "the dialog");
        {
            let books = bed.mutter.books();
            for surface in [header, shadow] {
                let applied: Vec<_> = books
                    .commits
                    .iter()
                    .filter(|x| x.surface == surface && x.batch == blank[0].batch)
                    .collect();
                assert!(
                    applied
                        .last()
                        .is_some_and(|x| x.attached && x.buffer_id.is_none()),
                    "the blank's batch detaches {surface}: {applied:?}"
                );
            }
        }
        set_counter(&bed, c, 2);
        bed.settle();
        let after = content_commits(&bed, p, 0);
        assert_eq!(after.len(), 2, "the blank and the first frame");
        let first = after[1].clone();
        let books = bed.mutter.books();
        for surface in [header, shadow] {
            let early = chrome_shown_before(&books, surface, first.batch);
            assert!(
                early.is_empty(),
                "{surface} on screen before the first frame: {early:?}"
            );
            assert!(
                books.commits.iter().any(|x| x.surface == surface
                    && x.batch == first.batch
                    && x.buffer_id.is_some()),
                "the first frame's batch attaches {surface}"
            );
        }
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn the_dialog_waits_for_its_parents_invisible_commit_to_be_on_screen() {
        // mutter shows the placed parent at its next stage update and
        // answers the blank's frame callback after that pass
        // (meta-wayland.c:182-221): the dialog's first frame waits for it,
        // so it is centred on the parent and shown in a later pass (it then
        // takes the focus, display.c:3233-3277), up to 50 ms
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        bed.mutter.books().hold_frames = true;
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        assert_eq!(blanks_of(&bed, p).len(), 1, "the blank");
        assert_eq!(content_count(&bed, w), 0, "the dialog waits for it");
        advance(10);
        bed.settle();
        assert_eq!(content_count(&bed, w), 0, "still");
        bed.mutter.release_frames();
        bed.settle();
        assert_eq!(content_count(&bed, w), 1, "the dialog goes at its callback");
        // a callback that never comes: the bound
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        bed.mutter.books().hold_frames = true;
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        assert_eq!(blanks_of(&bed, p).len(), 1, "the blank");
        advance(49);
        bed.settle();
        assert_eq!(content_count(&bed, w), 0, "within the bound");
        advance(1);
        bed.settle();
        assert_eq!(content_count(&bed, w), 1, "at the 50 ms bound");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn an_invisible_commit_whose_callback_never_comes_does_not_spin_the_main_loop() {
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        bed.mutter.books().hold_frames = true;
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        assert_eq!(blanks_of(&bed, p).len(), 1, "the blank");
        let timeout = bed.state.commit_timeout_ms();
        assert!(
            timeout.is_some_and(|t| t > 0 && t <= 50),
            "the bound is the poll's deadline: {timeout:?}"
        );
        advance(60);
        bed.settle();
        assert_eq!(content_count(&bed, w), 1, "the dialog went by the bound");
        assert_ne!(
            bed.state.commit_timeout_ms(),
            Some(0),
            "a passed bound is no poll timeout"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(turns < 100, "{turns} turns over a second");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_dialog_of_an_iconic_odd_counter_window_still_waits_for_it() {
        // R hides the transients of a minimised ancestor
        // (window.c:1815-1823): a parent mapped iconic gets no invisible
        // first commit, and its dialog keeps the wait for its first frame
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, c) = unmapped_sync_window(&bed, false, true, 1);
        set_wm_hints_iconic(&bed, p);
        bed.client.map_window(p).unwrap();
        redirect(&bed, p);
        bed.settle();
        assert!(bed.state.windows[&p].iconic, "mapped iconic");
        assert!(bed.state.windows[&p].frame_sync.frozen(), "odd");
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        advance(300);
        bed.settle();
        assert!(blanks_of(&bed, p).is_empty(), "no invisible first commit");
        assert_eq!(content_count(&bed, w), 0, "the dialog waits for its parent");
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(turns < 100, "{turns} turns over a second");
        set_counter(&bed, c, 2);
        bed.settle();
        assert!(blanks_of(&bed, p).is_empty(), "none at the thaw either");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parents_invisible_commit_follows_a_configure_a_new_scale_and_the_clients_resize() {
        // what the frozen window would show changes: the invisible first
        // commit goes again, so its frame rect stays the one its first frame
        // will have (R carries out a configure and the client's own resize
        // of a frozen window at once, window-x11.c:2957-2981; only drags wait
        // for its counter)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        let (p, c) = frozen_at_map(&mut bed);
        // the dialog maps (not drawn yet): the blank at its show
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        bed.settle();
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 1, "the blank");
        assert_eq!(b[0].destination, Some((220, 140)));
        assert_eq!(b[0].geometry, Some((0, 0, 220, 140)));
        // (i) mutter resizes the frozen window: X follows, the blank goes
        // again with that configure's ack
        let serial = configure_states(&mut bed, p, (500, 400), &[]);
        assert_eq!(x_size(&bed, p), (500, 400), "X resized");
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 2, "again for the configure");
        assert_eq!(b[1].acked, Some(serial), "acking it");
        assert_eq!(b[1].destination, Some((500, 400)));
        assert_eq!(b[1].geometry, Some((0, 0, 500, 400)));
        // (ii) a new S: every window is painted again (rescale_windows)
        set_monitor_scale(&mut bed, 1.25);
        bed.state.sync.as_mut().unwrap().scale = 2;
        bed.state.rescale_windows(1);
        bed.settle();
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 3, "again at the new S");
        assert_eq!(b[2].destination, Some((250, 200)), "at S = 2");
        assert_eq!(b[2].geometry, Some((0, 0, 250, 200)));
        // (iii) the client's own resize
        bed.resize(p, 440, 330);
        bed.settle();
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 4, "again for the client's resize");
        assert_eq!(b[3].destination, Some((220, 165)));
        assert_eq!(b[3].geometry, Some((0, 0, 220, 165)));
        assert_eq!(b[3].acked, None, "nothing to ack");
        bed.settle();
        assert_eq!(blanks_of(&bed, p).len(), 4, "nothing changed: no commit");
        // (iv) readiness is the first commit's: a re-commit whose callback
        // is held does not make the dialog wait again
        bed.mutter.books().hold_frames = true;
        let serial = configure_states(&mut bed, p, (260, 210), &[]);
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 5, "again for the configure");
        assert_eq!(b[4].acked, Some(serial));
        draw_all(&bed, w);
        bed.settle();
        assert_eq!(content_count(&bed, w), 1, "the dialog in the same settle");
        bed.mutter.release_frames();
        // the even write: the first frame where the last blank was
        draw_all(&bed, p);
        set_counter(&bed, c, 2);
        bed.settle();
        advance(300);
        bed.settle();
        let after = content_commits(&bed, p, 0);
        assert_eq!(after.len(), 6, "five blanks and the first frame: {after:?}");
        assert_ne!(after[5].buffer, Some((1, 1)));
        assert_eq!(
            after[5].destination, b[4].destination,
            "the same surface size"
        );
        assert_eq!(after[5].geometry, b[4].geometry, "the same window geometry");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parents_header_is_not_shown_before_its_first_frame() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        let (p, c) = frozen_at_map(&mut bed);
        let (header, shadow) = chrome_surfaces(&bed, p);
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        assert_eq!(blanks_of(&bed, p).len(), 1, "the blank");
        // A frameless window is always dirty (its first copy clears
        // `dirty`, frame.rs), so paint_header returns at its `dirty` check;
        // a first copy that failed after clearing it is the only way past
        // that check, simulated here. Then the focus moves to the invisible
        // parent: after_dispatch marks its chrome active and calls
        // paint_header, which must stage nothing before the first frame.
        bed.state.windows.get_mut(&p).unwrap().dirty = false;
        focus_keyboard(&mut bed, p, 77);
        bed.settle();
        draw_all(&bed, p);
        set_counter(&bed, c, 2);
        bed.settle();
        let after = content_commits(&bed, p, 0);
        assert_eq!(after.len(), 2, "the blank and the first frame: {after:?}");
        let first = after[1].clone();
        let books = bed.mutter.books();
        for surface in [header, shadow] {
            let early = chrome_shown_before(&books, surface, first.batch);
            assert!(
                early.is_empty(),
                "{surface} on screen before the first frame: {early:?}"
            );
            assert!(
                books.commits.iter().any(|x| x.surface == surface
                    && x.batch == first.batch
                    && x.buffer_id.is_some()),
                "the first frame's batch attaches {surface}"
            );
        }
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_dialog_of_a_frozen_dialog_of_a_frozen_window_places_both_in_order() {
        // q odd, p its transient with its own odd counter, mapped in the
        // same turn (so q is not configured at p's show), then c a
        // transient of p: q is placed first (mutter centres p on q's frame
        // rect), then p after q's blank is on screen, then c shows
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (q, _) = unmapped_sync_window(&bed, false, true, 1);
        let (p, _) = unmapped_sync_window(&bed, false, true, 1);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                p,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[q],
            )
            .unwrap();
        bed.client.map_window(q).unwrap();
        bed.client.map_window(p).unwrap();
        redirect(&bed, q);
        redirect(&bed, p);
        bed.settle();
        assert_eq!(bed.state.windows[&p].parent, Some(q), "p's parent");
        assert!(
            blanks_of(&bed, q).is_empty(),
            "nothing without a transient to show"
        );
        let c = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, c);
        bed.settle();
        bed.settle();
        let (qs, ps, cs) = (
            bed.state.windows[&q].surface.id().protocol_id(),
            bed.state.windows[&p].surface.id().protocol_id(),
            bed.state.windows[&c].surface.id().protocol_id(),
        );
        let books = bed.mutter.books();
        let at = |s: u32, blank: bool| {
            books
                .commits
                .iter()
                .position(|x| x.surface == s && x.attached && (x.buffer == Some((1, 1))) == blank)
        };
        let (qb, pb, cf) = (at(qs, true), at(ps, true), at(cs, false));
        assert!(
            qb.is_some() && pb.is_some() && cf.is_some(),
            "q's blank {qb:?}, p's {pb:?}, c's first frame {cf:?}"
        );
        assert!(qb < pb && pb < cf, "in order: q {qb:?}, p {pb:?}, c {cf:?}");
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parents_invisible_commit_goes_at_its_dialogs_show() {
        // the show-time trigger: the blank goes ahead of the dialog's
        // initial commit (both flushed by flush_initial_commits)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        bed.settle();
        let (ps, ws) = (
            bed.state.windows[&p].surface.id().protocol_id(),
            bed.state.windows[&w].surface.id().protocol_id(),
        );
        let books = bed.mutter.books();
        let blank = books
            .commits
            .iter()
            .position(|x| x.surface == ps && x.buffer == Some((1, 1)))
            .expect("the blank");
        let initial = books
            .commits
            .iter()
            .position(|x| x.surface == ws)
            .expect("the dialog's initial commit");
        assert!(!books.commits[initial].attached, "bufferless");
        assert!(
            blank < initial,
            "the blank goes first ({blank} > {initial})"
        );
    }

    #[test]
    fn a_dialogs_expired_hold_does_not_spin_the_loop_while_its_parents_own_hold_runs() {
        // s8small's verifier (missed observation 2): a transient's first
        // frame waits for its parent's (review F4) whatever holds the
        // parent's, here the parent's own hold, which a configure restarted
        // after the dialog's started. The dialog's hold expires first and
        // cannot end (try_paint returns at the F4 gate, before
        // CommitHold::blocked): it must not be a poll timeout of 0 until the
        // parent paints. The parent's own hold is the deadline.
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let p = undrawn_window(&mut bed, (20, 20, 220, 140));
        bed.settle();
        assert_eq!(bed.state.windows[&p].frames, 0, "no damage: no frame yet");
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        assert_eq!(content_count(&bed, w), 0, "behind its parent");
        advance(200);
        // smaller: no exposure, so no damage ends the restarted hold
        configure_states(&mut bed, p, (180, 120), &[]);
        let s = &bed.state.windows[&p];
        assert_eq!(s.frames, 0, "still no frame");
        assert!(s.commit_hold.holding(), "the parent's hold restarted");
        advance(60);
        bed.settle();
        assert_eq!(
            content_count(&bed, w),
            0,
            "the dialog's hold passed: still behind"
        );
        let now = (bed.state.commit_clock)();
        let left = bed.state.windows[&p]
            .commit_hold
            .remaining(now)
            .expect("the parent's hold");
        assert!(left > Duration::ZERO, "the parent's hold runs");
        let timeout = bed.state.commit_timeout_ms();
        assert!(
            timeout.is_some_and(|t| (i64::from(t) - left.as_millis() as i64).abs() <= 1),
            "the parent's hold is the deadline: {timeout:?} vs {left:?}"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(turns < 100, "{turns} turns over a second");
        assert_eq!(content_count(&bed, p), 1, "the parent at its hold's bound");
        assert_eq!(content_count(&bed, w), 1, "and the dialog after it");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parents_invisible_commit_without_a_viewporter_is_a_clear_buffer_of_its_size() {
        // without wp_viewporter (mutter always has it) the surface is its
        // buffer: the invisible first commit is a zero-filled (transparent)
        // buffer of the first frame's size, its own, replaced when the size
        // changes and destroyed when the first frame replaces it
        let Some(mut bed) = Bed::without_viewporter() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let (p, c) = frozen_at_map(&mut bed);
        assert!(bed.state.windows[&p].viewport.is_none(), "no viewport");
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        let b = content_commits(&bed, p, 0);
        assert_eq!(b.len(), 1, "the blank");
        assert_eq!(
            b[0].buffer,
            Some((220, 140)),
            "a buffer of the surface's size"
        );
        assert_eq!(b[0].destination, None, "no viewport");
        assert_eq!(b[0].input, Some(Vec::new()), "no input");
        assert_eq!(content_count(&bed, w), 1, "the dialog shows");
        let old = b[0].buffer_id.expect("its buffer");
        bed.resize(p, 300, 200);
        bed.settle();
        let b = content_commits(&bed, p, 0);
        assert_eq!(b.len(), 2, "again at the new size");
        assert_eq!(b[1].buffer, Some((300, 200)));
        let last = b[1].buffer_id.expect("its buffer");
        assert_ne!(last, old, "a new buffer");
        assert!(
            bed.mutter.books().destroys.contains(&old),
            "the old one destroyed"
        );
        draw_all(&bed, p);
        set_counter(&bed, c, 2);
        bed.settle();
        advance(300);
        bed.settle();
        let after = content_commits(&bed, p, 0);
        assert_eq!(after.len(), 3, "and the first frame: {after:?}");
        assert_ne!(after[2].buffer_id, Some(last), "the frame's own buffer");
        assert!(
            bed.mutter.books().destroys.contains(&last),
            "the blank's destroyed"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parents_invisible_commit_goes_again_to_ack_an_activation_at_its_size() {
        // the re-commit rule's other trigger: a configure that asks for no
        // new size (mutter activating the placed parent, as it does when it
        // shows it: the container's runs log "invisible first commit again
        // ... ack Some(N)" after "activated true") still waits for its ack,
        // which only a commit carries; the invisible first commit goes again
        // with it, at the same surface size and window geometry
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        map_transient_of(&mut bed, p, (60, 60, 120, 80));
        bed.settle();
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 1, "the blank");
        assert!(!bed.state.windows[&p].ack.pending(), "its configure acked");
        // xdg_toplevel's activated state (4), at the size it has
        let serial = configure_states(&mut bed, p, (220, 140), &[4]);
        assert_eq!(x_size(&bed, p), (220, 140), "X keeps its size");
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 2, "again for the activation's ack: {b:?}");
        assert_eq!(b[1].acked, Some(serial), "acking it");
        assert_eq!(b[1].destination, b[0].destination, "the same surface size");
        assert_eq!(b[1].geometry, b[0].geometry, "the same window geometry");
        assert!(!bed.state.windows[&p].ack.pending(), "nothing left to ack");
        bed.settle();
        assert_eq!(blanks_of(&bed, p).len(), 2, "nothing more to commit");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parent_waiting_for_its_size_its_axes_its_ack_or_its_showing_gets_no_invisible_commit()
     {
        // commit_blank's other guards, each alone (the iconic one is
        // the_dialog_of_an_iconic_odd_counter_window_still_waits_for_it):
        // while the ack of the parent's configure is held for an X resize, a
        // commit would answer nothing at the size from before the resize
        // (for its first configure: a buffer attached before that ack,
        // xdg-shell's unconfigured_buffer); while its first frame waits for
        // the size a configure gave X (`first_size`) or for a pre-map
        // maximise's axes (`first_axes`), it would show a frame rect its
        // first frame will not have; a suspended window commits nothing until
        // mutter shows it again. With the hold gone the same parent is
        // placed at once, acking its first configure.
        for what in [
            "its ack is held for an X resize",
            "its first frame waits for its configured size",
            "it waits for a pre-map maximise's axes",
            "it is suspended",
        ] {
            let mut bed = bed!(true, []);
            use_fake_clock(&mut bed);
            let (p, _) = frozen_at_map(&mut bed);
            let now = (bed.state.commit_clock)();
            let s = bed.state.windows.get_mut(&p).unwrap();
            assert!(s.ack.pending(), "its first configure waits for its ack");
            match what {
                "its ack is held for an X resize" => s.ack.request(),
                "its first frame waits for its configured size" => s.first_size = true,
                "it waits for a pre-map maximise's axes" => s.first_axes = Some((1, now)),
                _ => s.suspended = true,
            }
            assert!(
                !bed.state.commit_blank(p, None, 0),
                "no invisible first commit while {what}"
            );
            assert!(bed.state.windows[&p].blank.is_none(), "while {what}");
            let s = bed.state.windows.get_mut(&p).unwrap();
            s.ack.decided();
            (s.first_size, s.first_axes, s.suspended) = (false, None, false);
            assert!(
                bed.state.commit_blank(p, None, 0),
                "placed once nothing holds it ({what})"
            );
            bed.settle();
            let b = blanks_of(&bed, p);
            assert_eq!(b.len(), 1, "{what}: {b:?}");
            assert!(b[0].acked.is_some(), "acking its first configure ({what})");
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    #[test]
    fn the_dialog_of_a_suspended_odd_counter_window_waits_until_mutter_shows_it_again() {
        // mutter suspends a window it does not show (xdg-shell's suspended
        // state): a suspended frozen parent is not placed (a suspended window
        // commits nothing) and its dialog keeps the wait; the configure that
        // takes the state off lets the dialog's next paint place the parent,
        // and the dialog follows
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        // xdg_toplevel's suspended state (9, xdg_wm_base 6)
        configure_states(&mut bed, p, (220, 140), &[9]);
        assert!(bed.state.windows[&p].suspended, "suspended");
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        advance(300);
        bed.settle();
        assert!(
            blanks_of(&bed, p).is_empty(),
            "no invisible first commit while it is suspended"
        );
        assert_eq!(content_count(&bed, w), 0, "the dialog waits for its parent");
        configure_states(&mut bed, p, (220, 140), &[]);
        assert!(!bed.state.windows[&p].suspended, "shown again");
        bed.settle();
        let b = blanks_of(&bed, p);
        assert_eq!(b.len(), 1, "placed now: {b:?}");
        assert_eq!(content_count(&bed, w), 1, "and the dialog shows");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parent_presented_on_its_emulated_mode_gets_no_invisible_commit() {
        // a fullscreen game shown on its emulated mode composes its monitor
        // itself (the letterbox on its parent surface, `refresh_presentation`):
        // it keeps the wait, and its parent surface gets no invisible first
        // commit over that letterbox
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        // the agent's emulated 640x480 mode for it on the 1280x720 monitor
        let mode = bed.atom(b"_XWLBRIDGE_EMULATED_MODE");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                p,
                mode,
                AtomEnum::CARDINAL,
                &[0, 0, 1280, 720, 640, 480],
            )
            .unwrap();
        bed.settle();
        assert!(
            bed.state.windows[&p].present.is_some(),
            "presented on its emulated mode"
        );
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        advance(300);
        bed.settle();
        assert!(
            bed.state.windows[&p].blank.is_none(),
            "no invisible first commit for a presented game"
        );
        assert!(blanks_of(&bed, p).is_empty(), "none on its surface");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_dialog_shown_before_its_frozen_parents_first_resize_is_answered_places_it_at_that_size() {
        // The parent's first configure gives it a size (it opens maximised):
        // the bridge resizes X, the ack of that configure waits for X's
        // answer (configack: held) and the first frame for X's size
        // (`first_size`). The dialog's map, queued before that answer, is
        // read with it (after_dispatch's reply), and shows the dialog while
        // the ack is held: its show must not place the parent then, which
        // would attach a buffer before acking the first configure
        // (xdg-shell's unconfigured_buffer) at the size from before the
        // resize. The parent's first invisible commit acks that configure,
        // at the size X has after it.
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        bed.mutter.books().first_configure_maximized = true;
        let (p, _) = unmapped_sync_window(&bed, false, true, 1);
        bed.client.map_window(p).unwrap();
        redirect(&bed, p);
        let d = unmapped_window(&bed, (60, 60, 120, 80));
        bed.client
            .change_property32(
                PropMode::REPLACE,
                d,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[p],
            )
            .unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        // p is shown and its initial commit goes; the fake answers with the
        // maximised first configure, not read yet
        bed.turn();
        assert!(bed.state.windows.contains_key(&p), "the parent is shown");
        assert!(!bed.state.windows[&p].configured, "not configured yet");
        // the dialog's map, done by the server before the bridge's resize
        redirect(&bed, d);
        bed.client.map_window(d).unwrap();
        bed.client.sync().unwrap();
        bed.queue.roundtrip(&mut bed.state).unwrap();
        assert!(bed.state.windows[&p].configured, "the first configure read");
        let xdg = bed.state.windows[&p].xdg_surface.id().protocol_id();
        let first = bed
            .mutter
            .books()
            .configures
            .iter()
            .find(|(x, _)| *x == xdg)
            .map(|(_, serial)| *serial)
            .expect("the first configure");
        bed.state.after_dispatch(&bed.qh);
        assert!(
            bed.state.windows.contains_key(&d),
            "the dialog was shown in the turn that resized X"
        );
        assert_eq!(x_size(&bed, p), (1280, 688), "X resized");
        draw_all(&bed, d);
        bed.settle();
        let b = blanks_of(&bed, p);
        assert!(!b.is_empty(), "the parent is placed");
        assert_eq!(
            b[0].acked,
            Some(first),
            "its first invisible commit acks its first configure: {b:?}"
        );
        assert!(
            b.iter().all(|c| c.destination == Some((1280, 688))),
            "none at the size from before the resize: {b:?}"
        );
        assert_eq!(b.len(), 1, "placed once: {b:?}");
        assert_eq!(content_count(&bed, d), 1, "and the dialog shows");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_frozen_parent_that_goes_away_before_its_first_frame_destroys_its_invisible_commits_buffer()
    {
        // without a viewporter the invisible first commit's buffer and pool
        // are the window's own (`Blank::own`): a window that goes away still
        // frozen destroys them (the unshow path), as the first frame does
        // when it replaces them
        let Some(mut bed) = Bed::without_viewporter() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let (p, _) = frozen_at_map(&mut bed);
        let w = map_transient_of(&mut bed, p, (60, 60, 120, 80));
        draw_all(&bed, w);
        bed.settle();
        let b = content_commits(&bed, p, 0);
        assert_eq!(b.len(), 1, "the blank");
        let buffer = b[0].buffer_id.expect("its own buffer");
        let pool = bed.mutter.books().buffer_pools[&buffer].0;
        // the client withdraws the parent while it is still odd
        bed.client.unmap_window(p).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&p), "it went away");
        let books = bed.mutter.books();
        assert!(books.destroys.contains(&buffer), "its buffer destroyed");
        assert!(books.destroys.contains(&pool), "and its pool");
        assert_eq!(books.errors, Vec::<String>::new());
    }

    /// A window of the client mapped and shown that has not drawn: its
    /// first frame waits for its first damage, up to the 250 ms hold (the
    /// redirect comes after the DAMAGE made at CreateNotify, so it is no
    /// draw: `a_new_windows_first_commit_waits_for_its_first_damage`).
    fn undrawn_window(bed: &mut Bed, rect: (i16, i16, u16, u16)) -> Window {
        let w = unmapped_window(bed, rect);
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        redirect(bed, w);
        bed.client.map_window(w).unwrap();
        w
    }

    #[test]
    fn a_first_size_wait_ends_in_its_turn_and_the_first_frame_hold_stays_the_poll_deadline() {
        // ux_s8small 1, verified: S8's review (s8r6 5.2) asked whether a
        // first frame that waits for its first size (`Shown::first_size`)
        // longer than the 250 ms first-frame hold spins the loop, try_paint
        // returning at that gate before CommitHold::blocked. That wait never
        // reaches a poll: configure_size starts it in after_dispatch and
        // first_frames_sized ends it in the same turn, before the poll
        // timeout is taken. So the hold's own bound is the poll's deadline:
        // the loop sleeps until it, and a client that never draws gets its
        // first frame at 250 ms (a skip of that hold, as round 1 of this task
        // made, left the loop no deadline at all)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let w = undrawn_window(&mut bed, (20, 20, 200, 150));
        bed.settle();
        assert_eq!(bed.state.windows[&w].frames, 0, "no damage: no frame yet");
        // the compositor's first configure gives it another size (it opens
        // maximised): X is resized and the first frame waits for that size
        let ((), lines) = crate::logcap::capture(|| {
            configure_states(&mut bed, w, (400, 300), &[1]);
        });
        let said = |text: &str| lines.iter().any(|(_, l)| l.contains(text));
        assert!(
            said("first frame waits for its configured size"),
            "the wait was armed: {lines:?}"
        );
        assert!(said("first frame at its configured size"), "and ended");
        let s = &bed.state.windows[&w];
        assert!(!s.first_size, "the wait ended in its turn");
        assert_eq!(x_size(&bed, w), (400, 300));
        assert_eq!(s.frames, 0, "no damage at the new size yet");
        assert!(s.commit_hold.holding(), "the first frame's hold");
        advance(100);
        let timeout = bed.state.commit_timeout_ms();
        assert!(
            timeout.is_some_and(|t| t > 0 && t <= 250 - 100),
            "the hold's bound is the poll's deadline: {timeout:?}"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(turns < 10, "{turns} turns over a second");
        let after = content_commits(&bed, w, 0);
        assert_eq!(after.len(), 1, "the first frame at the hold's bound");
        assert_eq!(after[0].buffer, Some((400, 300)), "at the configured size");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_maximise_wait_does_not_spin_the_main_loop_past_the_first_frame_hold() {
        // ux_s8small 1, the same gate that can outlast the hold: E10's
        // pre-map one-axis maximise waits up to FIRST_AXES_HOLD (500 ms) for
        // the configure that carries its axis, and try_paint returns at that
        // gate before CommitHold::blocked, so from the 250 ms first-frame
        // hold's bound to the axes' bound every turn had a poll timeout of 0
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let w = bed.window((20, 20, 220, 140), false, &[vert]);
        redirect(&bed, w);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert!(bed.state.windows[&w].first_axes.is_some(), "the axes wait");
        assert!(
            bed.state.windows[&w].commit_hold.holding(),
            "the 250 ms hold"
        );
        advance(300);
        bed.settle();
        assert_eq!(buffer_commits(&bed, w), Vec::<(i32, i32)>::new());
        assert_ne!(
            bed.state.commit_timeout_ms(),
            Some(0),
            "a hold behind the axes wait is not a poll timeout"
        );
        // the loop's turns as the main loop times them: the axes' bound is
        // its own deadline (axes_timeout_ms)
        let (mut turns, mut virtual_ms) = (0u32, 0u64);
        while virtual_ms < 1000 && turns < 1000 {
            let timeout = bed
                .state
                .commit_timeout_ms()
                .into_iter()
                .chain(bed.state.axes_timeout_ms())
                .min()
                .unwrap_or(1000);
            let ms = u64::try_from(timeout.max(0)).unwrap_or(1000);
            advance(ms);
            bed.settle();
            virtual_ms += ms;
            turns += 1;
        }
        assert!(
            turns < 10,
            "the axes wait spun the loop {turns} times over a second"
        );
        assert_eq!(
            buffer_commits(&bed, w),
            vec![(220, 140)],
            "shown as it is at the axes' bound"
        );
    }

    #[test]
    fn a_dialog_of_a_parent_suspended_before_its_first_frame_does_not_spin_the_main_loop() {
        // ux_s8small 1, the other wait before CommitHold::blocked that the
        // parent walk missed (integration of int58/59, item 3): a transient
        // child's first frame waits for its parent's (review F4), and a
        // parent the compositor suspended before its first frame has none
        // until it is unsuspended, so the child's expired 250 ms hold was a
        // poll timeout of 0 on every turn (the parent's own hold is skipped
        // while it is suspended)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let p = undrawn_window(&mut bed, (20, 20, 300, 200));
        bed.settle();
        assert_eq!(bed.state.windows[&p].frames, 0, "no first frame yet");
        configure_states(&mut bed, p, (0, 0), &[9]);
        assert!(bed.state.windows[&p].suspended, "suspended");
        let w = unmapped_window(&bed, (60, 60, 120, 80));
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[p],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        assert_eq!(bed.state.windows[&w].parent, Some(p), "the dialog's parent");
        advance(300);
        bed.settle();
        assert_eq!(bed.state.windows[&w].frames, 0, "behind its parent");
        assert_ne!(
            bed.state.commit_timeout_ms(),
            Some(0),
            "a hold behind a suspended parent is not a poll timeout"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(
            turns < 100,
            "a dialog of a suspended parent spun the loop {turns} times over a second"
        );
        // unsuspended: both first frames go
        configure_states(&mut bed, p, (0, 0), &[]);
        assert!(!bed.state.windows[&p].suspended);
        advance(250);
        bed.settle();
        bed.settle();
        assert_eq!(content_count(&bed, p), 1, "the parent's first frame");
        assert_eq!(content_count(&bed, w), 1, "the dialog's, after it");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_resize_hold_on_an_odd_counter_window_does_not_spin_the_main_loop() {
        // B1: a maximise's 100 ms hold (no sync request) on a window whose
        // extended counter is odd (a frame being drawn): its bound passes
        // while the window is frozen
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        set_counter(&bed, c, 3);
        bed.settle();
        assert!(bed.state.windows[&w].frame_sync.frozen());
        let before = content_count(&bed, w);
        configure_states(&mut bed, w, (1280, 688), &[1]);
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "a maximise: {ev:?}");
        assert!(
            bed.state.windows[&w].commit_hold.holding(),
            "the 100 ms hold"
        );
        advance(150);
        bed.settle();
        assert_ne!(
            bed.state.commit_timeout_ms(),
            Some(0),
            "a frozen window's expired hold is not a poll timeout"
        );
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(
            turns < 100,
            "an odd-frozen window spun the loop {turns} times over a second"
        );
        assert_eq!(content_count(&bed, w), before, "nothing shown while odd");
        // the even write: the maximised frame goes at once
        set_counter(&bed, c, 4);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1, "the frame at the write");
        assert_eq!(bed.state.commit_timeout_ms(), None, "the hold is over");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn each_even_value_gets_one_frame_drawn_after_its_commits_callback_and_one_timings() {
        let Some(mut bed) = Bed::with_presentation(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.present(None, 0);
        bed.settle();
        client_events(&bed, w);
        bed.mutter.books().hold_frames = true;
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x00ff00))
            .unwrap();
        // two frames before one commit's callback: odd, draw, even, twice
        for v in [1, 2, 3, 4] {
            if v % 2 == 0 {
                fill_rects(&bed, w, gc, &[(0, 0, 10, 10)]);
            }
            set_counter(&bed, c, v);
        }
        bed.settle();
        let ev = client_events(&bed, w);
        assert!(
            frame_msgs(&bed, &ev, false).is_empty(),
            "none before the callback: {ev:?}"
        );
        // the next frame's drawing comes before the callback: the paint at the
        // callback commits again, and that commit carries no frame
        fill_rects(&bed, w, gc, &[(20, 20, 10, 10)]);
        bed.settle();
        let before = monotonic_ns().unwrap() / 1000;
        bed.mutter.release_frames();
        bed.settle();
        let after = monotonic_ns().unwrap() / 1000;
        let ev = client_events(&bed, w);
        let drawn = frame_msgs(&bed, &ev, false);
        let serials: Vec<u32> = drawn.iter().map(|d| d[0]).collect();
        // newest first, as mutter's send_frame_drawn walks its prepended
        // list (meta-sync-counter.c:491, 569-585; ux_s8small 5)
        assert_eq!(serials, vec![4, 2], "one FRAME_DRAWN each, newest first");
        let t = u64::from(drawn[0][2]) | (u64::from(drawn[0][3]) << 32);
        assert!(
            (framesync::frame_time(before)..=framesync::frame_time(after)).contains(&t),
            "t is mutter's time when FRAME_DRAWN goes"
        );
        let presented = after + 5000;
        bed.mutter.present(Some(presented), 16_666_666);
        bed.settle();
        let ev = client_events(&bed, w);
        let timings = frame_msgs(&bed, &ev, true);
        assert_eq!(timings.len(), 2, "one TIMINGS each: {timings:?}");
        // (complete_frame's walk, 511-542: newest first too)
        for (d, serial) in timings.iter().zip([4, 2]) {
            assert_eq!(d[0], serial);
            let offset = framesync::frame_time(presented) as i64 - t as i64;
            assert_eq!(d[2] as i32 as i64, offset, "presentation - t, in us");
            assert_eq!((d[3], d[4]), (16_667, 2000));
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn an_even_value_with_nothing_drawn_still_commits_once_and_gets_its_messages() {
        let Some(mut bed) = Bed::with_presentation(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.present(None, 0);
        bed.settle();
        client_events(&bed, w);
        let before = content_count(&bed, w);
        set_counter(&bed, c, 2);
        bed.settle();
        assert_eq!(
            content_count(&bed, w),
            before + 1,
            "mutter queues a full redraw"
        );
        bed.mutter
            .present(Some(monotonic_ns().unwrap() / 1000), 16_666_666);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(frame_msgs(&bed, &ev, false).len(), 1, "{ev:?}");
        assert_eq!(frame_msgs(&bed, &ev, true).len(), 1, "{ev:?}");
        assert_eq!(content_count(&bed, w), before + 1, "and nothing more");
    }

    #[test]
    fn a_suspended_windows_frame_goes_by_the_timer_with_zeroed_timings() {
        // mutter's obscured window: FRAME_DRAWN and TIMINGS [lo, hi, 0, 0,
        // 2000] at the last FRAME_DRAWN + 6 refresh intervals (60 Hz)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        configure_states(&mut bed, w, (0, 0), &[9]);
        assert!(bed.state.windows[&w].suspended);
        client_events(&bed, w);
        // the show-time frame went at show: its time is the last FRAME_DRAWN
        set_counter(&bed, c, 2);
        bed.settle();
        advance(99);
        bed.settle();
        assert!(
            client_events(&bed, w).is_empty(),
            "not before 6 x 16.667 ms"
        );
        advance(2);
        bed.settle();
        let ev = client_events(&bed, w);
        let (drawn, timings) = (frame_msgs(&bed, &ev, false), frame_msgs(&bed, &ev, true));
        assert_eq!(drawn.len(), 1, "{ev:?}");
        assert_eq!(drawn[0][..2], [2, 0]);
        assert_eq!(timings, vec![[2, 0, 0, 0, 2000]]);
        // shown again: its commit and callback send nothing more for 2
        configure_states(&mut bed, w, (0, 0), &[]);
        let ev = client_events(&bed, w);
        assert!(frame_msgs(&bed, &ev, false).is_empty() && frame_msgs(&bed, &ev, true).is_empty());
    }

    #[test]
    fn a_frame_whose_callback_does_not_come_goes_by_the_timer() {
        // a covered surface gets no frame callback from mutter 50.1
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = sync_window(&mut bed, true, 0);
        bed.mutter.books().hold_frames = true;
        set_counter(&bed, c, 2);
        bed.settle();
        advance(100);
        bed.settle();
        assert!(frame_msgs(&bed, &client_events(&bed, w), false).is_empty());
        advance(1);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(frame_msgs(&bed, &ev, false).len(), 1, "{ev:?}");
        assert_eq!(frame_msgs(&bed, &ev, true), vec![[2, 0, 0, 0, 2000]]);
        bed.mutter.release_frames();
        bed.settle();
        assert!(
            client_events(&bed, w).is_empty(),
            "the late callback sends nothing"
        );
    }

    #[test]
    fn an_extended_window_gets_its_map_frame_at_once() {
        // R: FRAME_DRAWN for the value at map and TIMINGS [0,0,0,0,2000]
        // about 5 ms after the map, from mutter's timer (the new actor is on
        // no stage view), with no paint
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        bed.mutter.books().hold_frames = true;
        let (w, _) = unmapped_sync_window(&bed, false, true, 6);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        // it draws at once: its first commit could carry the frame, and must
        // not (no paint sends it on R)
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x0000ff))
            .unwrap();
        fill_rects(&bed, w, gc, &[(0, 0, 220, 140)]);
        // (no time passes: the timer fires in the loop's next pass)
        let mut ev = Vec::new();
        for _ in 0..3 {
            bed.settle();
            ev.extend(client_events(&bed, w));
        }
        assert_eq!(content_count(&bed, w), 1, "its first frame is committed");
        assert_eq!(frame_msgs(&bed, &ev, false).len(), 1, "{ev:?}");
        assert_eq!(frame_msgs(&bed, &ev, false)[0][..2], [6, 0]);
        assert_eq!(frame_msgs(&bed, &ev, true), vec![[6, 0, 0, 0, 2000]]);
    }

    #[test]
    fn a_frame_before_the_first_commit_rides_that_commit() {
        // R: a GTK 3 window's even value written before its first paint got
        // FRAME_DRAWN after that paint, with real timings (not the timer)
        let Some(mut bed) = Bed::with_presentation(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        bed.mutter.books().hold_frames = true;
        let (w, c) = unmapped_sync_window(&bed, false, true, 0);
        // shown, but its first commit cannot be made yet (in the bed: until
        // the window is redirected; on a desktop: until its first configure
        // or its first damage, bounded by commithold's first frame)
        bed.client.map_window(w).unwrap();
        // its map frame first (the timer fires in the loop's next pass, and
        // a value queued before that would go with it, as in mutter)
        let mut map_frame = Vec::new();
        for _ in 0..3 {
            bed.settle();
            map_frame.extend(frame_msgs(&bed, &client_events(&bed, w), false));
            if !map_frame.is_empty() {
                break;
            }
        }
        assert_eq!(map_frame.len(), 1, "the map frame");
        set_counter(&bed, c, 2);
        bed.settle();
        advance(150);
        bed.settle();
        assert_eq!(content_count(&bed, w), 0, "no first commit yet");
        let ev = client_events(&bed, w);
        assert!(
            frame_msgs(&bed, &ev, false).is_empty(),
            "not by the timer: {ev:?}"
        );
        redirect(&bed, w);
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x0000ff))
            .unwrap();
        fill_rects(&bed, w, gc, &[(0, 0, 220, 140)]);
        bed.settle();
        assert_eq!(content_count(&bed, w), 1, "the first commit");
        assert!(frame_msgs(&bed, &client_events(&bed, w), false).is_empty());
        bed.mutter.release_frames();
        bed.settle();
        bed.mutter
            .present(Some(monotonic_ns().unwrap() / 1000), 16_666_666);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(frame_msgs(&bed, &ev, false).len(), 1, "{ev:?}");
        let timings = frame_msgs(&bed, &ev, true);
        assert_eq!(timings.len(), 1, "{ev:?}");
        assert_eq!((timings[0][0], timings[0][3]), (2, 16_667), "real timings");
    }

    #[test]
    fn a_window_without_sync_gets_no_request_with_a_counter() {
        // an engine without the SYNC extension: V10's hold exactly
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        bed.state.sync_ext = None;
        let (w, _) = unmapped_sync_window(&bed, false, true, 0);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        let ev = client_events(&bed, w);
        assert!(
            frame_msgs(&bed, &ev, false).is_empty(),
            "no map frame: {ev:?}"
        );
        assert_eq!(
            bed.state.windows[&w].frame_sync.mode(),
            None,
            "no counter read"
        );
        let before = content_count(&bed, w);
        drag_configure(&mut bed, w, (300, 200));
        let ev = client_events(&bed, w);
        assert!(requests(&bed, &ev).is_empty(), "{ev:?}");
        advance(100);
        bed.settle();
        assert_eq!(content_count(&bed, w), before + 1, "V10's bound");
    }

    #[test]
    fn without_throttle_the_held_step_goes_right_after_the_answered_commit() {
        // XWLBRIDGE_SHOW_NOTHROTTLE: no frame callbacks are asked for
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        bed.state.throttle = false;
        let (w, c) = sync_window(&mut bed, true, 0);
        drag_configure(&mut bed, w, (300, 200));
        drag_configure(&mut bed, w, (320, 220));
        let ev = client_events(&bed, w);
        assert_eq!(configures(&ev), vec![(300, 200)]);
        set_counter(&bed, c, 240);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(requests(&bed, &ev).len(), 1, "{ev:?}");
        assert_eq!(configures(&ev), vec![(320, 220)]);
        // and frame messages go by the timer
        advance(101);
        bed.settle();
        let ev = client_events(&bed, w);
        assert!(
            frame_msgs(&bed, &ev, false).iter().any(|d| d[0] == 240),
            "{ev:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_override_redirect_window_with_a_counter_gets_frame_drawn() {
        // the verifier's M1: show_or_toplevel reads the counter too (mutter's
        // INCLUDE_OR row); a GTK 3 tooltip waits for FRAME_DRAWN
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        let (w, c) = unmapped_sync_window(&bed, true, true, 0);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        assert!(
            matches!(
                bed.state.windows.get(&w).map(|s| &s.role),
                Some(Role::Toplevel(_))
            ),
            "shown as a borderless toplevel"
        );
        assert_eq!(
            bed.state.windows[&w].frame_sync.mode(),
            Some(framesync::Mode::Extended),
            "its counter is read"
        );
        // (an override-redirect window is shown late in the bed's turn: the
        // main loop's next pass sends its map frame, with no time passing)
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(
            frame_msgs(&bed, &ev, false).len(),
            1,
            "its map frame: {ev:?}"
        );
        bed.painted(w);
        bed.settle();
        set_counter(&bed, c, 2);
        bed.settle();
        let ev = client_events(&bed, w);
        let drawn = frame_msgs(&bed, &ev, false);
        assert_eq!(drawn.len(), 1, "{ev:?}");
        assert_eq!(drawn[0][..2], [2, 0], "after its commit's callback");
        assert!(content_count(&bed, w) > 0);
    }

    // ---- S8 for the windows the bridge does not show (unshown.rs) ----

    /// An unmapped override-redirect window of the client at `rect` with an
    /// extended counter pair at `value` (GTK 3's popups: its drag IPC window,
    /// its drag icon, its menus): (window, the counter that paces frames).
    fn unmapped_or_sync_window(bed: &Bed, rect: (i16, i16, u16, u16), value: u64) -> (Window, u32) {
        let w = unmapped_or_window(bed, rect);
        let paced = sync_counter(bed, value);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_SYNC_REQUEST_COUNTER"),
                AtomEnum::CARDINAL,
                &[sync_counter(bed, 0), paced],
            )
            .unwrap();
        (w, paced)
    }

    /// The serials of the `_NET_WM_FRAME_DRAWN` messages among `ev`.
    fn drawn_serials(bed: &Bed, ev: &[ClientEv]) -> Vec<u64> {
        frame_msgs(bed, ev, false)
            .iter()
            .map(|d| u64::from(d[0]) | (u64::from(d[1]) << 32))
            .collect()
    }

    #[test]
    fn gtk3s_drag_ipc_window_off_the_screen_gets_frame_drawn_by_mutters_timer() {
        // GTK 3's drag IPC window (gtkdnd.c: a popup GtkWindow at -99,-99,
        // 1x1, which takes the drag's pointer grab, so the drag's motion is
        // reported on it): mapped while its first frame is drawn (odd), then
        // even. The bridge does not show it (off the screen and 1x1), but
        // mutter manages it (not InputOnly, not its own -100,-100 window)
        // and, off every stage view, sends its frame messages by the timer;
        // without them GTK 3's frame clock of it stays frozen and the drag
        // never handles its motion (measured: run_dnd_actions.sh x-wl rows)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_or_sync_window(&bed, (-99, -99, 1, 1), 1);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "not shown");
        assert!(drawn_serials(&bed, &client_events(&bed, w)).is_empty());
        // its odd value freezes nothing shown: no wakeups for it
        assert_eq!(bed.state.commit_timeout_ms(), None);
        let turns = loop_turns_over_a_second(&mut bed);
        assert!(turns <= 2, "the loop slept: {turns} turns");
        set_counter(&bed, c, 2);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(drawn_serials(&bed, &ev), [2], "at once, none went: {ev:?}");
        assert_eq!(
            frame_msgs(&bed, &ev, true),
            [[2, 0, 0, 0, 2000]],
            "zeroed timings, as mutter's finish_incomplete"
        );
        // its next frame: six refresh intervals after the last FRAME_DRAWN
        advance(10);
        set_counter(&bed, c, 3);
        set_counter(&bed, c, 4);
        bed.settle();
        assert!(drawn_serials(&bed, &client_events(&bed, w)).is_empty());
        advance(90);
        bed.settle();
        assert!(
            drawn_serials(&bed, &client_events(&bed, w)).is_empty(),
            "100 ms: not yet (100.002)"
        );
        assert!(bed.state.commit_timeout_ms().is_some_and(|t| t <= 1));
        advance(1);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(drawn_serials(&bed, &ev), [4], "{ev:?}");
        assert_eq!(frame_msgs(&bed, &ev, true), [[4, 0, 0, 0, 2000]]);
        assert_eq!(bed.state.commit_timeout_ms(), None, "nothing more due");
        // unmapped: mutter unmanages it, the bridge's alarm goes
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.unshown.contains_key(&w));
        set_counter(&bed, c, 6);
        bed.settle();
        advance(200);
        bed.settle();
        assert!(drawn_serials(&bed, &client_events(&bed, w)).is_empty());
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    #[test]
    fn a_drag_icon_gets_frame_drawn_at_the_paint_pace_on_the_screen() {
        // a drag icon is never shown (`show_popup`), but mutter paints it:
        // FRAME_DRAWN after the stage's next paint, at most once a refresh
        // interval; moved off the screen, by mutter's six-interval timer
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_or_sync_window(&bed, (300, 200, 24, 24), 2);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_WINDOW_TYPE"),
                AtomEnum::ATOM,
                &[bed.atom(b"_NET_WM_WINDOW_TYPE_DND")],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "not shown");
        assert_eq!(
            drawn_serials(&bed, &client_events(&bed, w)),
            [2],
            "drawn at map: at once (mutter's constructed)"
        );
        advance(5);
        set_counter(&bed, c, 3);
        set_counter(&bed, c, 4);
        bed.settle();
        assert!(drawn_serials(&bed, &client_events(&bed, w)).is_empty());
        advance(11);
        bed.settle();
        assert!(
            drawn_serials(&bed, &client_events(&bed, w)).is_empty(),
            "16 ms"
        );
        advance(1);
        bed.settle();
        assert_eq!(
            drawn_serials(&bed, &client_events(&bed, w)),
            [4],
            "one refresh interval (16.667 ms) after the last"
        );
        // off the screen now: mutter's timer, six intervals after the last
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().x(-50).y(-50))
            .unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "still not shown");
        advance(5);
        set_counter(&bed, c, 5);
        set_counter(&bed, c, 6);
        bed.settle();
        advance(90);
        bed.settle();
        assert!(
            drawn_serials(&bed, &client_events(&bed, w)).is_empty(),
            "95 ms after the last"
        );
        advance(6);
        bed.settle();
        assert_eq!(drawn_serials(&bed, &client_events(&bed, w)), [6]);
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    #[test]
    fn an_unshown_window_moved_onto_the_screen_gets_its_frames_at_the_paint_pace() {
        // ux_s8small 3: a window the bridge never shows (a drag icon) off the
        // screen has its frames on mutter's six-interval timer; moved onto
        // the screen, mutter paints it, and its paint() cancels that timer
        // and gives the frames to the paint, whose after_paint sends them
        // (meta-window-actor-x11.c:1137-1145, 1219-1229): FRAME_DRAWN at the
        // paint pace (one refresh interval after the last), not up to the six
        // intervals (100 ms) later
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_or_sync_window(&bed, (-50, -50, 24, 24), 2);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_WINDOW_TYPE"),
                AtomEnum::ATOM,
                &[bed.atom(b"_NET_WM_WINDOW_TYPE_DND")],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(bed.state.unshown.contains_key(&w), "followed, not shown");
        assert_eq!(
            drawn_serials(&bed, &client_events(&bed, w)),
            [2],
            "at map: at once"
        );
        // off the screen: the next frame waits for the six intervals
        advance(5);
        set_counter(&bed, c, 3);
        set_counter(&bed, c, 4);
        bed.settle();
        assert!(drawn_serials(&bed, &client_events(&bed, w)).is_empty());
        assert!(
            bed.state.commit_timeout_ms().is_some_and(|t| t > 80),
            "mutter's timer for a window on no stage view"
        );
        // onto the screen 5 ms later
        advance(5);
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().x(300).y(200))
            .unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "still not shown");
        assert!(
            bed.state.commit_timeout_ms().is_some_and(|t| t <= 7),
            "the paint pace: 16.667 ms after the last FRAME_DRAWN"
        );
        advance(6);
        bed.settle();
        assert!(
            drawn_serials(&bed, &client_events(&bed, w)).is_empty(),
            "16 ms"
        );
        advance(1);
        bed.settle();
        assert_eq!(
            drawn_serials(&bed, &client_events(&bed, w)),
            [4],
            "one refresh interval after the last, not six"
        );
        assert_eq!(bed.state.commit_timeout_ms(), None, "nothing more due");
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    #[test]
    fn frames_queued_inside_one_wait_go_newest_first() {
        // ux_s8small 5: mutter prepends each queued frame (g_list_prepend,
        // meta-sync-counter.c:491) and finish_incomplete walks the list from
        // its head (544-567), so two even values inside one six-interval
        // wait get their FRAME_DRAWN newest first, each followed by its
        // zeroed FRAME_TIMINGS
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, c) = unmapped_or_sync_window(&bed, (-99, -99, 1, 1), 2);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(drawn_serials(&bed, &client_events(&bed, w)), [2]);
        advance(10);
        for v in [3, 4, 5, 6] {
            set_counter(&bed, c, v);
        }
        bed.settle();
        assert!(drawn_serials(&bed, &client_events(&bed, w)).is_empty());
        advance(91);
        bed.settle();
        let ev = client_events(&bed, w);
        assert_eq!(drawn_serials(&bed, &ev), [6, 4], "newest first: {ev:?}");
        assert_eq!(
            frame_msgs(&bed, &ev, true),
            [[6, 0, 0, 0, 2000], [4, 0, 0, 0, 2000]]
        );
        let (drawn, timings) = (
            bed.atom(b"_NET_WM_FRAME_DRAWN"),
            bed.atom(b"_NET_WM_FRAME_TIMINGS"),
        );
        let order: Vec<(u32, u32)> = ev
            .iter()
            .filter_map(|e| match e {
                ClientEv::Msg(t, d) if *t == drawn || *t == timings => Some((*t, d[0])),
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            [(drawn, 6), (timings, 6), (drawn, 4), (timings, 4)],
            "each FRAME_DRAWN with its FRAME_TIMINGS, as finish_incomplete"
        );
    }

    #[test]
    fn a_grab_confined_to_an_unshown_window_keeps_its_counter_property_followed() {
        // ux_s8small 4: a core grab confined to a window the bridge does not
        // show made watch_confine set the bridge's selection on it to
        // StructureNotify alone, dropping the PropertyChange that
        // unshown_track added: a later _NET_WM_SYNC_REQUEST_COUNTER change
        // was no longer read. The selections are ORed now
        let mut bed = bed!(true, []);
        let (w, c) = unmapped_or_sync_window(&bed, (-99, -99, 1, 1), 0);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(bed.state.unshown[&w].frame_sync.counter(), Some(c));
        let mask = |bed: &Bed| {
            bed.state
                .x
                .get_window_attributes(w)
                .unwrap()
                .reply()
                .unwrap()
                .your_event_mask
        };
        assert!(
            mask(&bed).contains(EventMask::PROPERTY_CHANGE),
            "unshown_track's"
        );
        let client = bed.state.client_of(w);
        bed.state.confine_grab_fact(&crate::xvfb::wmfacts::Fact {
            client,
            time: 1,
            what: crate::xvfb::wmfacts::What::GrabPointer {
                window: w,
                owner_events: false,
                event_mask: 0,
                pointer_mode: 1,
                keyboard_mode: 1,
                confine_to: w,
                cursor: 0,
                grab_time: 1,
                status: 0,
            },
        });
        bed.settle();
        let m = mask(&bed);
        assert!(
            m.contains(EventMask::STRUCTURE_NOTIFY) && m.contains(EventMask::PROPERTY_CHANGE),
            "the confine window's watch and the counter's: {m:?}"
        );
        // the client's counter property changes: the new counter is followed
        let paced = new_counters(&bed, w);
        bed.settle();
        assert_eq!(
            bed.state.unshown[&w].frame_sync.counter(),
            Some(paced),
            "the counter property re-read"
        );
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    #[test]
    fn a_window_at_mutters_own_offscreen_spot_gets_no_frame_messages() {
        // mutter never manages an override-redirect 1x1 at -100,-100 (its
        // own offscreen windows, `is_our_xwindow`): no frame messages there,
        // where GTK 3's at -99,-99 gets them
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        // (one window at a time: `client_events` takes the client's events)
        for (at, frames) in [((-100, -100), vec![]), ((-99, -99), vec![2, 4])] {
            let (w, c) = unmapped_or_sync_window(&bed, (at.0, at.1, 1, 1), 2);
            bed.client.map_window(w).unwrap();
            bed.settle();
            advance(200);
            set_counter(&bed, c, 4);
            bed.settle();
            advance(200);
            bed.settle();
            assert_eq!(bed.state.unshown.contains_key(&w), !frames.is_empty());
            assert_eq!(
                drawn_serials(&bed, &client_events(&bed, w)),
                frames,
                "{at:?}"
            );
        }
    }

    #[test]
    fn a_popup_moved_onto_the_screen_has_one_counter_model() {
        // mapped off the screen (not shown, its counter followed there), then
        // moved onto a window of its client: shown, and from then on its
        // frames go by the shown window's commits alone, once each (the
        // unshown model's alarm went with it)
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let parent = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(parent);
        let (w, c) = unmapped_or_sync_window(&bed, (700, 60, 100, 60), 2);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(
            bed.state.unshown.contains_key(&w),
            "followed off the screen"
        );
        assert_eq!(drawn_serials(&bed, &client_events(&bed, w)), [2]);
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().x(200).y(60))
            .unwrap();
        bed.settle();
        assert_eq!(bed.parent_of(w), Some(parent), "a popup of it now");
        assert!(!bed.state.unshown.contains_key(&w));
        bed.painted(w);
        bed.settle();
        client_events(&bed, w);
        advance(200);
        set_counter(&bed, c, 3);
        set_counter(&bed, c, 4);
        bed.damaged(w);
        bed.settle();
        advance(200);
        bed.settle();
        assert_eq!(
            drawn_serials(&bed, &client_events(&bed, w)),
            [4],
            "one FRAME_DRAWN for its frame"
        );
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn an_unshown_windows_new_counter_is_followed() {
        // the counter property of a window the bridge does not show changes
        // (mutter's set_counter): the new counter's frames are answered, the
        // old counter's no longer
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (w, old) = unmapped_or_sync_window(&bed, (-99, -99, 1, 1), 2);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(drawn_serials(&bed, &client_events(&bed, w)), [2]);
        let new = new_counters(&bed, w);
        bed.settle();
        advance(200);
        set_counter(&bed, new, 1);
        set_counter(&bed, new, 2);
        set_counter(&bed, old, 4);
        bed.settle();
        advance(200);
        bed.settle();
        assert_eq!(drawn_serials(&bed, &client_events(&bed, w)), [2]);
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    #[test]
    fn a_popup_the_desktop_dismissed_gets_frame_messages_while_its_x_window_is_up() {
        // the compositor dismisses a shown popup (xdg_popup.popup_done) whose
        // X window stays mapped: on GNOME's own Xwayland it is a managed,
        // painted window all along, so its frames are answered still
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let parent = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(parent);
        let (w, c) = unmapped_or_sync_window(&bed, (200, 60, 100, 60), 2);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(bed.parent_of(w), Some(parent));
        client_events(&bed, w);
        // (as the fake mutter's popup_done would come)
        bed.state.popup_done.push(w);
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "dismissed");
        assert!(bed.state.unshown.contains_key(&w));
        advance(200);
        client_events(&bed, w);
        set_counter(&bed, c, 3);
        set_counter(&bed, c, 4);
        bed.settle();
        assert_eq!(
            drawn_serials(&bed, &client_events(&bed, w)),
            [4],
            "on the screen: at the paint pace (at once, 200 ms after the last)"
        );
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_input_false_window_with_take_focus_takes_input() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "map-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 0, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        let take_focus = bed.atom(b"WM_TAKE_FOCUS");
        let protocols = bed.atom(b"WM_PROTOCOLS");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                protocols,
                AtomEnum::ATOM,
                &[take_focus],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: Some(false),
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }),
            "WM_TAKE_FOCUS: the window takes input"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_input_false_window_with_no_focus_is_told_it_never_takes_the_keyboard() {
        use crate::xvfb::winsync::Request;

        // E14: SetNoFocus before the first frame, so a click never gives it the keyboard
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["no-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_wm_hints_input(&bed, w, false);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetNoFocus { xid: w, on: true }],
            "WM_HINTS input false without WM_TAKE_FOCUS is no-focus"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_input_false_window_with_take_focus_is_not_told_no_focus() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["no-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_wm_hints_input(&bed, w, false);
        let take_focus = bed.atom(b"WM_TAKE_FOCUS");
        let protocols = bed.atom(b"WM_PROTOCOLS");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                protocols,
                AtomEnum::ATOM,
                &[take_focus],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .all(|r| !matches!(r, Request::SetNoFocus { .. })),
            "WM_TAKE_FOCUS: the window takes input"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_override_redirect_toplevel_is_told_it_never_takes_the_keyboard() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &[
                "initial-position",
                "move-resize",
                "initial-state",
                "window-type",
                "skip-taskbar",
                "map-focus",
                "stick",
                "no-focus",
            ],
        );
        bed.state.announce_wm().unwrap();
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetNoFocus { xid: w, on: true }),
            "an override-redirect toplevel is never focused"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_shown_no_focus_window_whose_input_turns_on_is_told_it_takes_the_keyboard() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["no-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_wm_hints_input(&bed, w, false);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetNoFocus { xid: w, on: true }]
        );
        bed.state.sync.as_mut().unwrap().sent.clear();
        set_wm_hints_input(&bed, w, true);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetNoFocus { xid: w, on: false }],
            "WM_HINTS input true after map: the window takes the keyboard again"
        );
        // a WM_HINTS change that leaves the input bit alone (an urgency toggle) tells nothing
        bed.state.sync.as_mut().unwrap().sent.clear();
        set_wm_hints_input(&bed, w, true);
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [],
            "an unchanged no-focus value is not sent again"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_no_focus_feature_an_input_false_window_is_not_told() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "map-focus"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_wm_hints_input(&bed, w, false);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(
            bed.state
                .sync
                .as_ref()
                .unwrap()
                .sent
                .iter()
                .all(|r| !matches!(r, Request::SetNoFocus { .. })),
            "an old extension gets no SetNoFocus"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_map_focus_feature_no_user_time_or_input_key_is_sent() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state"]);
        bed.state.announce_wm().unwrap();
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        set_user_time(&bed, w, 0);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &[1, 0, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent.last(),
            Some(&Request::SetInitialState {
                xid: w,
                workspace: None,
                above: false,
                attention: false,
                type_: 0,
                skip_taskbar: None,
                user_time: None,
                no_input: None,
                restore_rect: None,
                minimized: None,
                maximize_axes: None,
            }),
            "an old extension gets neither map-focus key"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_no_such_window_failure_retells_the_state_once_per_burst() {
        use crate::xvfb::winsync::{Event, Request};

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["above", "demands-attention", "initial-state"]);
        bed.state.announce_wm().unwrap();
        let above = bed.atom(b"_NET_WM_STATE_ABOVE");
        let w = bed.window((20, 20, 200, 150), false, &[above]);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        let failed = || Event::Failed {
            xid: w,
            method: "SetAbove",
            error: "org.xwlbridge.Windows1.Error.NoSuchWindow: no window".into(),
            answered: true,
        };
        bed.state.sync_event(failed());
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::SetAbove { xid: w, on: true }],
            "the lost telling is told once more"
        );
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state.sync_event(failed());
        assert!(
            bed.state.sync.as_ref().unwrap().sent.is_empty(),
            "a second failure in the same burst does not loop"
        );
    }

    #[test]
    fn a_pager_close_request_sends_wm_delete_window() {
        // wmctrl -c: _NET_CLOSE_WINDOW is WM_DELETE_WINDOW when the client
        // takes it, as mutter's meta_window_delete
        let mut bed = bed!(false, []);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        let (protocols, delete) = (bed.atom(b"WM_PROTOCOLS"), bed.atom(b"WM_DELETE_WINDOW"));
        bed.client
            .change_property32(PropMode::REPLACE, w, protocols, AtomEnum::ATOM, &[delete])
            .unwrap();
        bed.settle();
        // drain the events of the map
        while bed.client.poll_for_event().unwrap().is_some() {}
        pager_request(
            &bed,
            b"_NET_CLOSE_WINDOW",
            w,
            [x11rb::CURRENT_TIME, 0, 0, 0, 0],
        );
        bed.settle();
        let mut got = None;
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            if let x11rb::protocol::Event::ClientMessage(e) = ev
                && e.type_ == protocols
            {
                got = Some(e.data.as_data32()[0]);
            }
        }
        assert_eq!(got, Some(delete), "the client got WM_DELETE_WINDOW");
    }

    #[test]
    fn a_pager_restack_request_changes_xs_stacking() {
        // _NET_RESTACK_WINDOW, as a pager sends it: without the extension X
        // does what was asked, and the stacking list follows
        let mut bed = bed!(false, []);
        bed.state.announce_wm().unwrap();
        let w1 = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let w2 = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        // put w1 above w2 (Above, sibling w2)
        pager_request(&bed, b"_NET_RESTACK_WINDOW", w1, [1, w2, 0, 0, 0]);
        bed.settle();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST_STACKING"), [w2, w1]);
        // and below it again (Below, sibling w2)
        pager_request(&bed, b"_NET_RESTACK_WINDOW", w1, [1, w2, 1, 0, 0]);
        bed.settle();
        assert_eq!(root_windows(&bed, b"_NET_CLIENT_LIST_STACKING"), [w1, w2]);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_client_lower_of_its_shown_window_is_sent_to_the_desktop() {
        use crate::xvfb::winsync::Request;

        // E4: XLowerWindow (ConfigureWindow Below without a sibling) of a
        // window the desktop has above another is a lower request.
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        bed.state.announce_wm().unwrap();
        let b = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let a = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        sync_features(&mut bed, &["restack"]);
        // the desktop's order, bottom to top: a is on top of b
        bed.state.sync.as_mut().unwrap().order = vec![b, a];
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.client
            .configure_window(a, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW))
            .unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::Lower { xid: a }]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_client_raise_of_its_shown_window_is_a_raise_if_by_gnomes_rule() {
        use crate::xvfb::winsync::Request;

        // E4: the app holds the keyboard, so A1 decides RaiseOnly; with
        // `restack` the bridge sends RaiseIf with the user time translated
        // through the last input's paired clocks.
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        bed.state.announce_wm().unwrap();
        let a = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let b = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        sync_features(&mut bed, &["restack"]);
        // the desktop's order, bottom to top: b is on top of a
        bed.state.sync.as_mut().unwrap().order = vec![a, b];
        let client = bed.state.windows[&a].client;
        set_user_time(&bed, a, 5_000);
        focus_keyboard(&mut bed, a, 700);
        bed.state.last_input = Some(crate::xvfb::activation::Input {
            app: client,
            c_ms: 10_000,
            x_ms: 5_000,
        });
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.client
            .configure_window(a, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::RaiseIf {
                xid: a,
                timestamp: 10_000,
            }]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_client_raise_without_the_restack_feature_keeps_todays_request() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        bed.state.announce_wm().unwrap();
        let a = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let b = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        sync_features(&mut bed, &["raise"]);
        bed.state.sync.as_mut().unwrap().order = vec![a, b];
        let client = bed.state.windows[&a].client;
        focus_keyboard(&mut bed, a, 700);
        bed.state.last_input = Some(crate::xvfb::activation::Input {
            app: client,
            c_ms: 10_000,
            x_ms: 5_000,
        });
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.client
            .configure_window(a, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .unwrap();
        bed.settle();
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::Raise { xid: a }]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_sibling_relative_restack_in_the_middle_sends_nothing() {
        use crate::xvfb::winsync::Request;

        // E4: A above sibling B is still below C, which the desktop has
        // above A: the restack stays X-internal.
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        bed.state.announce_wm().unwrap();
        let a = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let b = bed.window((40, 40, 200, 150), false, &[]);
        bed.settle();
        let c = bed.window((60, 60, 200, 150), false, &[]);
        bed.settle();
        sync_features(&mut bed, &["restack"]);
        // the desktop's order, bottom to top: A, B, C
        bed.state.sync.as_mut().unwrap().order = vec![a, b, c];
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.client
            .configure_window(
                a,
                &ConfigureWindowAux::new()
                    .sibling(b)
                    .stack_mode(StackMode::ABOVE),
            )
            .unwrap();
        bed.settle();
        assert_eq!(bed.state.sync.as_ref().unwrap().sent, Vec::<Request>::new());
    }

    #[test]
    fn mutters_globals_put_every_surface_of_a_shown_window_above_the_floor() {
        // GNOME's Xwayland waits on every number below the floor: the registry's gtk_shell1 is all that tells the
        // bridge to keep its surfaces above them
        let mut bed = bed!(true, 1..SURFACE_ID_FLOOR);
        assert_eq!(bed.state.surfaces.floor(), SURFACE_ID_FLOOR);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        assert!(matches!(bed.state.windows[&w].role, Role::Toplevel(_)));
        let books = bed.mutter.books();
        assert!(!books.surfaces.is_empty());
        assert!(
            books.surfaces.iter().all(|n| *n >= SURFACE_ID_FLOOR),
            "{:?}",
            books.surfaces
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn without_mutters_globals_there_is_no_floor_and_the_fake_shows_why_it_is_needed() {
        // the same window on a compositor that is not mutter: numbered from the bottom; were this mutter with its
        // Xwayland waiting on those numbers, the window would end the connection (the fake can fail)
        let mut bed = bed!(false, 1..64);
        assert_eq!(bed.state.surfaces.floor(), 0);
        let _w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let books = bed.mutter.books();
        assert!(
            books.surfaces.iter().all(|n| *n < 64),
            "{:?}",
            books.surfaces
        );
        assert_eq!(books.errors.len(), 1, "{:?}", books.errors);
        assert!(books.errors[0].ends_with("already has a different role"));
    }

    /// An override-redirect window of the client, created but not yet mapped,
    /// for properties that must be there at map.
    fn unmapped_or_window(bed: &Bed, (x, y, w, h): (i16, i16, u16, u16)) -> Window {
        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
        id
    }

    /// A window of the client, created but not yet mapped, for properties
    /// that must be there at map.
    fn unmapped_window(bed: &Bed, (x, y, w, h): (i16, i16, u16, u16)) -> Window {
        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        id
    }

    const GTK_PROPS: [(&[u8], &[u8]); 6] = [
        (b"_GTK_APPLICATION_ID", b"org.example.Probe"),
        (b"_GTK_APP_MENU_OBJECT_PATH", b"/org/example/Probe/AppMenu"),
        (b"_GTK_MENUBAR_OBJECT_PATH", b"/org/example/Probe/Menubar"),
        (b"_GTK_WINDOW_OBJECT_PATH", b"/org/example/Probe/Window"),
        (b"_GTK_APPLICATION_OBJECT_PATH", b"/org/example/Probe"),
        (b"_GTK_UNIQUE_BUS_NAME", b":1.42"),
    ];

    #[test]
    fn a_gtk_applications_identity_reaches_the_compositor_once() {
        // A11: _GTK_APPLICATION_ID and its D-Bus paths go to GNOME Shell
        // through gtk_surface1.set_dbus_properties, as mutter reads them from
        // the X window on GNOME's own Xwayland
        let mut bed = bed!(true, []);
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        for (name, value) in GTK_PROPS {
            bed.set_property(w, name, value);
        }
        bed.client.map_window(w).unwrap();
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let books = bed.mutter.books();
        assert_eq!(books.gtk_gets.len(), 1, "{:?}", books.errors);
        assert_eq!(books.gtk_gets[0].1, surface);
        assert_eq!(books.gtk_dbus.len(), 1);
        assert_eq!(books.gtk_dbus[0].0, books.gtk_gets[0].0);
        assert_eq!(
            books.gtk_dbus[0].1,
            [
                Some("org.example.Probe".to_owned()),
                Some("/org/example/Probe/AppMenu".to_owned()),
                Some("/org/example/Probe/Menubar".to_owned()),
                Some("/org/example/Probe/Window".to_owned()),
                Some("/org/example/Probe".to_owned()),
                Some(":1.42".to_owned()),
            ]
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_window_without_a_gtk_identity_gets_no_gtk_surface() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w));
        let books = bed.mutter.books();
        assert!(books.gtk_gets.is_empty());
        assert!(books.gtk_dbus.is_empty());
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_gtk_identity_set_after_map_is_sent_and_only_a_change_again() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        assert!(bed.mutter.books().gtk_gets.is_empty());
        // the property is set after the map: the gtk_surface1 is made then
        bed.set_property(w, b"_GTK_APPLICATION_ID", b"org.example.Probe");
        bed.settle();
        assert_eq!(bed.mutter.books().gtk_gets.len(), 1);
        assert_eq!(bed.mutter.books().gtk_dbus.len(), 1);
        assert_eq!(
            bed.mutter.books().gtk_dbus[0].1[0].as_deref(),
            Some("org.example.Probe")
        );
        // the same value again: a PropertyNotify but nothing is sent
        bed.set_property(w, b"_GTK_APPLICATION_ID", b"org.example.Probe");
        bed.settle();
        assert_eq!(bed.mutter.books().gtk_dbus.len(), 1);
        // a change is sent again through the same gtk_surface1
        bed.set_property(w, b"_GTK_APPLICATION_ID", b"org.example.Other");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.gtk_gets.len(), 1);
        assert_eq!(books.gtk_dbus.len(), 2);
        assert_eq!(books.gtk_dbus[1].0, books.gtk_dbus[0].0);
        assert_eq!(books.gtk_dbus[1].1[0].as_deref(), Some("org.example.Other"));
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_gtk_surface_is_released_before_its_wl_surface_is_destroyed() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.set_property(w, b"_GTK_APPLICATION_ID", b"org.example.Probe");
        bed.settle();
        let (gtk, surface) = {
            let books = bed.mutter.books();
            assert_eq!(books.gtk_gets.len(), 1);
            books.gtk_gets[0]
        };
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w));
        let books = bed.mutter.books();
        assert_eq!(books.gtk_releases, [gtk]);
        let at = |n| books.destroys.iter().position(|d| *d == n);
        assert!(at(gtk).is_some(), "the gtk_surface1 was released");
        assert!(at(surface).is_some(), "the wl_surface was destroyed");
        assert!(at(gtk) < at(surface), "{:?}", books.destroys);
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn an_override_redirect_window_is_shown_only_on_a_window_of_its_client_it_touches() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(w);
        // apart from its client's only window (both on the screen): mutter would dismiss it at its first commit
        let far = bed.window((400, 300, 100, 60), true, &[]);
        bed.settle();
        assert!(
            !bed.state.windows.contains_key(&far),
            "a popup touching no window"
        );
        assert_eq!(bed.mutter.books().popups_made, 0);
        // over its right edge: a popup of it
        let near = bed.window((200, 60, 100, 60), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(near), Some(w));
        assert!(bed.popups_touch_their_parents());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// Every window-extension feature an override-redirect toplevel uses.
    #[cfg(feature = "gnome")]
    const OR_FEATURES: [&str; 7] = [
        "initial-position",
        "move-resize",
        "initial-state",
        "window-type",
        "skip-taskbar",
        "map-focus",
        "stick",
    ];

    #[cfg(feature = "gnome")]
    #[test]
    fn a_parentless_override_redirect_window_is_a_borderless_toplevel_at_its_position() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        // (the testbed's Xvfb screen is 640x480: a fully off-screen window is
        // a helper and is not shown, so this one is just inside its edge)
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        let s = bed.state.windows.get(&w).expect("shown");
        assert!(matches!(s.role, Role::Toplevel(_)), "not a popup");
        assert!(s.or_toplevel);
        assert_eq!(s.frame, crate::xvfb::decor::FrameGeom::NONE);
        assert_eq!(bed.mutter.books().popups_made, 0);
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialPosition {
                    xid: w,
                    x: 400,
                    y: 30,
                },
                Request::SetInitialState {
                    xid: w,
                    workspace: None,
                    above: true,
                    attention: false,
                    type_: 0,
                    skip_taskbar: Some(true),
                    user_time: None,
                    no_input: Some(true),
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
                Request::Stick { xid: w, on: true },
            ],
            "position, initial state and stick, in that order, before the first frame"
        );
        // the first frame is the window's own size, with no frame
        redirect(&bed, w);
        bed.painted(w);
        bed.settle();
        bed.state.paint(w);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let c = buffer_commit(&bed, surface);
        assert_eq!(c.buffer, Some((200, 100)), "first commit is 200x100");
        assert_eq!(c.destination, Some((200, 100)), "no frame margin");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_override_redirect_toplevel_inside_the_top_bar_is_placed_as_a_user_move() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        let mut features = OR_FEATURES.to_vec();
        features.push("or-unconstrained");
        sync_features(&mut bed, &features);
        bed.state.announce_wm().unwrap();
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        let s = bed.state.windows.get(&w).expect("shown");
        assert!(s.or_toplevel);
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [
                Request::SetInitialPositionUnconstrained {
                    xid: w,
                    x: 400,
                    y: 30,
                },
                Request::SetInitialState {
                    xid: w,
                    workspace: None,
                    above: true,
                    attention: false,
                    type_: 0,
                    skip_taskbar: Some(true),
                    user_time: None,
                    no_input: Some(true),
                    restore_rect: None,
                    minimized: None,
                    maximize_axes: None,
                },
                Request::Stick { xid: w, on: true },
            ],
            "the user-move position, before the first frame"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_notification_of_a_client_with_a_shown_window_is_a_toplevel_not_a_popup_of_it() {
        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(w);
        let n = unmapped_or_window(&bed, (20, 20, 100, 60));
        set_window_type(&bed, n, &[b"_NET_WM_WINDOW_TYPE_NOTIFICATION"]);
        bed.client.map_window(n).unwrap();
        bed.settle();
        let s = bed.state.windows.get(&n).expect("shown");
        assert!(matches!(s.role, Role::Toplevel(_)), "not a popup of {w:#x}");
        assert!(s.or_toplevel);
        assert_eq!(bed.mutter.books().popups_made, 0);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_untyped_override_redirect_menu_on_a_shown_window_is_still_a_popup() {
        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(w);
        let menu = bed.window((200, 60, 100, 60), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        assert!(matches!(bed.state.windows[&menu].role, Role::Popup { .. }));
        assert!(!bed.state.windows[&menu].or_toplevel);
        assert_eq!(bed.mutter.books().popups_made, 1);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_override_redirect_toplevel_moves_with_x_and_ignores_the_same_report_back() {
        use crate::xvfb::winsync::{Rect, Request};

        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        // the desktop showed it where it was asked
        bed.state
            .desktop_geometry(w, Rect::new(400, 30, 200, 100), 0, 1);
        bed.settle();
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().x(700).y(40))
            .unwrap();
        bed.settle();
        let moves: Vec<Request> = bed
            .state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter(|r| matches!(r, Request::MoveResize { .. }))
            .cloned()
            .collect();
        assert_eq!(
            moves,
            [Request::MoveResize {
                xid: w,
                rect: Rect::new(700, 40, 200, 100),
                flags: crate::xvfb::winsync::mr::USER,
            }]
        );
        // its reply, then the desktop reporting the position it already has
        let sync = bed.state.sync.as_mut().unwrap();
        sync.geo.applied(
            w,
            Rect::new(700, 40, 200, 100),
            Rect::new(700, 40, 200, 100),
            Some(2),
        );
        bed.state.sync.as_mut().unwrap().sent.clear();
        bed.state
            .desktop_geometry(w, Rect::new(700, 40, 200, 100), 0, 3);
        bed.settle();
        assert!(
            bed.state.sync.as_ref().unwrap().sent.is_empty(),
            "the desktop's own position is no move: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
        // the desktop reports a position of its own (mutter's constraint):
        // X stays at the client's position, and the report is recorded
        bed.state
            .desktop_geometry(w, Rect::new(700, 50, 200, 100), 0, 4);
        bed.settle();
        assert!(
            bed.state.sync.as_ref().unwrap().sent.is_empty(),
            "the desktop never moves X: {:?}",
            bed.state.sync.as_ref().unwrap().sent
        );
        assert_eq!(
            bed.state.sync.as_ref().unwrap().geo.desk(w),
            Some(Rect::new(700, 50, 200, 100))
        );
        let g = bed.client.get_geometry(w).unwrap().reply().unwrap();
        assert_eq!((g.x, g.y), (700, 40), "X keeps the client's position");
        // the client moves it again: exactly one MoveResize (past the
        // per-frame pacing of a window that is not painting)
        std::thread::sleep(std::time::Duration::from_millis(20));
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().x(710).y(40))
            .unwrap();
        bed.settle();
        let moves: Vec<Request> = bed
            .state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter(|r| matches!(r, Request::MoveResize { .. }))
            .cloned()
            .collect();
        assert_eq!(
            moves,
            [Request::MoveResize {
                xid: w,
                rect: Rect::new(710, 40, 200, 100),
                flags: crate::xvfb::winsync::mr::USER,
            }]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_initial_position_an_override_redirect_toplevel_is_not_shown() {
        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(
            &mut bed,
            &[
                "move-resize",
                "initial-state",
                "window-type",
                "skip-taskbar",
                "map-focus",
                "stick",
            ],
        );
        bed.state.announce_wm().unwrap();
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "not shown, as before");
        assert_eq!(bed.mutter.books().popups_made, 0);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn unmapping_an_override_redirect_toplevel_destroys_it() {
        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        let w = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w));
        assert!(
            bed.mutter.books().destroys.contains(&surface),
            "the toplevel's wl_surface was destroyed"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn keyboard_entering_an_override_redirect_toplevel_leaves_the_x_focus_alone() {
        let mut bed = bed!(true, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &OR_FEATURES);
        bed.state.announce_wm().unwrap();
        let a = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(a);
        let b = bed.window((400, 30, 200, 100), true, &[]);
        bed.settle();
        assert!(bed.state.windows[&b].or_toplevel);
        bed.client
            .change_window_attributes(
                a,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS),
            )
            .unwrap();
        bed.state.focus_x(a);
        focus_keyboard(&mut bed, a, 700);
        bed.state.set_active(Some(a));
        bed.settle();
        assert_eq!(
            root_windows(&bed, b"_NET_ACTIVE_WINDOW"),
            [a],
            "A is the active window before the enter"
        );

        // mutter gives the override-redirect toplevel the keyboard (it never
        // focuses one on its own Xwayland): wl_keyboard.enter on B
        let sb = bed.state.windows[&b].surface.id().protocol_id();
        let keyboard = bed
            .state
            .keyboard
            .as_ref()
            .expect("the bridge has a keyboard")
            .id()
            .protocol_id();
        let mut args = 701u32.to_ne_bytes().to_vec();
        args.extend_from_slice(&sb.to_ne_bytes());
        args.extend_from_slice(&0u32.to_ne_bytes());
        bed.mutter.send_event(keyboard, 1, &args);
        bed.settle();
        assert_eq!(
            bed.state.keyboard_on,
            Some(b),
            "the keyboard bookkeeping moved"
        );
        assert_eq!(bed.state.x_focus, Some(a), "no X focus on the OR window");
        assert_eq!(
            root_windows(&bed, b"_NET_ACTIVE_WINDOW"),
            [a],
            "_NET_ACTIVE_WINDOW did not move"
        );

        // a key now reaches the window that already had the X focus
        bed.state.key(30, true);
        let press = wait_for_event(&bed.client, 1000, |ev| {
            matches!(ev, x11rb::protocol::Event::KeyPress(_))
        })
        .expect("the key is delivered");
        assert!(
            matches!(press, x11rb::protocol::Event::KeyPress(e) if e.event == a),
            "{press:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn keyboard_entering_a_no_focus_window_leaves_the_x_focus_alone() {
        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["no-focus"]);
        bed.state.announce_wm().unwrap();
        let a = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        bed.painted(a);
        let b = unmapped_window(&bed, (400, 30, 200, 100));
        set_wm_hints_input(&bed, b, false);
        bed.client.map_window(b).unwrap();
        bed.settle();
        assert!(!bed.state.windows[&b].or_toplevel);
        assert!(bed.state.no_focus_window(b));
        bed.client
            .change_window_attributes(
                a,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS),
            )
            .unwrap();
        bed.state.focus_x(a);
        focus_keyboard(&mut bed, a, 700);
        bed.state.set_active(Some(a));
        bed.settle();
        assert_eq!(
            root_windows(&bed, b"_NET_ACTIVE_WINDOW"),
            [a],
            "A is the active window before the enter"
        );

        let sb = bed.state.windows[&b].surface.id().protocol_id();
        let keyboard = bed
            .state
            .keyboard
            .as_ref()
            .expect("the bridge has a keyboard")
            .id()
            .protocol_id();
        let mut args = 701u32.to_ne_bytes().to_vec();
        args.extend_from_slice(&sb.to_ne_bytes());
        args.extend_from_slice(&0u32.to_ne_bytes());
        bed.mutter.send_event(keyboard, 1, &args);
        bed.settle();
        assert_eq!(
            bed.state.keyboard_on,
            Some(b),
            "the keyboard bookkeeping moved"
        );
        assert_eq!(
            bed.state.x_focus,
            Some(a),
            "no X focus on the no-focus window"
        );
        assert_eq!(
            root_windows(&bed, b"_NET_ACTIVE_WINDOW"),
            [a],
            "_NET_ACTIVE_WINDOW did not move"
        );
    }

    #[test]
    fn a_window_with_a_menu_and_a_submenu_goes_before_they_come_back() {
        let mut bed = bed!(true, []);
        // two windows of one client in the same place, and a menu on the first with a submenu on the menu
        let w = bed.window((20, 20, 300, 200), false, &[]);
        let w2 = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(w);
        bed.painted(w2);
        let menu = bed.window((100, 60, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        bed.painted(menu);
        let sub = bed.window((190, 80, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(sub), Some(menu));
        // the first window goes: the menus go first, and come back only once it is gone (shown again while it
        // was still up, the submenu would be put on it, and its destruction would leave a popup under it)
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        assert_eq!(bed.parent_of(menu), Some(w2));
        assert_ne!(bed.parent_of(sub), Some(w));
        assert!(bed.popups_touch_their_parents());
    }

    /// Every `_NET_WM_STATE` the bridge wrote on `w` after the log line that has `after`, in `lines` (`-verbose`).
    fn writes_after(lines: &[(u8, String)], w: Window, after: &str) -> Vec<String> {
        let tag = format!("{w:#x}'s _NET_WM_STATE: [");
        lines
            .iter()
            .map(|(_, l)| l.as_str())
            .skip_while(|l| !l.contains(after))
            .filter(|l| l.contains(&tag))
            .map(|l| {
                l[l.find(&tag).unwrap() + tag.len()..]
                    .trim_end_matches(']')
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn a_fullscreen_request_right_after_the_map_is_never_undone_in_the_property() {
        // S3 review 2 S-A: a window maximised before its map whose client asks for fullscreen right after the map,
        // in the same flush; the fake mutter answers as mutter does: the at-map maximise at the first commit, then
        // the request. On mutter FULLSCREEN never leaves the property once it is in
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (vert, horz, full) = (
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
            bed.atom(b"_NET_WM_STATE_FULLSCREEN"),
        );
        let (w, lines) = crate::logcap::capture(|| {
            let w = bed.window((20, 20, 220, 140), false, &[vert, horz]);
            bed.ask_state(w, 1, full, 0);
            bed.settle();
            w
        });
        let writes = writes_after(&lines, w, &format!("{w:#x} asks for fullscreen true"));
        assert!(!writes.is_empty(), "{lines:?}");
        assert!(
            writes.iter().all(|v| v.contains("FULLSCREEN")),
            "every write after the request: {writes:?}"
        );
        assert_eq!(
            writes.last().unwrap(),
            "MAXIMIZED_HORZ MAXIMIZED_VERT FULLSCREEN"
        );
        assert!(
            bed.state.windows[&w].fullscreen_due.is_empty(),
            "read by now"
        );

        // the run-time case: a normal window asks for a maximise and a fullscreen back to back
        let (w, lines) = crate::logcap::capture(|| {
            let w = bed.window((40, 40, 220, 140), false, &[]);
            bed.settle();
            bed.ask_state(w, 1, vert, horz);
            bed.ask_state(w, 1, full, 0);
            bed.settle();
            w
        });
        let writes = writes_after(&lines, w, &format!("{w:#x} asks for fullscreen true"));
        assert!(
            writes.iter().all(|v| v.contains("FULLSCREEN")),
            "every write after the request: {writes:?}"
        );
        assert_eq!(
            writes.last().unwrap(),
            "MAXIMIZED_HORZ MAXIMIZED_VERT FULLSCREEN"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_new_windows_first_commit_waits_for_its_first_damage() {
        // ux/commit-hold: a new window used to commit its black, not yet
        // drawn pixmap; its first commit waits for damage since the map, or
        // for the 250 ms bound.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let w = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w,
                bed.root,
                20,
                20,
                220,
                140,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        // CreateNotify (and its DAMAGE) first, then the agent's redirect,
        // then the map: the redirect must not look like the first draw
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        redirect(&bed, w);
        bed.client.map_window(w).unwrap();
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        assert!(
            !bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == surface && c.buffer.is_some()),
            "a first frame before the client drew"
        );
        advance(249);
        bed.settle();
        assert!(
            !bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == surface && c.buffer.is_some()),
            "no first frame before the 250 ms bound"
        );
        advance(1);
        bed.settle();
        assert!(
            bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == surface && c.buffer.is_some()),
            "the first frame is due at the bound even without a damage"
        );
        // a second new window: its first damage lets the first frame go at once
        let w2 = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w2,
                bed.root,
                260,
                20,
                220,
                140,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        redirect(&bed, w2);
        bed.client.map_window(w2).unwrap();
        bed.settle();
        let surface2 = bed.state.windows[&w2].surface.id().protocol_id();
        assert!(
            !bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == surface2 && c.buffer.is_some()),
            "no first frame before the damage"
        );
        bed.damaged(w2);
        bed.settle();
        assert!(
            bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == surface2 && c.buffer.is_some()),
            "the client drew: the first frame goes"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_draw_before_a_new_windows_map_releases_its_first_commit() {
        // ux/commit-hold: the DAMAGE made at CreateNotify sees a client's
        // draw before the map; that draw is the first frame, and the first
        // commit must not wait 250 ms for another one.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let w = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w,
                bed.root,
                20,
                20,
                220,
                140,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        let object = bed.state.adopted_damage[&w].object;
        let drawn = x11rb::protocol::damage::NotifyEvent {
            response_type: 0,
            level: x11rb::protocol::damage::ReportLevel::NON_EMPTY,
            sequence: 0,
            drawable: w,
            damage: object,
            timestamp: 0,
            area: x11rb::protocol::xproto::Rectangle::default(),
            geometry: x11rb::protocol::xproto::Rectangle {
                x: 0,
                y: 0,
                width: 220,
                height: 140,
            },
        };
        bed.state
            .x_event(x11rb::protocol::Event::DamageNotify(drawn), 0, &bed.qh);
        assert!(bed.state.adopted_damage[&w].drawn, "the early draw");
        redirect(&bed, w);
        bed.client.map_window(w).unwrap();
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        assert!(
            bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == surface && c.buffer.is_some()),
            "the first frame waited after the client had already drawn"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn no_content_commit_on_a_configure_notify_without_damage_since() {
        // ux/commit-hold: X's ConfigureNotify alone painted the pixmap's new,
        // still black area. The commit waits for a damage after it.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let w = bed.window((20, 20, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let before = bed
            .mutter
            .books()
            .commits
            .iter()
            .filter(|c| c.surface == surface && c.buffer.is_some())
            .count();
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().width(400).height(300))
            .unwrap();
        bed.settle();
        assert_eq!(
            bed.mutter
                .books()
                .commits
                .iter()
                .filter(|c| c.surface == surface && c.buffer.is_some())
                .count(),
            before,
            "a content commit on the ConfigureNotify alone"
        );
        bed.damaged(w);
        bed.settle();
        let last = bed
            .mutter
            .books()
            .commits
            .iter()
            .rev()
            .find(|c| c.surface == surface && c.buffer.is_some())
            .cloned()
            .expect("the commit after the damage");
        assert_eq!(last.buffer, Some((400, 300)), "the drawn new size");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_resize_hold_ends_at_a_hundred_milliseconds_and_commits() {
        // ux/commit-hold: the bounded wait. A client that never draws gets
        // its frame 100 ms after the configure, not never and not later.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let w = bed.window((20, 20, 220, 140), false, &[]);
        redirect(&bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let before = bed
            .mutter
            .books()
            .commits
            .iter()
            .filter(|c| c.surface == surface && c.buffer.is_some())
            .count();
        bed.client
            .configure_window(w, &ConfigureWindowAux::new().width(400).height(300))
            .unwrap();
        bed.settle();
        advance(99);
        bed.settle();
        assert_eq!(
            bed.mutter
                .books()
                .commits
                .iter()
                .filter(|c| c.surface == surface && c.buffer.is_some())
                .count(),
            before,
            "a commit before the 100 ms bound"
        );
        advance(1);
        bed.settle();
        let last = bed
            .mutter
            .books()
            .commits
            .iter()
            .rev()
            .find(|c| c.surface == surface && c.buffer.is_some())
            .cloned()
            .expect("the commit at the bound");
        assert_eq!(last.buffer, Some((400, 300)), "what there is at the bound");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_state_configure_never_commits_the_old_size_in_the_new_frame() {
        // ux/commit-hold defect 1: a maximise switched the frame while
        // width/height were still the old X size. That commit's rectangle was
        // neither the old framed surface nor the new content.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        let w = shown_framed(&mut bed);
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let old = {
            let s = &bed.state.windows[&w];
            let (sw, sh) = bed.state.surface_x(s.frame, (s.width, s.height));
            (i32::from(sw), i32::from(sh))
        };
        let new = (1280, 688);
        let states = TopStates {
            maximized: true,
            ..TopStates::default()
        };
        let c = Configured {
            window: w,
            size: new,
            states,
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        bed.state.configure_states(w, states, false, &bed.qh);
        let before = bed
            .mutter
            .books()
            .commits
            .iter()
            .filter(|c| c.surface == surface && c.buffer.is_some())
            .count();
        // X has not answered the configure yet: no commit, the old content in
        // the new frame would be neither rectangle
        bed.state.paint(w);
        // the fake mutter reads the commit (if any) now, as the real one
        bed.queue.roundtrip(&mut bed.state).unwrap();
        assert_eq!(
            bed.mutter
                .books()
                .commits
                .iter()
                .filter(|c| c.surface == surface && c.buffer.is_some())
                .count(),
            before,
            "the old X size was committed in the maximised frame"
        );
        // X does the resize, then the client draws and the new frame commits
        bed.settle();
        bed.damaged(w);
        bed.settle();
        let last = bed
            .mutter
            .books()
            .commits
            .iter()
            .rev()
            .find(|c| c.surface == surface && c.buffer.is_some())
            .cloned()
            .expect("the maximised frame");
        assert_eq!(last.buffer, Some(new), "the maximised content");
        assert_ne!(last.buffer, Some(old));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_user_resize_gives_the_x_window_the_snapped_size_until_the_resize_ends() {
        // S7: xterm/urxvt cells and mpv's aspect are WM_NORMAL_HINTS; while
        // the toplevel is in xdg's `resizing` state the bridge may (and does)
        // give X a smaller size, and the final configure of the resize keeps
        // it. Outside a resize a client's own size is not constrained.
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 220, 140), false, &[]);
        bed.settle();
        bed.painted(w);
        bed.settle();
        // PResizeInc|PBaseSize: a 10x17 cell from base 4x8
        let mut hints = [0u32; 18];
        hints[0] = (1 << 6) | (1 << 8);
        (hints[9], hints[10], hints[15], hints[16]) = (10, 17, 4, 8);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            )
            .unwrap();
        bed.client.sync().unwrap();
        let resizing = TopStates {
            resizing: true,
            ..TopStates::default()
        };
        let c = Configured {
            window: w,
            size: (225, 350),
            states: resizing,
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        assert_eq!(
            bed.state.windows[&w].x_size(),
            (224, 348),
            "the resize is snapped down to whole cells"
        );
        bed.state.configure_states(w, resizing, false, &bed.qh);
        assert!(bed.state.windows[&w].resizing, "the resize is under way");
        // the drag ends: the last configure no longer says resizing, but its
        // size is still the compositor's last request and is snapped too
        let ended = TopStates::default();
        let c = Configured {
            window: w,
            size: (225, 350),
            states: ended,
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        assert_eq!(bed.state.windows[&w].x_size(), (224, 348));
        bed.state.configure_states(w, ended, false, &bed.qh);
        assert!(!bed.state.windows[&w].resizing);
        // after the resize a size the client sets itself is not snapped
        let c = Configured {
            window: w,
            size: (333, 201),
            states: ended,
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        assert_eq!(bed.state.windows[&w].x_size(), (333, 201));
    }

    #[test]
    fn a_top_levels_damage_object_exists_from_its_create_notify() {
        // ux/commit-hold defect 3: the DAMAGE was made only at show, so a
        // draw between CreateNotify and MapNotify was missed.
        let mut bed = bed!(true, []);
        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                220,
                140,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        assert!(
            bed.state.adopted_damage.contains_key(&id),
            "no DAMAGE object at CreateNotify"
        );
        bed.client.destroy_window(id).unwrap();
        bed.settle();
        assert!(
            !bed.state.adopted_damage.contains_key(&id),
            "the DAMAGE of a window destroyed before it was shown was not freed"
        );
    }

    #[test]
    fn an_input_only_top_level_gets_no_damage_object_and_no_x_error() {
        // DAMAGE Create on an InputOnly window is a BadMatch: such a window
        // never draws or is shown, so it is watched without an error reaching
        // the event loop.
        let mut bed = bed!(true, []);
        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                220,
                140,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.map_window(id).unwrap();
        bed.settle();
        assert!(
            !bed.state.windows.contains_key(&id),
            "an InputOnly window is never shown"
        );
        assert_eq!(
            bed.state.x_errors,
            Vec::<String>::new(),
            "an X error reached the event loop"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_popup_its_window_shrinks_away_from_goes_before_the_next_commit() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(w);
        // over the window's right part
        let menu = bed.window((300, 60, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        // the window shrinks to 150 px: the menu touches none of it now, and mutter would dismiss it at the
        // window's next commit; with no other window of its client to go on, it is not shown
        bed.resize(w, 150, 200);
        bed.settle();
        assert!(bed.popups_touch_their_parents());
        assert!(!bed.state.windows.contains_key(&menu));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_suspended_toplevel_holds_its_damage_and_copies_it_once_on_release() {
        use x11rb::protocol::xproto::CreateGCAux;
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = shown_plain(&mut bed, 200, 150);
        let (toplevel, xdg) = {
            let s = &bed.state.windows[&w];
            let Role::Toplevel(t) = &s.role else {
                panic!("not a toplevel");
            };
            (t.id().protocol_id(), s.xdg_surface.id().protocol_id())
        };
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x0000ff))
            .unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        warm_both(&mut bed, w);
        // the compositor says it is not visible: damage is held, nothing goes out
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[9]);
        bed.settle();
        assert!(bed.state.windows[&w].suspended);
        let frames = bed.state.windows[&w].frames;
        let commits = bed.mutter.books().commits.len();
        let images = bed.state.paint_stats.image_requests;
        let bytes = bed.state.paint_stats.image_bytes;
        fill_rects(&bed, w, gc, &[(10, 10, 5, 5)]);
        bed.settle();
        fill_rects(&bed, w, gc, &[(100, 100, 5, 5)]);
        bed.settle();
        assert_eq!(
            bed.state.windows[&w].frames, frames,
            "a suspended window commits no frame"
        );
        assert_eq!(
            bed.mutter.books().commits.len(),
            commits,
            "a suspended window commits nothing"
        );
        assert_eq!(
            bed.state.paint_stats.image_requests, images,
            "a suspended window copies no X pixels"
        );
        assert_eq!(
            bed.state.windows[&w].suspended_damage, 2,
            "each damage event is counted while held"
        );
        // a configure without `suspended`: the accumulated damage is copied
        // once into one frame, so the first visible picture is current
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[]);
        bed.settle();
        assert!(!bed.state.windows[&w].suspended);
        assert_eq!(
            bed.state.windows[&w].frames,
            frames + 1,
            "the release commits exactly one frame"
        );
        assert_eq!(bed.mutter.books().commits.len(), commits + 1);
        assert_eq!(
            bed.state.paint_stats.image_requests,
            images + 2,
            "both held rectangles are copied at once"
        );
        assert!(
            bed.state.paint_stats.image_bytes >= bytes + 50 * 4,
            "both held rectangles are in the copy, not only the last"
        );
        assert!(bed.state.windows[&w].damage_rects.is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_version_2_compositor_keeps_painting_a_suspended_configure() {
        use x11rb::protocol::xproto::CreateGCAux;
        let Some(mut bed) = Bed::with_wm_base_version(true, [], true, false, 2) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = shown_plain(&mut bed, 200, 150);
        let (toplevel, xdg) = {
            let s = &bed.state.windows[&w];
            let Role::Toplevel(t) = &s.role else {
                panic!("not a toplevel");
            };
            (t.id().protocol_id(), s.xdg_surface.id().protocol_id())
        };
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x00ff00))
            .unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[9]);
        bed.settle();
        assert!(!bed.state.windows[&w].suspended, "v2 has no suspended");
        let frames = bed.state.windows[&w].frames;
        fill_rects(&bed, w, gc, &[(30, 40, 7, 5)]);
        bed.settle();
        assert_eq!(
            bed.state.windows[&w].frames,
            frames + 1,
            "v2 keeps painting the window"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_suspended_windows_commit_hold_does_not_keep_the_loop_awake_and_works_again_after_unsuspend()
     {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let w = shown_plain(&mut bed, 200, 150);
        let (toplevel, xdg) = {
            let s = &bed.state.windows[&w];
            let Role::Toplevel(t) = &s.role else {
                panic!("not a toplevel");
            };
            (t.id().protocol_id(), s.xdg_surface.id().protocol_id())
        };
        // a configure's bounded wait: its target size differs from X's size,
        // so it stays in force until its bound passes
        bed.state
            .windows
            .get_mut(&w)
            .unwrap()
            .commit_hold
            .hold((300, 200), fake_clock(), false);
        assert_eq!(
            bed.state.commit_timeout_ms(),
            Some(100),
            "the hold's bound is the main loop's poll timeout"
        );

        // the compositor suspends the window: the hold must not keep the loop
        // awake while the window cannot commit anything. Its bound passes
        // while it is hidden (try_paint never calls blocked for a suspended
        // window), which is the spin bug: without the fix the poll timeout is
        // Some(0) every turn.
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[9]);
        bed.settle();
        assert!(bed.state.windows[&w].suspended);
        advance(100);
        assert_eq!(
            bed.state.commit_timeout_ms(),
            None,
            "a suspended window's expired hold is not a poll timeout"
        );

        // unsuspended: the hold is re-evaluated; its bound has passed while
        // hidden, so the held commit goes out at once
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[]);
        bed.settle();
        assert!(!bed.state.windows[&w].suspended);
        let frames = bed.state.windows[&w].frames;
        bed.damaged(w);
        bed.settle();
        assert_eq!(
            bed.state.windows[&w].frames,
            frames + 1,
            "the held commit goes out when the window shows again"
        );
        assert_eq!(bed.state.commit_timeout_ms(), None, "the hold is over");
    }

    #[test]
    fn a_suspended_window_does_not_spin_the_main_loop_over_a_second() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        let w = shown_plain(&mut bed, 200, 150);
        let (toplevel, xdg) = {
            let s = &bed.state.windows[&w];
            let Role::Toplevel(t) = &s.role else {
                panic!("not a toplevel");
            };
            (t.id().protocol_id(), s.xdg_surface.id().protocol_id())
        };
        bed.state
            .windows
            .get_mut(&w)
            .unwrap()
            .commit_hold
            .hold((300, 200), fake_clock(), false);
        bed.mutter.toplevel_configure(toplevel, xdg, 0, 0, &[9]);
        bed.settle();
        assert!(bed.state.windows[&w].suspended);
        // its bound passes while it is suspended: without the fix the hold
        // stays set and its remaining time is 0
        advance(100);

        // the main loop's turns over a simulated second: each turn sleeps for
        // the computed timeout (0 would spin without advancing the clock)
        let mut turns = 0u32;
        let mut virtual_ms = 0u64;
        while virtual_ms < 1000 && turns < 10_000 {
            let timeout = bed.state.commit_timeout_ms().unwrap_or(1000);
            virtual_ms = virtual_ms.saturating_add(u64::try_from(timeout.max(0)).unwrap_or(1000));
            turns += 1;
        }
        assert!(
            turns < 100,
            "a suspended window spun the loop {turns} times over a second"
        );
    }

    #[test]
    fn a_shown_popup_moved_by_its_client_is_repositioned_not_remade() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(w);
        let menu = bed.window((100, 60, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        let popup = match &bed.state.windows[&menu].role {
            Role::Popup { popup, .. } => popup.id().protocol_id(),
            _ => panic!("not a popup"),
        };
        let made = bed.mutter.books().popups_made;
        bed.client
            .configure_window(menu, &ConfigureWindowAux::new().x(150).y(80))
            .unwrap();
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.popups_made, made, "no popup was made again");
        assert_eq!(books.reposition_requests.len(), 1, "one reposition");
        assert_eq!(books.reposition_requests[0].popup, popup);
        assert_eq!(books.reposition_requests[0].token, 1);
        drop(books);
        assert_eq!(bed.parent_of(menu), Some(w));
        assert!(bed.state.windows.contains_key(&menu));
        // the compositor answers and places it
        bed.mutter.popup_repositioned(popup, 1);
        bed.mutter.popup_configure(popup, 0, 0, 100, 80);
        bed.settle();
        assert_eq!(bed.state.windows[&menu].reposition_token, None);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_popup_that_moves_onto_another_parent_is_shown_again() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 150, 150), false, &[]);
        let w2 = bed.window((300, 20, 150, 150), false, &[]);
        bed.settle();
        bed.painted(w);
        bed.painted(w2);
        let menu = bed.window((50, 50, 80, 60), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        let made = bed.mutter.books().popups_made;
        bed.client
            .configure_window(menu, &ConfigureWindowAux::new().x(320).y(50))
            .unwrap();
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w2), "the new parent holds it");
        assert_eq!(
            bed.mutter.books().popups_made,
            made + 1,
            "the parent change keeps the hide/show path"
        );
        assert!(bed.mutter.books().reposition_requests.is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_version_2_compositor_keeps_the_popup_hide_show_on_a_move() {
        let Some(mut bed) = Bed::with_wm_base_version(true, [], true, false, 2) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(w);
        let menu = bed.window((100, 60, 100, 80), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(w));
        let made = bed.mutter.books().popups_made;
        bed.client
            .configure_window(menu, &ConfigureWindowAux::new().x(150).y(80))
            .unwrap();
        bed.settle();
        assert!(bed.mutter.books().reposition_requests.is_empty());
        assert_eq!(
            bed.mutter.books().popups_made,
            made + 1,
            "v2 keeps today's hide/show"
        );
        assert_eq!(bed.parent_of(menu), Some(w));
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// The header and shadow paints the bridge logged for `w` in `lines`, as (header, shadow) counts.
    fn paints(lines: &[(u8, String)], w: Window) -> (usize, usize) {
        let header = format!("{w:#x} header painted");
        let shadow = format!("{w:#x} shadow painted");
        let count = |p: &str| lines.iter().filter(|(_, l)| l.contains(p)).count();
        (count(&header), count(&shadow))
    }

    #[test]
    fn a_hundred_resize_steps_reuse_their_pools_and_keep_buffers_inside() {
        // V8: every size step used to make a fresh memfd, wl_shm pool and X
        // SHM attach for the content, the header and the shadow (3 pools per
        // step).  The pools now carry headroom and grow in place, so a run of
        // small interactive steps allocates almost none.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let before = bed.mutter.books().pools_made;
        for n in 0..100u32 {
            let width = 200 + n % 30;
            let height = 130 + (n * 7) % 26;
            bed.resize(w, width, height);
            bed.settle();
            assert_eq!(
                bed.mutter.books().errors,
                Vec::<String>::new(),
                "step {n} ({width}x{height})"
            );
        }
        let after = bed.mutter.books().pools_made;
        assert!(
            after - before <= 6,
            "{} pool allocations for 100 resize steps",
            after - before
        );
    }

    #[test]
    fn a_growth_never_writes_a_busy_old_slot() {
        // V8 review: the old pair lived at offsets 0 and capacity, so a
        // growth's new slot 0 covered the old slot 1 while the compositor
        // could still read it (a torn resize frame).  With slot 1 busy, the
        // grown pair must not touch any byte of that old slot.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        bed.settle();
        let (old_base, old_capacity, old_len) = {
            let b = bed.state.windows[&w]
                .buffers
                .as_ref()
                .expect("the content buffers");
            (b.base, b.capacity, b.len)
        };
        // the old second slot as the compositor last saw it, and busy
        let before = {
            let s = bed.state.windows.get_mut(&w).unwrap();
            let b = s.buffers.as_mut().unwrap();
            // SAFETY: the slot is inside the pool's `len` byte mapping.
            let slot = unsafe {
                std::slice::from_raw_parts_mut(b.map.add(old_base + old_capacity), old_capacity)
            };
            slot.fill(0xa5);
            b.busy = [false, true];
            slot.to_vec()
        };
        // a size step that certainly outgrows the old pool, while the old
        // slot 1 is still held
        bed.resize(w, 600, 400);
        bed.settle();
        // the client draws at the new size (the resize's ConfigureNotify
        // alone does not commit, ux/commit-hold)
        bed.damaged(w);
        bed.settle();
        // the next frame is the one that would land in the grown pair while
        // the compositor still holds the old slot 1
        {
            let s = bed.state.windows.get_mut(&w).unwrap();
            s.dirty = true;
            s.frame_pending = false;
        }
        bed.state.paint(w);
        bed.settle();
        let b = bed.state.windows[&w]
            .buffers
            .as_ref()
            .expect("the content buffers");
        assert!(
            b.capacity > old_capacity,
            "the step grew the pool ({} -> {})",
            old_capacity,
            b.capacity
        );
        // SAFETY: the old range is inside the (possibly moved) mapping.
        let after =
            unsafe { std::slice::from_raw_parts(b.map.add(old_base + old_capacity), old_capacity) };
        assert!(
            after == &before[..],
            "the growth wrote into the old busy slot 1"
        );
        // and the buffer ranges it attached do not overlap the busy old slot
        let (old_start, old_end) = (old_base + old_capacity, old_base + 2 * old_capacity);
        for i in 0..2 {
            let start = b.slot(i);
            let end = start + b.capacity;
            assert!(
                end <= old_start || start >= old_end,
                "new buffer {i} [{start}, {end}) overlaps the busy old slot 1 [{old_start}, {old_end}) (old len {old_len})"
            );
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// Redirects `w` offscreen as the agent does, so an unframed window's
    /// content can be named (`try_paint`).
    fn redirect(bed: &Bed, w: Window) {
        bed.client.sync().unwrap();
        x11rb::protocol::composite::redirect_window(
            &bed.state.x,
            w,
            x11rb::protocol::composite::Redirect::MANUAL,
        )
        .unwrap()
        .check()
        .unwrap();
    }

    /// Whether the decoration painter can load here (cairo/pango), asked
    /// through the product's loader. `XWLBRIDGE_TEST_NO_DECOR` forces it off,
    /// so the skip path can be exercised where the libraries exist.
    fn decor_available() -> bool {
        if std::env::var_os("XWLBRIDGE_TEST_NO_DECOR").is_some() {
            return false;
        }
        crate::xvfb::decor::Painter::load(false).is_ok()
    }

    /// [`Bed::framed`], or None with the reason logged: no Xvfb, or no
    /// cairo/pango for the decoration painter.
    fn framed_bed(mutter: bool) -> Option<Bed> {
        if !decor_available() {
            eprintln!("skipped: no cairo/pango here");
            return None;
        }
        match Bed::framed(mutter) {
            Some(bed) => Some(bed),
            None => {
                eprintln!("skipped: no Xvfb here");
                None
            }
        }
    }

    /// A framed window, shown and settled: its header is attached.
    fn shown_framed(bed: &mut Bed) -> Window {
        shown_framed_with_border(bed, 0)
    }

    /// [`shown_framed`] with an X border of `border` around the content.
    fn shown_framed_with_border(bed: &mut Bed, border: u16) -> Window {
        let w = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w,
                bed.root,
                20,
                20,
                220,
                140,
                border,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        // the agent redirects every toplevel offscreen in production; the
        // testbed has none, so the content must be redirected for `try_paint`
        // to name its pixmap (the header alone does not need it)
        // the CreateWindow must be on the server before another connection
        // redirects it (a flush only writes this connection's socket)
        bed.client.sync().unwrap();
        x11rb::protocol::composite::redirect_window(
            &bed.state.x,
            w,
            x11rb::protocol::composite::Redirect::MANUAL,
        )
        .unwrap()
        .check()
        .unwrap();
        bed.settle();
        bed.painted(w);
        bed.settle();
        assert!(
            bed.state.windows[&w].chrome.as_ref().unwrap().shown,
            "the header is attached"
        );
        w
    }

    /// Puts the bed's window sync at `scale` (S), as the desktop's monitors
    /// would: the painter draws logical pixels at S and every `frame_x`
    /// conversion follows.  None of the sync's own behaviour turns on
    /// (`available` and `on` stay false; it never talks to a bus).
    #[cfg(feature = "gnome")]
    pub(crate) fn set_sync_scale(bed: &mut Bed, scale: u32) {
        use crate::xvfb::winsync;
        bed.state.sync = Some(Sync {
            client: winsync::bus::Client::spawn_at(0, None).unwrap(),
            #[cfg(test)]
            sent: Vec::new(),
            available: false,
            on: false,
            monitors: None,
            scale,
            monitors_asked: false,
            work_area: false,
            features: Vec::new(),
            work_area_value: None,
            workspaces: None,
            workspace_slots: 0,
            workspaces_published: false,
            workspace_refused: false,
            current_desktop: false,
            showing_desktop: None,
            layout_why: None,
            order_stamp: None,
            geo: winsync::Geometry::new(),
            gate: winsync::RaiseGate::new(),
            layers: winsync::Layers::new(),
            below: winsync::Below::new(),
            attention: winsync::Attention::new(),
            stamps: winsync::StateStamps::new(),
            order: Vec::new(),
            stacking: Vec::new(),
            stacking_stamp: None,
            stack_echo: HashMap::new(),
            sent_at: HashMap::new(),
            due: HashMap::new(),
            opacity_sent: HashMap::new(),
            opacity_sent_at: HashMap::new(),
            opacity_due: HashMap::new(),
            layout: winsync::LayoutGate::new(),
            retried: HashSet::new(),
        });
        if let Some(p) = bed.state.decor.as_mut() {
            p.set_scale(f64::from(scale));
        }
    }

    /// The desktop's monitor scale, as the extension would report it: S
    /// stays the rounded-up integer, the fractional part drives the
    /// header's seam overlap.
    #[cfg(feature = "gnome")]
    fn set_monitor_scale(bed: &mut Bed, scale: f64) {
        use crate::xvfb::winsync;
        let sync = bed.state.sync.as_mut().expect("set_sync_scale first");
        sync.monitors = Some(vec![winsync::MonitorInfo {
            index: 0,
            rect: winsync::Rect::new(0, 0, 1536, 864),
            work_area: winsync::Rect::new(0, 0, 1536, 864),
            scale,
            primary: true,
        }]);
    }

    /// The X size of `w` on the X server, as the server has it.
    fn x_size(bed: &Bed, w: Window) -> (u16, u16) {
        let g = bed.state.x.get_geometry(w).unwrap().reply().unwrap();
        (g.width, g.height)
    }

    #[test]
    fn a_maximised_window_gets_no_header_attach_after_its_configure() {
        // U3: maximise detaches the header; the X resize's ConfigureNotify then must not re-attach it
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = shown_framed(&mut bed);
        let (_, lines) = crate::logcap::capture(|| {
            bed.ask_state(w, 1, vert, horz);
            bed.settle();
        });
        assert!(bed.state.windows[&w].maximized, "the window is maximised");
        // the bridge resized X for the state, and X's ConfigureNotify for it was worked by the same settle
        assert_eq!(
            x_size(&bed, w),
            (1280, 688),
            "X was resized to the work area"
        );
        assert_eq!(
            paints(&lines, w).0,
            0,
            "no header paint while maximised: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|(_, l)| l.contains(&format!("{w:#x} header painted"))),
            "no header attach while maximised: {lines:?}"
        );
        let c = bed.state.windows[&w].chrome.as_ref().unwrap();
        assert!(!c.shown, "the header stays detached while maximised");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_fullscreen_window_gets_no_header_attach_after_its_configure() {
        // U3, fullscreen: the same sequence as maximise
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let full = bed.atom(b"_NET_WM_STATE_FULLSCREEN");
        let w = shown_framed(&mut bed);
        let (_, lines) = crate::logcap::capture(|| {
            bed.ask_state(w, 1, full, 0);
            bed.settle();
        });
        assert!(bed.state.windows[&w].fullscreen, "the window is fullscreen");
        assert_eq!(x_size(&bed, w), (1280, 720), "X was resized to the screen");
        assert_eq!(
            paints(&lines, w).0,
            0,
            "no header paint while fullscreen: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|(_, l)| l.contains(&format!("{w:#x} header painted"))),
            "no header attach while fullscreen: {lines:?}"
        );
        assert!(!bed.state.windows[&w].chrome.as_ref().unwrap().shown);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_configure_of_a_window_whose_state_says_maximised_or_fullscreen_attaches_no_header() {
        // U3, the guard itself: paint_header must not paint while the window is maximised or fullscreen even when its
        // frame is still framed (the state flag set, the frame not yet NONE). `configure_states` sets the two
        // together, so the flow never has that; this test sets the flag alone, then delivers the X resize's
        // ConfigureNotify (which marks the chrome dirty), so that only paint_header's own check keeps the header off.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        for state in ["maximised", "fullscreen"] {
            let w = shown_framed(&mut bed);
            {
                let s = bed.state.windows.get_mut(&w).unwrap();
                match state {
                    "maximised" => s.maximized = true,
                    _ => s.fullscreen = true,
                }
                assert!(s.frame.is_framed(), "the frame is still framed");
            }
            // the header is detached as the state's update does it (`update_header` with the flag set)
            bed.state.update_header(w);
            assert!(!bed.state.windows[&w].chrome.as_ref().unwrap().shown);
            let (_, lines) = crate::logcap::capture(|| {
                bed.client
                    .configure_window(w, &ConfigureWindowAux::new().width(1280).height(688))
                    .unwrap();
                bed.settle();
            });
            assert_eq!(
                paints(&lines, w).0,
                0,
                "no header paint while {state}: {lines:?}"
            );
            assert!(
                !bed.state.windows[&w].chrome.as_ref().unwrap().shown,
                "the header stays detached while {state}"
            );
            // the window is removed for the next round
            bed.client.unmap_window(w).unwrap();
            bed.settle();
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn restoring_a_maximised_window_attaches_its_header_once() {
        // U3: the header comes back when the state ends, exactly once
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        let w = shown_framed(&mut bed);
        bed.ask_state(w, 1, vert, horz);
        bed.settle();
        let (_, lines) = crate::logcap::capture(|| {
            bed.ask_state(w, 0, vert, horz);
            bed.settle();
            // the client draws at the restored size: its frame (and header)
            // commits once the X resize is done (ux/commit-hold)
            bed.damaged(w);
            bed.settle();
        });
        assert!(!bed.state.windows[&w].maximized, "the window is restored");
        assert_eq!(
            paints(&lines, w).0,
            1,
            "exactly one header attach on restore: {lines:?}"
        );
        assert!(bed.state.windows[&w].chrome.as_ref().unwrap().shown);
    }

    #[test]
    fn two_header_paints_in_a_turn_attach_the_second_paint() {
        // U4: with buffer 0 held by the compositor, the second paint goes into buffer 1 and is what is attached
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let s = bed.state.windows.get_mut(&w).unwrap();
        let c = s.chrome.as_mut().unwrap();
        c.buffers.as_mut().unwrap().busy[0] = true;
        // a second title/focus change in the same turn
        c.state.active = !c.state.active;
        c.dirty = true;
        let (_, lines) = crate::logcap::capture(|| bed.state.paint_header(w));
        let painted = lines
            .iter()
            .find(|(_, l)| l.contains("header painted into buffer"))
            .map(|(_, l)| l.clone())
            .unwrap_or_default();
        assert!(
            painted.contains("into buffer 1"),
            "attached buffer 1: {painted}"
        );
        let c = bed.state.windows[&w].chrome.as_ref().unwrap();
        let b = c.buffers.as_ref().unwrap();
        let size = b.capacity;
        // the bytes of the attached buffer (1) are the header of the second paint
        let attached = unsafe { std::slice::from_raw_parts(b.map.add(b.slot(1)), size) };
        let p = crate::xvfb::decor::Painter::load(false).unwrap();
        let mut want = vec![0u8; size];
        p.paint(&mut want, b.width, b.height, b.stride, &c.state);
        assert!(
            attached == &want[..],
            "the attached buffer holds the second paint"
        );
    }

    #[test]
    fn a_shadow_paint_with_its_first_buffer_held_attaches_the_second_paint() {
        // U4, the shadow: with shadow buffer 0 held by the compositor, a repaint goes into buffer 1 and is what is
        // attached (the bytes equal a fresh paint of that focus state)
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let c = bed
            .state
            .windows
            .get_mut(&w)
            .unwrap()
            .chrome
            .as_mut()
            .unwrap();
        c.shadow_buffers.as_mut().unwrap().busy[0] = true;
        // the other focus state, so that the cache holds neither buffer
        c.state.active = !c.state.active;
        c.shadow_dirty = true;
        // (update_header ends by painting the shadow when it is dirty)
        let (_, lines) = crate::logcap::capture(|| bed.state.update_header(w));
        let painted = lines
            .iter()
            .find(|(_, l)| l.contains("shadow painted into buffer"))
            .map(|(_, l)| l.clone())
            .unwrap_or_default();
        assert!(
            painted.contains("into buffer 1"),
            "attached buffer 1: {painted}"
        );
        let c = bed.state.windows[&w].chrome.as_ref().unwrap();
        let b = c.shadow_buffers.as_ref().unwrap();
        let size = b.capacity;
        let attached = unsafe { std::slice::from_raw_parts(b.map.add(b.slot(1)), size) };
        let radius = bed.state.decor_metrics().radius;
        let frame = bed.state.windows[&w].frame;
        let mut want = vec![0u8; size];
        crate::xvfb::decor::paint_shadow(
            &mut want,
            b.width,
            b.height,
            b.stride,
            c.state.active,
            frame,
            radius,
        );
        assert!(
            attached == &want[..],
            "the attached shadow buffer holds the paint of its focus state"
        );
    }

    #[test]
    fn focus_changes_repaint_at_most_two_shadows_and_desktop_moves_none() {
        // U14: a focus change re-attaches the cached shadow; a move paints none. Each change is a toplevel
        // configure (`configure_states`), as the desktop sends it: `activated` follows the focus, the state
        // stays the same
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let a = shown_framed(&mut bed);
        let b = bed.window((300, 20, 220, 140), false, &[]);
        bed.settle();
        bed.painted(b);
        bed.settle();
        let state = |w: Window, activated: bool| TopStates {
            maximized: false,
            fullscreen: false,
            tiles: 0,
            activated: activated && w == a || (!activated && w == b),
            resizing: false,
            suspended: false,
        };
        let (_, lines) = crate::logcap::capture(|| {
            for i in 0..10 {
                let focus = if i % 2 == 0 { a } else { b };
                for w in [a, b] {
                    bed.state
                        .configure_states(w, state(w, w == focus), false, &bed.qh);
                }
                bed.state.after_dispatch(&bed.qh);
            }
        });
        let shadows = paints(&lines, a).1 + paints(&lines, b).1;
        assert!(
            shadows <= 2,
            "at most 2 shadow paints for 10 focus changes, got {shadows}"
        );
        // 10 moves of the desktop's window: the same configure, no focus change
        let (_, lines) = crate::logcap::capture(|| {
            for _ in 0..10 {
                bed.state
                    .configure_states(a, state(a, true), false, &bed.qh);
                bed.state.after_dispatch(&bed.qh);
            }
        });
        let shadows = paints(&lines, a).1 + paints(&lines, b).1;
        assert_eq!(shadows, 0, "no shadow paint for moves: {lines:?}");
        // and a move leaves the shadow clean, so the next focus change re-attaches it
        assert!(
            !bed.state.windows[&a].chrome.as_ref().unwrap().shadow_dirty,
            "a move does not dirty the shadow"
        );
        // a focus change after the moves: at most one shadow paint (the cached buffer is re-attached)
        let (_, lines) = crate::logcap::capture(|| {
            bed.state
                .configure_states(a, state(a, false), false, &bed.qh);
            bed.state
                .configure_states(b, state(b, true), false, &bed.qh);
            bed.state.after_dispatch(&bed.qh);
        });
        let shadows = paints(&lines, a).1 + paints(&lines, b).1;
        assert!(
            shadows <= 2,
            "at most 2 shadow paints for a focus change after moves, got {shadows}"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// The buffer index of the newest "header painted into buffer" log line.
    fn painted_buffer(lines: &[(u8, String)]) -> usize {
        for (_, l) in lines.iter().rev() {
            if let Some(rest) = l.split("header painted into buffer ").nth(1)
                && let Some(d) = rest.chars().next().and_then(|c| c.to_digit(10))
            {
                return d as usize;
            }
        }
        panic!("no header paint in {lines:?}");
    }

    #[test]
    fn a_header_buffer_is_exactly_as_wide_as_the_content() {
        // U1: the header is the content wide and sits at the left margin
        // (make_chrome): its buffer must not follow the surface box, whose
        // invisible resize margins made the title bar wider than the window
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let c = s.chrome.as_ref().unwrap();
        let b = c.buffers.as_ref().unwrap();
        assert_eq!(b.width, s.width, "the header buffer is the content wide");
        assert_eq!(
            b.height,
            crate::xvfb::decor::HEADER_HEIGHT as u16,
            "the header buffer is the header high"
        );
        assert_eq!(
            c.input_width,
            i32::from(s.width),
            "the header's input region is the content wide: the margins stay with the parent"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_header_buffer_is_the_content_wide_at_scale_2() {
        // U1 at S = 2: the header stays the content's X size (the margins do
        // not scale it up) and is painted at the buffer scale
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 2);
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let c = s.chrome.as_ref().unwrap();
        let b = c.buffers.as_ref().unwrap();
        assert_eq!(
            b.width, s.width,
            "S = 2: the header buffer is the content wide"
        );
        assert_eq!(
            b.height,
            2 * crate::xvfb::decor::HEADER_HEIGHT as u16,
            "S = 2: the header is painted at the buffer scale"
        );
        assert_eq!(
            c.input_width,
            i32::from(s.width) / 2,
            "S = 2: the input region is the content's logical width"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn tiling_the_side_edges_squares_their_corners_and_drops_their_margin() {
        // U3: the xdg_toplevel tiled_left/tiled_right states drop the margin
        // on the tiled edge and square the corners that touch it, as a
        // native tiled window's frame is; the other edges keep theirs
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let r = bed.state.decor_metrics().radius;
        for (tiles, tiled_left) in [
            (crate::xvfb::decor::TILE_LEFT, true),
            (crate::xvfb::decor::TILE_RIGHT, false),
        ] {
            let w = shown_framed(&mut bed);
            let (_, lines) = crate::logcap::capture(|| {
                bed.state.configure_states(
                    w,
                    TopStates {
                        maximized: false,
                        fullscreen: false,
                        tiles,
                        activated: true,
                        resizing: false,
                        suspended: false,
                    },
                    false,
                    &bed.qh,
                );
                bed.settle();
                bed.painted(w);
                bed.settle();
            });
            let s = &bed.state.windows[&w];
            assert_eq!(
                s.frame,
                crate::xvfb::decor::FrameGeom::framed(tiles),
                "the frame follows the tiled state"
            );
            let (tl, tr, bl, br) = s.frame.corner_radii(r);
            if tiled_left {
                assert_eq!((tl, bl), (0.0, 0.0), "the left corners are square");
                assert_eq!((tr, br), (r, r), "the right corners stay round");
            } else {
                assert_eq!((tr, br), (0.0, 0.0), "the right corners are square");
                assert_eq!((tl, bl), (r, r), "the left corners stay round");
            }
            // the pointer: no resize edge where the margin used to be
            // (content-local points, as the pointer maps them)
            use crate::xvfb::decor::{Edge, Hit};
            if tiled_left {
                assert_eq!(
                    bed.state.frame_hit(w, (-4.0, 40.0)),
                    Hit::Outside,
                    "no resize edge inside the old west margin"
                );
                assert_eq!(
                    bed.state.frame_hit(w, (222.0, 40.0)),
                    Hit::Edge(Edge::East),
                    "the east margin stays"
                );
            } else {
                assert_eq!(
                    bed.state.frame_hit(w, (218.0, 40.0)),
                    Hit::Content,
                    "no resize edge inside the old east margin"
                );
                assert_eq!(
                    bed.state.frame_hit(w, (222.0, 40.0)),
                    Hit::Outside,
                    "nothing beyond the tiled east edge"
                );
            }
            // the header buffer draws the tiled top corner square
            let i = painted_buffer(&lines);
            let c = s.chrome.as_ref().unwrap();
            let b = c.buffers.as_ref().unwrap();
            let size = b.capacity;
            // SAFETY: `map` is the mmap of `len` bytes made by
            // `header_buffers`, and `i < 2`, so the slice is inside it
            let px = unsafe { std::slice::from_raw_parts(b.map.add(b.slot(i)), size) };
            let alpha = |x: usize, y: usize| px[y * b.stride + x * 4 + 3];
            let (square, round) = if tiled_left {
                (0, usize::from(b.width) - 1)
            } else {
                (usize::from(b.width) - 1, 0)
            };
            assert_eq!(
                alpha(square, 0),
                0xff,
                "the tiled top corner is drawn square"
            );
            assert_eq!(alpha(round, 0), 0, "the other top corner stays round");
            // the content's bottom corner that touches the tiled edge is
            // square too (arrange_content keeps it opaque there)
            let cb = s.buffers.as_ref().unwrap();
            let fx = bed.state.frame_x(s.frame);
            let x = usize::try_from(fx.left.max(0)).unwrap()
                + if tiled_left {
                    0
                } else {
                    usize::from(s.width) - 1
                };
            let y = usize::try_from(fx.header.max(0)).unwrap() + usize::from(s.height) - 1;
            let count = (0..2)
                .filter(|&i| {
                    // SAFETY: one buffer of `frame` bytes at `slot(i)`
                    let px =
                        unsafe { std::slice::from_raw_parts(cb.map.add(cb.slot(i)), cb.frame) };
                    px[(y * usize::from(cb.width) + x) * 4 + 3] == 0xff
                })
                .count();
            assert_eq!(
                count, 1,
                "the tiled bottom corner is drawn square in the content buffer"
            );
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_framed_commit_sends_the_visible_frame_as_its_geometry() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let f = s.frame;
        let content = (s.width, s.height);
        let (vw, vh) = f.window_size(content);
        let (sw, sh) = f.surface_size(content);
        let surface = s.surface.id().protocol_id();
        let commit = buffer_commit(&bed, surface);
        assert_eq!(
            commit.geometry,
            Some((f.left.max(0), f.top.max(0), i32::from(vw), i32::from(vh))),
            "V5: the xdg window geometry is the visible frame (header + content), \
             below the top margin (V5m)"
        );
        assert!(f.top > 0, "V5m: a margin above the header too");
        assert_eq!(
            (vw, vh),
            (content.0, content.1 + f.header as u16),
            "the side margins are outside the width; only the header adds height"
        );
        assert_eq!(
            (i32::from(sw), i32::from(sh)),
            (
                f.left + i32::from(vw) + f.right,
                f.top + i32::from(vh) + f.bottom
            ),
            "the invisible margins are outside the geometry, on all four sides: \
             the geometry lies inside the surface with the top margin above it"
        );
        // V5m: input is the buffer box intersected with the input region; the
        // region must keep the resize margins the geometry no longer covers.
        let input = commit.input.expect("a framed surface has an input region");
        let inside = |p: (i32, i32)| {
            input
                .iter()
                .any(|&(x, y, rw, rh)| p.0 >= x && p.1 >= y && p.0 < x + rw && p.1 < y + rh)
        };
        for p in [
            (0, 0),
            (i32::from(sw) - 1, 0),
            (i32::from(sw) / 2, 0),
            (i32::from(sw) / 2, f.top - 1),
            (0, i32::from(sh) / 2),
            (i32::from(sw) - 1, i32::from(sh) / 2),
            (i32::from(sw) / 2, i32::from(sh) - 1),
        ] {
            assert!(
                inside(p),
                "{p:?} is in a resize margin outside the geometry but takes input: {input:?}"
            );
        }
        // and clicks on the content map from the content origin, below the
        // top margin and the header
        assert_eq!(
            f.content_origin(),
            (f.left.max(0), f.top.max(0) + f.header.max(0)),
            "the content origin"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// A subsurface's last `set_position`, if any.
    type Position = Option<(i32, i32)>;

    /// The header subsurface's last position, and the shadow's.
    fn chrome_positions(bed: &Bed, w: Window) -> (Position, Position) {
        let c = bed.state.windows[&w].chrome.as_ref().expect("chrome");
        let (header, shadow) = (
            c.surface.id().protocol_id(),
            c.shadow_surface.id().protocol_id(),
        );
        let books = bed.mutter.books();
        let at = |surface: u32| {
            books
                .subsurfaces
                .values()
                .find(|e| e.surface == surface)
                .and_then(|e| e.position)
        };
        (at(header), at(shadow))
    }

    /// V5m: R's frame takes the pointer 12 px outside its visible frame on
    /// all four sides (README-margins.md), so the bridge's surface has the
    /// top margin as well: the window geometry (the visible frame) starts
    /// below it, at the margins, at 1x and at 2x (logical, under the
    /// viewport); the header subsurface sits at the visible frame's origin,
    /// the shadow stays SHADOW_PAD outside the surface box, and the input
    /// region covers the rows above the header.
    #[cfg(feature = "gnome")]
    #[test]
    fn the_top_margin_lies_above_the_header_at_1x_and_2x() {
        use crate::xvfb::decor::{RESIZE_MARGIN as M, SHADOW_PAD};
        for scale in [1u32, 2] {
            let Some(mut bed) = framed_bed(true) else {
                return;
            };
            set_sync_scale(&mut bed, scale);
            let w = shown_framed(&mut bed);
            let s = &bed.state.windows[&w];
            let f = s.frame;
            assert_eq!(f.frame_origin(), (M, M), "S = {scale}");
            let content =
                super::super::content_logical(i32::from(s.width), i32::from(s.height), scale);
            let commit = buffer_commit(&bed, s.surface.id().protocol_id());
            let (gx, gy, gw, gh) = commit.geometry.expect("a geometry");
            assert_eq!(
                (gx, gy, gw, gh),
                (M, M, i32::from(content.0), i32::from(content.1) + f.header),
                "S = {scale}: the visible frame, below the top margin"
            );
            let (dw, dh) = commit
                .destination
                .or(commit.buffer)
                .expect("a surface size");
            assert_eq!(
                (dw, dh),
                (gx + gw + M, gy + gh + M),
                "S = {scale}: a margin on every side of the geometry"
            );
            let input = commit.input.clone().expect("an input region");
            let inside = |p: (i32, i32)| {
                input
                    .iter()
                    .any(|&(x, y, rw, rh)| p.0 >= x && p.1 >= y && p.0 < x + rw && p.1 < y + rh)
            };
            for p in [
                (0, 0),
                (dw / 2, 0),
                (dw / 2, M - 1),
                (dw - 1, M - 1),
                (M, M - 1),
            ] {
                assert!(
                    inside(p),
                    "S = {scale}: {p:?} above the header takes input: {input:?}"
                );
            }
            assert_eq!(
                chrome_positions(&bed, w),
                (Some((M, M)), Some((-SHADOW_PAD, -SHADOW_PAD))),
                "S = {scale}: the header at the frame origin, the shadow around the surface"
            );
            // the pointer: the header's surface points are header-local
            let header = s.chrome.as_ref().unwrap().surface.clone();
            assert_eq!(
                bed.state.surface_point(&header, 30.0, 20.0),
                Some((w, (30.0, 20.0 - f64::from(f.header)))),
                "S = {scale}: a header point is content-local x, a header above the content"
            );
            assert_eq!(
                bed.state.surface_point(
                    &s.surface,
                    f64::from(M) + 30.0,
                    f64::from(M + f.header) + 20.0
                ),
                Some((w, (30.0, 20.0))),
                "S = {scale}: a content point from the content origin"
            );
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    /// V5m: tiled on top (Super+Left: left, top and bottom), the frame has no
    /// margin above the header and the header is at the surface's top; tiled
    /// on the right only, the top margin is back; maximised, there is no
    /// frame at all and the geometry is the surface.
    #[cfg(feature = "gnome")]
    #[test]
    fn tiled_top_and_maximised_windows_have_no_top_margin() {
        use crate::xvfb::decor::{
            RESIZE_MARGIN as M, TILE_BOTTOM, TILE_LEFT, TILE_RIGHT, TILE_TOP,
        };
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_framed(&mut bed);
        let configure = |bed: &mut Bed, maximized: bool, tiles: u8| {
            bed.state.configure_states(
                w,
                TopStates {
                    maximized,
                    fullscreen: false,
                    tiles,
                    activated: true,
                    resizing: false,
                    suspended: false,
                },
                false,
                &bed.qh,
            );
            bed.settle();
            bed.painted(w);
            bed.settle();
        };
        for (tiles, origin) in [
            (TILE_LEFT | TILE_TOP | TILE_BOTTOM, (0, 0)),
            (TILE_RIGHT | TILE_TOP | TILE_BOTTOM, (M, 0)),
            (TILE_RIGHT, (M, M)),
        ] {
            configure(&mut bed, false, tiles);
            let s = &bed.state.windows[&w];
            assert_eq!(s.frame.frame_origin(), origin, "tiles {tiles:#x}");
            let g = buffer_commit(&bed, s.surface.id().protocol_id())
                .geometry
                .expect("a geometry");
            assert_eq!((g.0, g.1), origin, "tiles {tiles:#x}: the geometry origin");
            assert_eq!(
                chrome_positions(&bed, w).0,
                Some(origin),
                "tiles {tiles:#x}: the header at the frame origin"
            );
        }
        configure(&mut bed, true, 0);
        let s = &bed.state.windows[&w];
        assert_eq!(
            s.frame,
            crate::xvfb::decor::FrameGeom::NONE,
            "maximised: no frame"
        );
        let g = buffer_commit(&bed, s.surface.id().protocol_id())
            .geometry
            .expect("a geometry");
        assert_eq!((g.0, g.1), (0, 0), "maximised: the geometry is the surface");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// V5m: a framed window's input region is its whole surface box (the
    /// frame's band and the content), so it must follow the box: after a
    /// resize and after a tiling change the grown part of the window and the
    /// tiled content take the pointer (they were click-through: the region
    /// stayed the size the window was shown at, run_margins.sh's tiled
    /// table).
    #[cfg(feature = "gnome")]
    #[test]
    fn a_framed_input_region_follows_a_resize_and_a_tiling() {
        use crate::xvfb::decor::{TILE_BOTTOM, TILE_LEFT, TILE_TOP};
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_framed(&mut bed);
        let covers = |bed: &Bed, w: Window| {
            let s = &bed.state.windows[&w];
            let (sw, sh) = s.frame.surface_size((s.width, s.height));
            let commit = buffer_commit(bed, s.surface.id().protocol_id());
            assert_eq!(
                commit.buffer,
                Some((i32::from(sw), i32::from(sh))),
                "the new size is committed"
            );
            let input = commit.input.expect("an input region");
            let inside = |p: (i32, i32)| {
                input
                    .iter()
                    .any(|&(x, y, rw, rh)| p.0 >= x && p.1 >= y && p.0 < x + rw && p.1 < y + rh)
            };
            for p in [
                (i32::from(sw) - 1, i32::from(sh) - 1),
                (i32::from(sw) / 2, i32::from(sh) - 1),
                (i32::from(sw) - 1, i32::from(sh) / 2),
                (0, 0),
            ] {
                assert!(
                    inside(p),
                    "{p:?} of the {sw}x{sh} surface takes input: {input:?}"
                );
            }
        };
        let c = Configured {
            window: w,
            size: (400, 300),
            states: TopStates::default(),
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        bed.settle();
        bed.painted(w);
        bed.settle();
        assert_eq!(bed.state.windows[&w].x_size(), (400, 300 - 46));
        covers(&bed, w);
        // Super+Left: tiled on the left, top and bottom, 640 x 688
        bed.state.configure_states(
            w,
            TopStates {
                maximized: false,
                fullscreen: false,
                tiles: TILE_LEFT | TILE_TOP | TILE_BOTTOM,
                activated: true,
                resizing: false,
                suspended: false,
            },
            false,
            &bed.qh,
        );
        let c = Configured {
            window: w,
            size: (640, 688),
            states: TopStates::default(),
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        bed.settle();
        bed.painted(w);
        bed.settle();
        covers(&bed, w);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// V5m: a popup of a framed window is anchored a header below the
    /// geometry's origin (the content's top-left, relative to the visible
    /// frame), and the compositor's placement, relative to the parent's
    /// geometry, leaves the X popup where its client put it.  (The X
    /// placement used the popup's own geometry origin: the X popup went the
    /// left margin left and, with the top margin, up.)
    #[cfg(feature = "gnome")]
    #[test]
    fn a_framed_parents_popup_stays_where_its_client_put_it() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let parent = shown_framed(&mut bed);
        let header = bed.state.windows[&parent].frame.header;
        // 10, 12 into the parent's content (its X origin: the map put the
        // visible frame where the client asked, the content a header lower)
        let (px, py) = (bed.state.windows[&parent].x, bed.state.windows[&parent].y);
        let (mx, my) = (px + 10, py + 12);
        let menu = bed.window((mx, my, 100, 60), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(parent));
        let spec = bed
            .mutter
            .books()
            .popups
            .last()
            .cloned()
            .expect("the menu's positioner");
        assert_eq!(
            (
                spec.anchor_rect.0 + spec.offset.0,
                spec.anchor_rect.1 + spec.offset.1
            ),
            (10, 12 + header),
            "the popup's point relative to the parent's geometry: {spec:?}, parent {:?} {:?}",
            bed.state.windows[&parent].frame,
            bed.state.windows[&parent].window_geometry
        );
        // the compositor puts it there and says so
        let popup = match &bed.state.windows[&menu].role {
            Role::Popup { popup, .. } => popup.id().protocol_id(),
            _ => panic!("not a popup"),
        };
        bed.mutter.popup_configure(popup, 10, 12 + header, 100, 60);
        bed.settle();
        let s = &bed.state.windows[&menu];
        assert_eq!(
            (s.x, s.y),
            (mx, my),
            "the X popup stays where its client put it"
        );
        let g = bed.client.get_geometry(menu).unwrap().reply().unwrap();
        assert_eq!((g.x, g.y), (mx, my), "and X has it there");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// M2: a right click on the header (its titlebar action: GNOME's window
    /// menu) opens the menu at the pointer: xdg_toplevel.show_window_menu is
    /// surface-local, so the content-local press point gets the content
    /// origin back (it was sent content-local: the menu opened the left
    /// margin left of the pointer and at the header's top edge).  R floors
    /// the pointer to its pixel (README-margins.md: the menu at 560,210 for
    /// the pointer at 560.5,210.5).
    #[cfg(feature = "gnome")]
    #[test]
    fn the_window_menu_opens_at_the_header_press_at_1x_and_2x() {
        use crate::xvfb::decor::RESIZE_MARGIN as M;
        for scale in [1u32, 2] {
            let Some(mut bed) = framed_bed(true) else {
                return;
            };
            set_sync_scale(&mut bed, scale);
            bed.state.right_action = crate::xvfb::decor::TitlebarAction::Menu;
            let w = shown_framed(&mut bed);
            let header = f64::from(bed.state.windows[&w].frame.header);
            let toplevel = toplevel_of(&bed, w);
            // a title-bar point, off the buttons: header-local (x + 0.5,
            // 20.5), content-local (x + 0.5, 20.5 - header)
            let x = (4..200)
                .find(|&x| {
                    let p = (f64::from(x) + 0.5, 20.5 - header);
                    bed.state.header_button_at(w, p).is_none()
                        && bed.state.frame_hit(w, p) == crate::xvfb::decor::Hit::Title
                })
                .expect("a free title-bar point");
            assert!(
                bed.state
                    .header_press(w, 3, 9, (f64::from(x) + 0.5, 20.5 - header))
            );
            bed.settle();
            let menus = bed.mutter.books().show_window_menus.clone();
            assert_eq!(menus.len(), 1, "S = {scale}: one window menu");
            let (t, _seat, serial, mx, my) = menus[0];
            assert_eq!((t, serial), (toplevel, 9));
            assert_eq!(
                (mx, my),
                (M + x, M + 20),
                "S = {scale}: surface-local, at the pointer's pixel"
            );
        }
    }

    /// A framed window shown with the WM_NORMAL_HINTS `hints` set before it
    /// maps (as [`shown_framed`] otherwise).
    fn shown_framed_hinted(bed: &mut Bed, hints: &[u32; 18]) -> Window {
        let w = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w,
                bed.root,
                20,
                20,
                220,
                140,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                hints,
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.client.sync().unwrap();
        x11rb::protocol::composite::redirect_window(
            &bed.state.x,
            w,
            x11rb::protocol::composite::Redirect::MANUAL,
        )
        .unwrap()
        .check()
        .unwrap();
        bed.settle();
        bed.painted(w);
        bed.settle();
        w
    }

    /// M3: R's frame of a window whose WM_NORMAL_HINTS minimum is its maximum
    /// is not resizable (mutter-x11-frames' gtk_window_set_resizable): its
    /// margins take the press and do nothing, under the default cursor
    /// (README-margins.md, the fixed-size table).  The bridge had no resize
    /// either (the press was gated) but showed the resize cursors.  Its
    /// size limits are window-geometry sizes: the content plus the header
    /// (they included the invisible margins, which the geometry does not).
    #[cfg(feature = "gnome")]
    #[test]
    fn a_fixed_size_window_has_no_resize_zones() {
        use crate::xvfb::decor::{Hit, RESIZE_MARGIN as M};
        use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let mut hints = [0u32; 18];
        hints[0] = 16 | 32; // PMinSize | PMaxSize
        (hints[5], hints[6], hints[7], hints[8]) = (220, 140, 220, 140);
        let w = shown_framed_hinted(&mut bed, &hints);
        let header = bed.state.windows[&w].frame.header;
        let toplevel = toplevel_of(&bed, w);
        assert!(
            !bed.state.windows[&w].decision.resize,
            "mutter's features: no resize"
        );
        for p in [
            (-3.0, 40.0),
            (223.0, 40.0),
            (100.0, 143.0),
            (100.0, -3.0 - f64::from(header)),
        ] {
            assert_eq!(bed.state.frame_hit(w, p), Hit::Border, "{p:?}: no zone");
            bed.state.pointer_on = Some(w);
            bed.state.pointer_s = Some(p);
            assert_eq!(
                bed.state.frame_cursor(),
                Some(Shape::Default),
                "{p:?}: the default cursor"
            );
            assert!(bed.state.header_press(w, 1, 5, p), "{p:?}: swallowed");
        }
        bed.settle();
        let books = bed.mutter.books();
        assert!(books.resizes.is_empty(), "no resize: {:?}", books.resizes);
        let lim =
            |v: &[(u32, i32, i32)]| v.iter().rev().find(|e| e.0 == toplevel).map(|e| (e.1, e.2));
        assert_eq!(
            lim(&books.min_sizes),
            Some((220, 140 + header)),
            "the minimum, the visible frame"
        );
        assert_eq!(
            lim(&books.max_sizes),
            Some((220, 140 + header)),
            "the maximum, the visible frame"
        );
        drop(books);
        // a resizable window's margin is a zone with its resize cursor
        let v = shown_framed(&mut bed);
        assert!(bed.state.windows[&v].decision.resize);
        assert_eq!(
            bed.state.frame_hit(v, (-3.0, 40.0)),
            Hit::Edge(crate::xvfb::decor::Edge::West)
        );
        let _ = M;
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// V5m: the frame's cursor is R's: a resize shape on a zone, the default
    /// cursor on the header and the frame's dead pixels, the X client's own
    /// over the content; and on the frame it holds against the X cursor (it
    /// was replaced by the X cursor when the pointer entered right on a
    /// zone, as the enter sets the X cursor after the edge cursor).
    #[cfg(feature = "gnome")]
    #[test]
    fn the_frame_cursor_is_rs_and_holds_against_the_x_cursor() {
        use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_framed(&mut bed);
        let header = f64::from(bed.state.windows[&w].frame.header);
        assert!(
            bed.state.cursor_shape.is_some(),
            "the fake offers wp_cursor_shape_v1"
        );
        bed.state.pointer_on = Some(w);
        bed.state.enter_serial = 41;
        let cases = [
            ((-3.5, 60.5), Some(Shape::WResize)),
            ((222.5, 60.5), Some(Shape::EResize)),
            ((100.5, -header - 3.5), Some(Shape::NResize)),
            ((-3.5, -header - 3.5), Some(Shape::NwResize)),
            ((100.5, -header + 20.5), Some(Shape::Default)),
            ((100.5, -header + 1.5), Some(Shape::Default)),
            ((220.5, 60.5), Some(Shape::Default)),
            ((100.5, 60.5), None),
        ];
        for (p, want) in cases {
            bed.state.pointer_s = Some(p);
            assert_eq!(bed.state.frame_cursor(), want, "{p:?}");
        }
        // entering right on the west zone: the edge cursor first, then the
        // enter's X cursor, which must not replace it (the X cursor is made
        // a hidden one here, so that applying it always sends a set_cursor)
        let compositor = bed.state.compositor.clone().expect("a compositor");
        let surface = bed.state.surfaces.create(&compositor, &bed.qh, 0 as Window);
        bed.state.cursor = Some(super::super::CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 1,
            blank: true,
        });
        bed.state.pointer_s = Some((-3.5, 60.5));
        bed.state.edge_cursor = None;
        let before = bed.mutter.books().set_cursors.len();
        bed.state.update_edge_cursor();
        bed.state.apply_cursor();
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(
            books.cursor_shapes.last().copied(),
            Some((41, Shape::WResize as u32)),
            "the resize cursor"
        );
        assert_eq!(
            books.set_cursors.len(),
            before,
            "the X cursor did not replace it"
        );
        drop(books);
        // back over the content: the X client's cursor
        bed.state.pointer_s = Some((100.5, 60.5));
        bed.state.update_edge_cursor();
        bed.settle();
        assert!(
            bed.mutter.books().set_cursors.len() > before,
            "over the content the X cursor is back"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn configure_size_gives_the_x_window_w_by_h_minus_header_border_once() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_framed_with_border(&mut bed, 2);
        let header = bed.state.windows[&w].frame.header;
        assert_eq!(bed.state.windows[&w].border, 2);
        let states = TopStates::default();
        let c = Configured {
            window: w,
            size: (400, 300),
            states,
            before: false,
            asks: true,
        };
        bed.state.configure_size(&c, true);
        bed.settle();
        assert_eq!(
            bed.state.windows[&w].x_size(),
            (400, (300 - header) as u16),
            "UX-27: the configure geometry W x H gives X W x (H - header), border once"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn win_gravity_places_the_frame_at_map_as_mutter_would() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let header = i16::try_from(crate::xvfb::decor::HEADER_HEIGHT).expect("header fits i16");
        for (gravity, content_y) in [
            (1u32, 100 + header),  // NorthWest: the client's point is the frame's top-left
            (10, 100),             // Static: the client's point is the content's top-left
            (5, 100 + header / 2), // Center: the frame's middle is at the client's point
        ] {
            let w = unmapped_window(&bed, (50, 100, 220, 140));
            let mut hints = [0u32; 18];
            hints[0] = 1; // USPosition
            hints[17] = gravity;
            bed.client
                .change_property32(
                    PropMode::REPLACE,
                    w,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                )
                .unwrap();
            bed.client.sync().unwrap();
            bed.client.map_window(w).unwrap();
            bed.client.sync().unwrap();
            x11rb::protocol::composite::redirect_window(
                &bed.state.x,
                w,
                x11rb::protocol::composite::Redirect::MANUAL,
            )
            .unwrap()
            .check()
            .unwrap();
            bed.settle();
            bed.painted(w);
            bed.settle();
            let s = bed.state.windows.get(&w).expect("shown");
            assert_eq!(
                (s.x, s.y),
                (50, content_y),
                "gravity {gravity}: the visible frame is at 50,100, so the X content is {header} lower at most"
            );
            bed.client.unmap_window(w).unwrap();
            bed.settle();
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_press_four_pixels_inside_the_header_moves_it() {
        // U1's mapping: the header sits at the left margin and its buttons
        // are laid out on the content width, so a press 4 logical px inside
        // the header's left edge is the title bar (a move), not a button and
        // not a resize; R's header takes no press in its 4 leftmost columns
        // (README-margins.md: HL+0..3 do nothing, HL+4 moves)
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let toplevel = toplevel_of(&bed, w);
        // the press the pointer would deliver for a press at the surface
        // point (left + 3, header/2): the header's own x, the content's y
        assert!(bed.state.header_press(w, 1, 6, (3.5, -23.0)), "swallowed");
        assert!(
            bed.state.last_title_click.is_none(),
            "3 px inside: R's dead band, no move"
        );
        bed.state.header_press(w, 1, 7, (4.0, -23.0));
        assert!(
            bed.state.last_title_click.is_some(),
            "the press hit the title bar (a move), not a button or an edge"
        );
        bed.settle();
        assert_eq!(
            bed.mutter.books().moves,
            vec![toplevel],
            "one move, from the title bar only"
        );
        // and the close button still takes a press where it is drawn: find
        // it on the header's own width and press it there
        let s = &bed.state.windows[&w];
        let c = s.chrome.as_ref().unwrap();
        let m = bed.state.decor_metrics();
        let layout = c.state.layout.clone();
        let content_w = f64::from(s.width);
        let close_x = (0..usize::from(s.width))
            .map(|x| x as f64)
            .find(|&x| {
                crate::xvfb::decor::hit_button(&m, content_w, &layout, (x, 23.0))
                    == Some(crate::xvfb::decor::Button::Close)
            })
            .expect("the close button is on the header");
        let (_, lines) = crate::logcap::capture(|| {
            assert!(
                bed.state.header_press(w, 1, 8, (close_x, -23.0)),
                "the close button takes the press"
            );
        });
        assert!(
            lines
                .iter()
                .any(|(_, l)| l.contains("header: close button")),
            "the press reached the close button: {lines:?}"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn the_frame_extents_follow_the_frame() {
        // the EWMH frame extents the client sees (the header band only: the
        // invisible resize margins are not frame) stay consistent with the
        // frame the pointer maps against, through tiling and maximise
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let atom = bed.atom(b"_NET_FRAME_EXTENTS");
        let extents = |bed: &Bed, w| -> Option<Vec<u32>> {
            let r = bed
                .client
                .get_property(false, w, atom, AtomEnum::CARDINAL, 0, 4)
                .unwrap()
                .reply()
                .unwrap();
            if r.type_ == 0 {
                return None;
            }
            Some(r.value32().unwrap().collect())
        };
        let w = shown_framed(&mut bed);
        let want = [0u32, 0, crate::xvfb::decor::HEADER_HEIGHT as u32, 0];
        assert_eq!(
            extents(&bed, w),
            Some(want.to_vec()),
            "the framed window's extents are the header band"
        );
        assert_eq!(
            extents(&bed, w).unwrap()[2],
            bed.state.frame_x(bed.state.windows[&w].frame).header as u32,
            "the extents agree with the frame the pointer maps against"
        );
        // tiling a side keeps them (the tiled edge drops only the invisible
        // margin)
        bed.state.configure_states(
            w,
            TopStates {
                maximized: false,
                fullscreen: false,
                tiles: crate::xvfb::decor::TILE_LEFT,
                activated: true,
                resizing: false,
                suspended: false,
            },
            false,
            &bed.qh,
        );
        bed.settle();
        assert_eq!(
            extents(&bed, w),
            Some(want.to_vec()),
            "tiling keeps the extents"
        );
        assert_eq!(
            extents(&bed, w).unwrap()[2],
            bed.state.frame_x(bed.state.windows[&w].frame).header as u32,
            "the extents agree with the tiled frame"
        );
        // and the pointer maps the tiled edge consistently with the frame
        // the extents describe: no resize band where the frame has no margin
        let (ox, oy) = bed.state.windows[&w].frame.content_origin();
        // the pointer 2 surface px inside the west edge of the header band
        let hit = bed
            .state
            .frame_hit(w, (2.0 - f64::from(ox), 23.0 - f64::from(oy)));
        assert!(
            !matches!(hit, crate::xvfb::decor::Hit::Edge(_)),
            "no resize band on the tiled edge, as the frame's extents say: {hit:?}"
        );
        // maximising removes the frame: no extents
        let vert = bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT");
        let horz = bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ");
        bed.ask_state(w, 1, vert, horz);
        bed.settle();
        assert_eq!(
            extents(&bed, w),
            None,
            "a maximised window has no frame extents"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }
    /// The index of the newest commit of `surface` at `batch`.
    fn commit_at(books: &Books, surface: u32, batch: u64) -> Option<usize> {
        books
            .commits
            .iter()
            .rposition(|c| c.surface == surface && c.batch == batch)
    }

    #[test]
    fn chrome_goes_out_in_the_same_parent_commit_as_the_content_during_a_resize() {
        // V9: the header and shadow are synchronized subsurfaces, staged
        // before `try_paint`'s parent commit. Their buffers then apply in
        // that commit, not in an earlier or later one: during a resize the
        // header's right edge can no longer be at the new size while the
        // content still shows the old one.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let parent = s.surface.id().protocol_id();
        let header = s.chrome.as_ref().unwrap().surface.id().protocol_id();
        let shadow = s.chrome.as_ref().unwrap().shadow_surface.id().protocol_id();
        for (width, height) in [(260u32, 180u32), (180, 120), (300, 220)] {
            bed.resize(w, width, height);
            bed.settle();
            let books = bed.mutter.books();
            assert_eq!(books.errors, Vec::<String>::new());
            assert!(
                books.staged.is_empty(),
                "a synchronized subsurface commit waits for its parent: {:?}; recent: {:?}",
                books.staged,
                &books.commits[books.commits.len().saturating_sub(12)..]
            );
            let parent_idx = books
                .commits
                .iter()
                .rposition(|c| c.surface == parent && c.buffer.is_some())
                .expect("the content commit");
            let batch = books.commits[parent_idx].batch;
            let header_idx = commit_at(&books, header, batch)
                .unwrap_or_else(|| panic!("no header commit in the content's batch {batch}"));
            let shadow_idx = commit_at(&books, shadow, batch)
                .unwrap_or_else(|| panic!("no shadow commit in the content's batch {batch}"));
            assert!(
                header_idx < parent_idx,
                "{width}x{height}: header applied after the content ({header_idx} > {parent_idx})"
            );
            assert!(
                shadow_idx < parent_idx,
                "{width}x{height}: shadow applied after the content ({shadow_idx} > {parent_idx})"
            );
        }
    }

    #[test]
    fn a_header_only_repaint_commits_the_parent_without_an_ack() {
        // V9: a title change repaints only the header. Its synchronized
        // state still needs a parent commit; that commit must not carry the
        // pending configure's ack (the next content commit does).
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let parent = bed.state.windows[&w].surface.id().protocol_id();
        let header = bed.state.windows[&w]
            .chrome
            .as_ref()
            .unwrap()
            .surface
            .id()
            .protocol_id();
        let (batch_before, acks_before) = {
            let books = bed.mutter.books();
            (books.batch, books.acks.len())
        };
        bed.state.windows.get_mut(&w).unwrap().ack.configured(4242);
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"a new title",
            )
            .unwrap();
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert!(
            books.batch > batch_before,
            "the header-only repaint made no parent commit"
        );
        assert_eq!(
            books.acks.len(),
            acks_before,
            "a header-only commit acked a configure: {:?}",
            books.acks
        );
        let batch = books.batch;
        let parent_idx = commit_at(&books, parent, batch).expect("the header-only parent commit");
        let header_idx =
            commit_at(&books, header, batch).expect("the header commit in the parent's batch");
        assert!(
            header_idx < parent_idx,
            "the header was not applied by the parent commit"
        );
        assert!(
            books.staged.is_empty(),
            "the header commit stayed staged: {:?}",
            books.staged
        );
    }

    #[test]
    fn a_synchronized_chrome_commit_waits_for_the_parent_commit() {
        // V9 protocol order: both chrome subsurfaces are synchronized exactly
        // once at creation, and a header commit is cached, not applied, until
        // the parent commits (the fake models wl_subsurface as mutter does).
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let parent = s.surface.id().protocol_id();
        let header = s.chrome.as_ref().unwrap().surface.id().protocol_id();
        let shadow = s.chrome.as_ref().unwrap().shadow_surface.id().protocol_id();
        {
            let books = bed.mutter.books();
            for surface in [header, shadow] {
                let e = books
                    .subsurfaces
                    .values()
                    .find(|e| e.surface == surface)
                    .unwrap_or_else(|| panic!("no subsurface for surface {surface}"));
                assert!(e.sync, "surface {surface} is not synchronized");
                assert_eq!(
                    e.set_sync, 1,
                    "surface {surface} asked set_sync {0} times",
                    e.set_sync
                );
                assert_eq!(e.set_desync, 0, "surface {surface} asked set_desync");
            }
        }
        // a header-only repaint: its commit only stages the state
        bed.state
            .windows
            .get_mut(&w)
            .unwrap()
            .chrome
            .as_mut()
            .unwrap()
            .dirty = true;
        let before = bed.mutter.books().commits.len();
        assert!(bed.state.paint_chrome(w), "the header paint was staged");
        // send the chrome surfaces' own commits (they stage, not apply)
        bed.wl.flush().unwrap();
        bed.queue.roundtrip(&mut bed.state).unwrap();
        {
            let books = bed.mutter.books();
            assert_eq!(
                books.commits.len(),
                before,
                "a synchronized chrome state was applied without its parent"
            );
            assert!(
                books.staged.iter().any(|c| c.surface == header),
                "the header commit was not cached: {:?}",
                books.staged
            );
            assert!(
                !books.commits[before..].iter().any(|c| c.surface == header),
                "the header state went out before the parent's commit"
            );
        }
        // the parent's commit applies it, in the parent's batch and before
        // the parent commit itself
        bed.state.windows[&w].surface.commit();
        bed.wl.flush().unwrap();
        bed.queue.roundtrip(&mut bed.state).unwrap();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert!(
            books.staged.is_empty(),
            "staged after the parent: {:?}",
            books.staged
        );
        let parent_idx = books
            .commits
            .iter()
            .rposition(|c| c.surface == parent)
            .expect("the parent commit");
        let batch = books.commits[parent_idx].batch;
        let header_idx =
            commit_at(&books, header, batch).expect("the header in the parent's batch");
        assert!(
            header_idx < parent_idx,
            "the header applied after its parent"
        );
    }

    #[test]
    fn hide_destroys_the_toplevel_role_before_the_chrome() {
        // V9: GNOME's close animation plays on the toplevel role; the header
        // (and shadow) must still exist when the role is destroyed, and the
        // wl_surfaces stay until that destruction is committed.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let role = match &s.role {
            Role::Toplevel(t) => t.id().protocol_id(),
            Role::Popup { popup, .. } => popup.id().protocol_id(),
            Role::Screen { toplevel, .. } => toplevel.id().protocol_id(),
        };
        let parent = s.surface.id().protocol_id();
        let header = s.chrome.as_ref().unwrap().surface.id().protocol_id();
        let shadow = s.chrome.as_ref().unwrap().shadow_surface.id().protocol_id();
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        let at = |id: u32| {
            books
                .destroys
                .iter()
                .position(|d| *d == id)
                .unwrap_or_else(|| panic!("{id} was not destroyed: {:?}", books.destroys))
        };
        let (role_at, parent_at, header_at, shadow_at) =
            (at(role), at(parent), at(header), at(shadow));
        assert!(
            role_at < header_at,
            "the header went before the toplevel role: {:?}",
            books.destroys
        );
        assert!(
            role_at < shadow_at,
            "the shadow went before the toplevel role: {:?}",
            books.destroys
        );
        assert!(
            role_at < parent_at,
            "the wl_surface went before the toplevel role: {:?}",
            books.destroys
        );
        assert!(
            parent_at > header_at && parent_at > shadow_at,
            "the parent wl_surface went before its subsurfaces' surfaces: parent {parent}@{parent_at}, header {header}@{header_at}, shadow {shadow}@{shadow_at}, role {role}@{role_at}: {:?}",
            books.destroys
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_header_overlaps_the_content_by_one_logical_row_at_125_percent() {
        // V9: at 125 % the compositor samples the header/content boundary
        // half a physical pixel off. The header gains one logical row, drawn
        // in header pixels, so the wallpaper cannot bleed through the seam.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 2);
        set_monitor_scale(&mut bed, 1.25);
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let header = s.chrome.as_ref().unwrap().surface.id().protocol_id();
        let commit = buffer_commit(&bed, header);
        let header_logical = s.frame.header + 1;
        assert_eq!(
            commit.destination,
            Some((i32::from(s.width) / 2, header_logical)),
            "the header's destination covers the overlap row"
        );
        assert_eq!(
            commit.buffer,
            Some((i32::from(s.width), header_logical * 2)),
            "the overlap row is painted at S = 2"
        );
        // the last physical row (the overlap) is header pixels, not transparent
        let c = s.chrome.as_ref().unwrap();
        let b = c.buffers.as_ref().unwrap();
        let id = commit.buffer_id.expect("a header buffer");
        let i = (0..2)
            .find(|&i| b.buffers[i].id().protocol_id() == id)
            .expect("the attached header buffer's index");
        // SAFETY: `map` is the mmap of `len` bytes made in `pixel_buffers`,
        // and `i < 2`, so the slice is inside it
        let px = unsafe { std::slice::from_raw_parts(b.map.add(b.slot(i)), b.capacity) };
        let stride = usize::from(b.width) * 4;
        let row = &px[(usize::from(b.height) - 1) * stride..][..stride];
        assert!(
            row.chunks_exact(4).all(|p| p[3] != 0),
            "the overlap row is transparent (the wallpaper would show)"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// The newest commit of `surface` that attached a buffer.
    fn buffer_commit(bed: &Bed, surface: u32) -> Commit {
        bed.mutter
            .books()
            .commits
            .iter()
            .rev()
            .find(|c| c.surface == surface && c.buffer.is_some())
            .cloned()
            .unwrap_or_else(|| panic!("no buffer commit on surface {surface}"))
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn every_committed_buffer_is_its_viewport_destination_times_s() {
        // V6: an odd X size at S >= 2 used to leave the buffer one physical
        // pixel short of destination x S, so mutter sampled it LINEAR. Every
        // buffer now covers its destination exactly, odd and even, at 1x, 2x
        // and 3x.
        for scale in [1u32, 2, 3] {
            for (w, h) in [(220u16, 140u16), (101, 77), (1, 1), (425, 383)] {
                let Some(mut bed) = Bed::new(true, []) else {
                    eprintln!("skipped: no Xvfb here");
                    return;
                };
                set_sync_scale(&mut bed, scale);
                let win = bed.window((20, 20, w, h), false, &[]);
                bed.settle();
                x11rb::protocol::composite::redirect_window(
                    &bed.state.x,
                    win,
                    x11rb::protocol::composite::Redirect::MANUAL,
                )
                .unwrap()
                .check()
                .unwrap();
                bed.painted(win);
                bed.settle();
                bed.state.paint(win);
                bed.settle();
                let surface = bed.state.windows[&win].surface.id().protocol_id();
                let c = buffer_commit(&bed, surface);
                let destination = c
                    .destination
                    .expect("a shown window at S has a viewport destination");
                assert_eq!(
                    c.buffer,
                    Some((destination.0 * scale as i32, destination.1 * scale as i32)),
                    "S = {scale}, {w}x{h}: buffer {:?}, destination {destination:?}",
                    c.buffer
                );
                assert_eq!(
                    c.buffer.unwrap().0 % scale as i32,
                    0,
                    "S = {scale}, {w}x{h}: the buffer is a whole number of destination pixels"
                );
                assert_eq!(c.buffer.unwrap().1 % scale as i32, 0);
            }
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_popup_at_an_odd_negative_offset_floors_and_maps_its_first_row_back() {
        // V6: offsets used to truncate toward zero, so a popup 1 X px left of
        // its parent (logical -0.5 at S = 2) was positioned at logical 0 and
        // a click one row down missed the item. The floor rule puts it at
        // -1, and the compositor's configure moves the X window onto that
        // integer cover, from where the first row maps back exactly.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 2);
        let parent = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        bed.painted(parent);
        bed.settle();
        // one X pixel left of and one below the parent's content origin:
        // (-1, +1) X px is (-0.5, +0.5) logical at S = 2
        let menu = bed.window((19, 21, 100, 60), true, &[]);
        bed.settle();
        assert_eq!(bed.parent_of(menu), Some(parent));
        let at = match bed.state.windows[&menu].role {
            Role::Popup { at, .. } => at,
            _ => panic!("not a popup"),
        };
        assert_eq!(at, (-1, 0), "the odd negative offset is floored");
        let books = bed.mutter.books();
        let spec = books.popups.last().expect("the menu's positioner");
        assert_eq!(spec.offset, (-1, 0), "the positioner offset is floored");
        assert_eq!(spec.anchor_rect, (0, 0, 1, 1));
        drop(books);
        // The compositor places the popup at `at`; that is the X integer
        // cover of the client's corner, one X pixel left of the parent.
        let placed = (20 + at.0 * 2, 20 + at.1 * 2);
        assert_eq!(placed, (18, 20));
        // A click at the surface-local centre of its first X row maps back to
        // that row's X pixel centre through the pointer's own conversion.
        {
            let s = bed.state.windows.get_mut(&menu).unwrap();
            (s.x, s.y) = (placed.0 as i16, placed.1 as i16);
        }
        let surface_local = (0.25, 0.25);
        let desk = bed
            .state
            .to_desk(menu, surface_local.0, surface_local.1)
            .unwrap();
        let back = crate::xvfb::selfdrag::root_position(desk, bed.state.screen, 2.0);
        assert_eq!(
            back,
            (placed.0 as i16, placed.1 as i16),
            "the first item's X row maps back exactly"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_shadow_is_painted_in_x_pixels_with_a_logical_destination_at_scale_2() {
        // V6: the shadow used to be a 1x buffer with no viewport, so its ring
        // was resampled and twice too thin at S = 2. It is now painted at S
        // in X pixels and shown through a viewport at the logical size.
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 2);
        let w = shown_framed(&mut bed);
        let s = &bed.state.windows[&w];
        let (sx, sy) = bed.state.surface_x(s.frame, (s.width, s.height));
        let (lw, lh) = bed.state.logical_size(i32::from(sx), i32::from(sy));
        let logical = crate::xvfb::decor::shadow_size((
            u16::try_from(lw).unwrap(),
            u16::try_from(lh).unwrap(),
        ));
        let c = s.chrome.as_ref().unwrap();
        let b = c.shadow_buffers.as_ref().unwrap();
        assert_eq!(
            (b.width, b.height),
            (logical.0 * 2, logical.1 * 2),
            "the shadow buffer is the logical shadow box in X pixels"
        );
        let surface = c.shadow_surface.id().protocol_id();
        let commit = buffer_commit(&bed, surface);
        assert_eq!(
            commit.buffer,
            Some((i32::from(b.width), i32::from(b.height)))
        );
        assert_eq!(
            commit.destination,
            Some((i32::from(logical.0), i32::from(logical.1))),
            "the shadow's viewport destination is the logical shadow box"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn padding_pixels_are_transparent_and_the_opaque_region_is_the_content() {
        // V6: an unframed depth-24 window whose odd X size needs padding
        // becomes Argb8888; the pad is (0,0,0,0), the content is opaque, and
        // the opaque region is the content (logical), not the padded cover.
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 2);
        let (cw, ch) = (101u16, 77u16);
        let w = bed.window((20, 20, cw, ch), false, &[]);
        bed.settle();
        x11rb::protocol::composite::redirect_window(
            &bed.state.x,
            w,
            x11rb::protocol::composite::Redirect::MANUAL,
        )
        .unwrap()
        .check()
        .unwrap();
        bed.painted(w);
        bed.settle();
        bed.state.paint(w);
        bed.settle();
        let s = &bed.state.windows[&w];
        let b = s.buffers.as_ref().unwrap();
        assert_eq!(
            (b.width, b.height),
            (102, 78),
            "the odd content is padded to a multiple of S"
        );
        let surface = s.surface.id().protocol_id();
        let commit = buffer_commit(&bed, surface);
        let id = commit.buffer_id.expect("a buffer");
        let i = (0..2)
            .find(|&i| b.buffers[i].id().protocol_id() == id)
            .expect("the attached buffer's index");
        let size = b.capacity;
        // SAFETY: `map` is the mmap of `len` bytes made in `try_paint`, and
        // `i < 2`, so the slice is inside it
        let px = unsafe { std::slice::from_raw_parts(b.map.add(b.slot(i)), size) };
        let stride = usize::from(b.width) * 4;
        for y in 0..usize::from(ch) {
            for x in usize::from(cw)..usize::from(b.width) {
                assert_eq!(
                    &px[y * stride + x * 4..][..4],
                    [0, 0, 0, 0],
                    "right padding at ({x}, {y}) is transparent"
                );
            }
        }
        for y in usize::from(ch)..usize::from(b.height) {
            assert!(
                px[y * stride..(y + 1) * stride].iter().all(|&v| v == 0),
                "bottom padding row {y} is transparent"
            );
        }
        assert_eq!(px[3], 0xff, "the real content's first pixel is opaque");
        assert_eq!(
            commit.opaque,
            Some(vec![(0, 0, i32::from(cw) / 2, i32::from(ch) / 2)]),
            "the opaque region is the content, not the padding"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_input_shape_becomes_the_surface_input_region_at_scale_2() {
        use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
        use x11rb::protocol::xproto::{ClipOrdering, Rectangle};

        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 2);
        let w = bed.window((20, 20, 101, 77), false, &[]);
        bed.client
            .shape_rectangles(
                SO::SET,
                SK::INPUT,
                ClipOrdering::UNSORTED,
                w,
                0,
                0,
                &[
                    Rectangle {
                        x: 1,
                        y: 3,
                        width: 4,
                        height: 5,
                    },
                    Rectangle {
                        x: 51,
                        y: 41,
                        width: 20,
                        height: 10,
                    },
                ],
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.sync().unwrap();
        redirect(&bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        let s = &bed.state.windows[&w];
        let surface = s.surface.id().protocol_id();
        let commit = buffer_commit(&bed, surface);
        assert_eq!(
            commit.input,
            Some(vec![(0, 1, 3, 3), (25, 20, 11, 6)]),
            "the input shape is the surface input region in logical coordinates, rounded outward"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// A plain (unframed) window, shown and settled, with its buffers ready.
    fn shown_plain(bed: &mut Bed, width: u16, height: u16) -> Window {
        let w = bed.window((20, 20, width, height), false, &[]);
        bed.client.sync().unwrap();
        redirect(bed, w);
        bed.settle();
        bed.painted(w);
        bed.settle();
        assert!(bed.state.windows[&w].buffers.is_some());
        w
    }

    /// Fills both content slots from the same unchanged X content (two
    /// no-change frames), so a following damage frame is a partial update;
    /// no damage has to be carried between them.
    fn warm_both(bed: &mut Bed, w: Window) {
        bed.damaged(w);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        if let Some(b) = bed
            .state
            .windows
            .get_mut(&w)
            .and_then(|s| s.buffers.as_mut())
        {
            b.pending = [Vec::new(), Vec::new()];
        }
    }

    /// Compares two attached frames, reporting the first differing pixel
    /// instead of dumping thousands of bytes.
    fn assert_same_bytes(a: &[u8], b: &[u8], ctx: &str) {
        assert_eq!(a.len(), b.len(), "{ctx}: lengths differ");
        if let Some(i) = a.iter().zip(b).position(|(x, y)| x != y) {
            let o = i / 4 * 4;
            panic!(
                "{ctx}: first diff at byte {i} (pixel {}): {:02x?} vs {:02x?}",
                i / 4,
                &a[o..o + 4],
                &b[o..o + 4]
            );
        }
    }

    /// The bytes of the buffer the last commit of `w` attached.
    fn attached_bytes(bed: &Bed, w: Window) -> Vec<u8> {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let commit = buffer_commit(bed, surface);
        let buffer = commit.buffer_id.expect("the commit's buffer");
        let b = bed.state.windows[&w].buffers.as_ref().unwrap();
        let i = (0..2)
            .find(|&i| b.buffers[i].id().protocol_id() == buffer)
            .expect("the attached buffer's slot");
        // SAFETY: `i < 2` and the slot is `frame` bytes inside the mapping.
        unsafe { std::slice::from_raw_parts(b.map.add(b.slot(i)), b.frame) }.to_vec()
    }

    /// Draws `rects` into `w` with one GC.
    fn fill_rects(bed: &Bed, w: Window, gc: u32, rects: &[(i16, i16, u16, u16)]) {
        use x11rb::protocol::xproto::Rectangle;
        let rects: Vec<Rectangle> = rects
            .iter()
            .map(|&(x, y, width, height)| Rectangle {
                x,
                y,
                width,
                height,
            })
            .collect();
        bed.client.poly_fill_rectangle(w, gc, &rects).unwrap();
    }

    fn one_damaged_rectangle_copies_and_damages_only_that_rectangle_body(render: bool) {
        use x11rb::protocol::xproto::CreateGCAux;
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = shown_plain(&mut bed, 200, 150);
        force_path(&mut bed, w, render);
        let since = buffer_commit_count(&bed, w);
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x00ff00))
            .unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        warm_both(&mut bed, w);
        bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
        fill_rects(&bed, w, gc, &[(30, 40, 7, 5)]);
        bed.settle();
        let stats = bed.state.paint_stats;
        assert_eq!(stats.image_requests, 1, "one GetImage for one rectangle");
        assert_eq!(
            stats.image_bytes,
            7 * 5 * 4,
            "only the damaged rectangle is read"
        );
        assert!(
            stats.damage_area <= 2 * stats.x_damage_area,
            "wl_surface damage {} > 2 x X damage {}",
            stats.damage_area,
            stats.x_damage_area
        );
        assert_frames_on_path(&mut bed, w, render, since);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn one_damaged_rectangle_copies_and_damages_only_that_rectangle() {
        for render in [false, true] {
            one_damaged_rectangle_copies_and_damages_only_that_rectangle_body(render);
        }
    }

    fn seventeen_damage_rectangles_become_one_bounding_box_body(render: bool) {
        use x11rb::protocol::xproto::CreateGCAux;
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = shown_plain(&mut bed, 240, 200);
        force_path(&mut bed, w, render);
        let since = buffer_commit_count(&bed, w);
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0xff00ff))
            .unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        warm_both(&mut bed, w);
        bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
        let rects: Vec<(i16, i16, u16, u16)> = (0..17)
            .map(|n| {
                let x = 4 + (n % 6) as i16 * 30;
                let y = 4 + (n / 6) as i16 * 30;
                (x, y, 3, 3)
            })
            .collect();
        fill_rects(&bed, w, gc, &rects);
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        // X's damage reports below collapse this fill to one rectangle here,
        // so drive the same 17 disjoint rectangles the reverse thread reads
        // from a fragmented XFIXES region through its coalescing.
        let mut damage: Vec<crate::xvfb::reverse::frame::DamageRect> = rects
            .iter()
            .map(|&(x, y, width, height)| {
                (
                    i32::from(x),
                    i32::from(y),
                    i32::from(width),
                    i32::from(height),
                )
            })
            .collect();
        crate::xvfb::reverse::frame::coalesce_damage(&mut damage);
        let s = bed.state.windows.get_mut(&w).unwrap();
        s.damage_rects = damage;
        s.dirty = true;
        bed.state.paint(w);
        assert_eq!(
            bed.state.paint_stats.image_requests, 1,
            "17 X rectangles are one bounding box"
        );
        assert_frames_on_path(&mut bed, w, render, since);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn seventeen_damage_rectangles_become_one_bounding_box() {
        for render in [false, true] {
            seventeen_damage_rectangles_become_one_bounding_box_body(render);
        }
    }

    fn five_hundred_damage_frames_over_two_buffers_never_leave_a_stale_tile_body(render: bool) {
        use x11rb::protocol::xproto::{CreateGCAux, ImageFormat};
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (width, height) = (160u16, 120u16);
        let w = shown_plain(&mut bed, width, height);
        force_path(&mut bed, w, render);
        let since = buffer_commit_count(&bed, w);
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0xffffff))
            .unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        warm_both(&mut bed, w);
        let reference = |bed: &Bed| {
            bed.client
                .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, width, height, !0)
                .unwrap()
                .reply()
                .unwrap()
                .data
        };
        assert_eq!(attached_bytes(&bed, w), reference(&bed), "the first frame");
        let mut seed = 0x1234_5678u32;
        for frame in 0..500u32 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = 1 + (seed >> 30) as usize;
            let mut rects = Vec::with_capacity(n);
            for k in 0..n {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let bw = 1 + ((seed >> 8) % 24) as u16;
                let bh = 1 + ((seed >> 16) % 18) as u16;
                let x = ((seed >> 4) % u32::from(width - bw)) as i16;
                let y = ((seed >> 12) % u32::from(height - bh)) as i16;
                rects.push((x, y, bw, bh));
                if k == 0 {
                    bed.client
                        .change_gc(
                            gc,
                            &x11rb::protocol::xproto::ChangeGCAux::new()
                                .foreground(frame.wrapping_mul(2_654_435_761) | 1),
                        )
                        .unwrap();
                }
            }
            fill_rects(&bed, w, gc, &rects);
            bed.settle();
            assert_eq!(
                attached_bytes(&bed, w),
                reference(&bed),
                "frame {frame}: the attached buffer is the full reference"
            );
        }
        assert_frames_on_path(&mut bed, w, render, since);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// A window of `depth` (24 via CopyFromParent, or 32 with a matching
    /// visual), shown and settled, with its buffers ready.
    fn shown_depth(bed: &mut Bed, depth: u8, width: u16, height: u16) -> Window {
        let id = bed.client.generate_id().unwrap();
        let root = bed.root;
        let (depth_arg, visual, aux_extra) = if depth == 32 {
            let v = bed
                .client
                .setup()
                .roots
                .iter()
                .flat_map(|r| r.allowed_depths.iter())
                .find(|d| d.depth == 32)
                .and_then(|d| d.visuals.first())
                .map(|v| v.visual_id)
                .expect("a 32-bit visual");
            let cmap = bed.client.generate_id().unwrap();
            bed.client
                .create_colormap(x11rb::protocol::xproto::ColormapAlloc::NONE, cmap, root, v)
                .unwrap()
                .check()
                .unwrap();
            let bp = bed.client.generate_id().unwrap();
            bed.client
                .create_pixmap(32, bp, root, 1, 1)
                .unwrap()
                .check()
                .unwrap();
            (32, v, (cmap, bp))
        } else {
            (0, 0, (0, 0))
        };
        bed.client
            .create_window(
                depth_arg,
                id,
                root,
                20,
                20,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &CreateWindowAux::new()
                    .colormap(aux_extra.0)
                    .border_pixmap(aux_extra.1)
                    .background_pixmap(aux_extra.1),
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.map_window(id).unwrap();
        bed.client.sync().unwrap();
        redirect(bed, id);
        bed.settle();
        bed.painted(id);
        bed.settle();
        assert!(bed.state.windows[&id].buffers.is_some());
        id
    }

    /// Forces one window onto the CPU or RENDER copy path, for its buffers
    /// now and for every later choice (`render_choice` at a reallocation or
    /// a content change), and zeroes its frame counters.
    fn force_path(bed: &mut Bed, w: Window, render: bool) {
        let s = bed.state.windows.get_mut(&w).expect("shown");
        s.force_render = Some(render);
        s.render_frames = 0;
        s.mask_frames = 0;
        let b = s.buffers.as_mut().expect("the window has buffers");
        b.render = render;
    }

    /// How many frames of `w` took the RENDER path, and how many of those
    /// sent a corner-mask composite.
    fn render_counts(bed: &Bed, w: Window) -> (u64, u64) {
        let s = &bed.state.windows[&w];
        (s.render_frames, s.mask_frames)
    }

    /// How many commits on `w`'s surface carried a buffer (each frame
    /// attaches one).
    fn buffer_commit_count(bed: &Bed, w: Window) -> usize {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.mutter
            .books()
            .commits
            .iter()
            .filter(|c| c.surface == surface && c.buffer.is_some())
            .count()
    }

    /// Every frame `w` committed since `since` (its buffer commits then, right
    /// after `force_path`) took the RENDER path when `render`, none otherwise.
    fn assert_frames_on_path(bed: &mut Bed, w: Window, render: bool, since: usize) {
        // the fake reads the last commit (a test may paint without a settle)
        bed.queue.roundtrip(&mut bed.state).unwrap();
        let frames = (buffer_commit_count(bed, w) - since) as u64;
        assert!(frames > 0, "no frame was committed (render {render})");
        let want = if render { frames } else { 0 };
        assert_eq!(
            render_counts(bed, w).0,
            want,
            "RENDER frames of the {frames} committed (render {render})"
        );
    }

    fn fill_colored(bed: &Bed, w: Window, gc: u32, rects: &[(i16, i16, u16, u16)], color: u32) {
        bed.client
            .change_gc(
                gc,
                &x11rb::protocol::xproto::ChangeGCAux::new().foreground(color),
            )
            .unwrap();
        fill_rects(bed, w, gc, rects);
    }

    #[test]
    fn five_hundred_damage_frames_over_two_buffers_never_leave_a_stale_tile() {
        for render in [false, true] {
            five_hundred_damage_frames_over_two_buffers_never_leave_a_stale_tile_body(render);
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn both_copy_paths_produce_identical_bytes() {
        struct Case {
            depth: u8,
            framed: bool,
            size: (u16, u16),
            scale: u32,
        }
        let cases = [
            Case {
                depth: 24,
                framed: true,
                size: (220, 140),
                scale: 1,
            },
            Case {
                depth: 24,
                framed: true,
                size: (220, 140),
                scale: 2,
            },
            Case {
                depth: 32,
                framed: true,
                size: (220, 140),
                scale: 1,
            },
            Case {
                depth: 32,
                framed: true,
                size: (220, 140),
                scale: 2,
            },
            Case {
                depth: 24,
                framed: false,
                size: (101, 77),
                scale: 2,
            },
            Case {
                depth: 24,
                framed: false,
                size: (160, 120),
                scale: 1,
            },
            Case {
                depth: 24,
                framed: false,
                size: (160, 120),
                scale: 2,
            },
        ];
        for c in cases {
            let Some(mut bed) = (if c.framed {
                framed_bed(true)
            } else {
                Bed::new(true, []).or_else(|| {
                    eprintln!("skipped: no Xvfb here");
                    None
                })
            }) else {
                return;
            };
            set_sync_scale(&mut bed, c.scale);
            let cpu = shown_depth(&mut bed, c.depth, c.size.0, c.size.1);
            let render = shown_depth(&mut bed, c.depth, c.size.0, c.size.1);
            force_path(&mut bed, cpu, false);
            force_path(&mut bed, render, true);
            let since = buffer_commit_count(&bed, render);
            let gcs = [
                bed.client.generate_id().unwrap(),
                bed.client.generate_id().unwrap(),
            ];
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                bed.client
                    .create_gc(gc, w, &x11rb::protocol::xproto::CreateGCAux::new())
                    .unwrap();
            }
            let (cw, ch) = {
                let s = &bed.state.windows[&cpu];
                (s.width, s.height)
            };
            // the first frame after a full drawing
            let all = [(0, 0, cw, ch)];
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                let color = if c.depth == 32 {
                    0xff_33_66_99
                } else {
                    0x0033_6699
                };
                fill_colored(&bed, w, gc, &all, color);
            }
            bed.settle();
            assert_same_bytes(
                &attached_bytes(&bed, cpu),
                &attached_bytes(&bed, render),
                &format!("first frame: depth {} framed {}", c.depth, c.framed),
            );
            let mut seed = 0x9e37_79b9u32;
            for frame in 0..300u32 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let n = 1 + (seed >> 30) as usize;
                let mut rects = Vec::with_capacity(n + 2);
                // the bottom corner squares, seeded
                rects.push((0, ch as i16 - 1, 1, 1));
                rects.push((cw as i16 - 1, ch as i16 - 1, 1, 1));
                for _ in 0..n {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let rw = 1 + ((seed >> 8) % 20) as u16;
                    let rh = 1 + ((seed >> 16) % 16) as u16;
                    let x = ((seed >> 4) % u32::from(cw - rw)) as i16;
                    let y = ((seed >> 12) % u32::from(ch - rh)) as i16;
                    rects.push((x, y, rw, rh));
                }
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let color = if c.depth == 32 {
                    // every channel <= 0x7f, alpha >= 0x80: premultiplied
                    let a = 0x80 | ((seed >> 24) & 0x7f);
                    (a << 24) | (seed & 0x007f_7f7f)
                } else {
                    seed & 0x00ff_ffff
                };
                for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                    fill_colored(&bed, w, gc, &rects, color);
                }
                bed.settle();
                assert_same_bytes(
                    &attached_bytes(&bed, cpu),
                    &attached_bytes(&bed, render),
                    &format!(
                        "frame {frame}: depth {} framed {} S {}",
                        c.depth, c.framed, c.scale
                    ),
                );
            }
            // every one of the RENDER window's 301 frames took that path (a
            // silent CPU fallback would compare the CPU with itself)
            let ctx = format!("depth {} framed {} S {}", c.depth, c.framed, c.scale);
            let committed = buffer_commit_count(&bed, render) - since;
            assert_eq!(committed, 301, "{ctx}: the RENDER window's frames");
            let (frames, masked) = render_counts(&bed, render);
            assert_eq!(frames, committed as u64, "{ctx}: RENDER frames");
            assert_eq!(render_counts(&bed, cpu), (0, 0), "{ctx}: the CPU window");
            if c.framed {
                assert!(masked > 0, "{ctx}: corner-mask frames");
            } else {
                assert_eq!(masked, 0, "{ctx}: an unframed window has no corners");
            }
            // At the end of each framed equality case, force a full frame on
            // the RENDER window and verify the bytes match the incremental
            // result.  This catches a bug both paths share.
            if c.framed {
                let incremental = attached_bytes(&bed, render);
                let before = buffer_commit_count(&bed, render);
                {
                    let s = bed.state.windows.get_mut(&render).expect("shown");
                    if let Some(b) = s.buffers.as_mut() {
                        b.ready = [false; 2];
                        b.cleared = [false; 2];
                        b.last_slot = None;
                        b.pending = [Vec::new(), Vec::new()];
                    }
                    s.damage_rects = Vec::new();
                    s.dirty = true;
                }
                bed.settle();
                // attached_bytes reads the last committed slot: the forced
                // frame must really be a new RENDER commit
                assert_eq!(
                    buffer_commit_count(&bed, render),
                    before + 1,
                    "{ctx}: the forced full frame was committed"
                );
                assert_eq!(
                    render_counts(&bed, render).0,
                    frames + 1,
                    "{ctx}: the forced full frame went through RENDER"
                );
                assert_same_bytes(
                    &incremental,
                    &attached_bytes(&bed, render),
                    &format!("full frame after 300 damage frames: {ctx}"),
                );
            }
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    /// Two overlapping damage rectangles over a bottom corner, taken as two
    /// DamageNotifys while a frame is in flight, then released.  The CPU path
    /// used to round those corner pixels twice (`b*m*m`); RENDER's SRC
    /// composites are idempotent.  Normalising the rectangles to disjoint
    /// ones in `try_paint` keeps the two paths byte-identical and equal to a
    /// forced full frame.  Mutation: remove `normalize_damage_rects` from
    /// `try_paint`.
    #[cfg(feature = "gnome")]
    #[test]
    fn overlapping_damage_rects_do_not_double_round_corners() {
        for scale in [1u32, 2] {
            let Some(mut bed) = framed_bed(true) else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            set_sync_scale(&mut bed, scale);
            let cpu = shown_depth(&mut bed, 24, 220, 140);
            let render = shown_depth(&mut bed, 24, 220, 140);
            force_path(&mut bed, cpu, false);
            force_path(&mut bed, render, true);
            let since = buffer_commit_count(&bed, render);
            let gcs = gcs_for(&bed, [cpu, render]);
            bed.client.sync().unwrap();
            bed.settle();
            // base frame: the corner squares are painted and rounded once
            let (cw, ch) = {
                let s = &bed.state.windows[&cpu];
                (s.width, s.height)
            };
            let all = [(0, 0, cw, ch)];
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                fill_colored(&bed, w, gc, &all, 0x0033_6699);
            }
            bed.settle();
            assert_same_bytes(
                &attached_bytes(&bed, cpu),
                &attached_bytes(&bed, render),
                "overlapping damage: base frame",
            );
            // a frame is in flight: the paints below wait for its callback
            bed.state.windows.get_mut(&cpu).unwrap().frame_pending = true;
            bed.state.windows.get_mut(&render).unwrap().frame_pending = true;
            // two overlapping fills over the bottom-right corner square
            // (r = 15, so the square is at (cw-15, ch-15))
            let rect1 = (cw as i16 - 20, ch as i16 - 20, 20, 20);
            let rect2 = (cw as i16 - 15, ch as i16 - 15, 15, 15);
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                fill_colored(&bed, w, gc, &[rect1], 0x0033_6699);
                bed.client.sync().unwrap();
                bed.state.x.sync().unwrap();
                bed.turn();
                fill_colored(&bed, w, gc, &[rect2], 0x00ff_00ff);
                bed.client.sync().unwrap();
                bed.state.x.sync().unwrap();
                bed.turn();
            }
            // the callback comes: the next frame paints what is pending
            for w in [cpu, render] {
                let s = bed.state.windows.get_mut(&w).unwrap();
                s.frame_pending = false;
                s.dirty = true;
            }
            bed.state.paint(cpu);
            bed.state.paint(render);
            bed.settle();
            assert_same_bytes(
                &attached_bytes(&bed, cpu),
                &attached_bytes(&bed, render),
                &format!("overlapping damage: S {scale}"),
            );
            // force a full frame on the RENDER window: the incremental
            // result must equal a clean full paint
            let incremental = attached_bytes(&bed, render);
            {
                let s = bed.state.windows.get_mut(&render).expect("shown");
                if let Some(b) = s.buffers.as_mut() {
                    b.ready = [false; 2];
                    b.cleared = [false; 2];
                    b.last_slot = None;
                    b.pending = [Vec::new(), Vec::new()];
                }
                s.damage_rects = Vec::new();
                s.dirty = true;
            }
            bed.settle();
            assert_same_bytes(
                &incremental,
                &attached_bytes(&bed, render),
                &format!("overlapping damage: full frame after S {scale}"),
            );
            // the RENDER window really took that path (a silent CPU fallback
            // would compare the CPU with itself)
            let committed = buffer_commit_count(&bed, render) - since;
            let (frames, masked) = render_counts(&bed, render);
            assert_eq!(frames, committed as u64, "S {scale}: RENDER frames");
            assert!(masked > 0, "S {scale}: corner-mask frames");
            assert_eq!(
                render_counts(&bed, cpu),
                (0, 0),
                "S {scale}: the CPU window"
            );
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    /// A direct retile from tiled-left to tiled-right at the same size (the
    /// same buffer, no realloc) must clear the moved margin and damage the
    /// whole buffer once, on both copy paths.  Mutation MA: compare/store the
    /// size alone in the reset block; (b), (c) or (d) fails.  Mutation MB: drop
    /// `|| b.whole_damage` at the framed damage site; (e) fails.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_retile_inside_the_same_buffer_clears_and_damages_the_whole_buffer() {
        for scale in [1u32, 2] {
            for pending in [false, true] {
                retile_same_buffer_case(scale, pending);
            }
        }
    }

    #[cfg(feature = "gnome")]
    fn retile_same_buffer_case(scale: u32, pending: bool) {
        use crate::xvfb::decor::{RESIZE_MARGIN, TILE_BOTTOM, TILE_LEFT, TILE_RIGHT, TILE_TOP};
        let Some(mut bed) = framed_bed(true) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, scale);
        let cpu = shown_depth(&mut bed, 24, 220, 140);
        let render = shown_depth(&mut bed, 24, 220, 140);
        force_path(&mut bed, cpu, false);
        force_path(&mut bed, render, true);
        let gcs = gcs_for(&bed, [cpu, render]);
        bed.client.sync().unwrap();
        bed.settle();

        let left = TILE_LEFT | TILE_TOP | TILE_BOTTOM;
        let right = TILE_RIGHT | TILE_TOP | TILE_BOTTOM;
        for w in [cpu, render] {
            bed.state.configure_states(
                w,
                TopStates {
                    tiles: left,
                    activated: true,
                    ..Default::default()
                },
                false,
                &bed.qh,
            );
        }
        bed.settle();
        for w in [cpu, render] {
            bed.painted(w);
        }
        bed.settle();

        let (cw, ch) = {
            let s = &bed.state.windows[&cpu];
            (s.width, s.height)
        };
        let all = [(0, 0, cw, ch)];
        for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
            fill_colored(&bed, w, gc, &all, 0x0033_6699);
        }
        bed.settle();
        // fill the other slot: a full frame with no new damage
        for w in [cpu, render] {
            bed.state.windows.get_mut(&w).unwrap().dirty = true;
        }
        bed.settle();
        for w in [cpu, render] {
            let b = bed.state.windows[&w].buffers.as_ref().unwrap();
            assert!(
                b.ready[0] && b.ready[1],
                "S {scale} pending {pending}: both slots hold a frame"
            );
        }

        let dims = {
            let b = bed.state.windows[&cpu].buffers.as_ref().unwrap();
            (b.width, b.height)
        };
        let pools = bed.mutter.books().pools_made;

        if pending {
            for w in [cpu, render] {
                let s = bed.state.windows.get_mut(&w).unwrap();
                s.frame_pending = true;
            }
            let small = [(100, 60, 8, 8)];
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                fill_colored(&bed, w, gc, &small, 0x00ff_00ff);
                bed.client.sync().unwrap();
                bed.state.x.sync().unwrap();
                bed.turn();
                let s = &bed.state.windows[&w];
                assert!(
                    !s.damage_rects.is_empty(),
                    "S {scale} pending {pending}: damage taken"
                );
            }
        }

        for w in [cpu, render] {
            bed.state.configure_states(
                w,
                TopStates {
                    tiles: right,
                    activated: true,
                    ..Default::default()
                },
                false,
                &bed.qh,
            );
        }
        // A direct retile keeps the X window's size, so no commit hold
        // starts (v_retile); the advance past the old 100 ms bound keeps
        // this test independent of that.
        advance(100);

        if pending {
            for w in [cpu, render] {
                let s = bed.state.windows.get_mut(&w).unwrap();
                s.frame_pending = false;
                s.dirty = true;
            }
        }

        // Measure the whole-buffer damage of the first frame after the retile,
        // one window at a time: keep the other window clean so its frame does
        // not add to the delta.  Exactly one frame must be committed and its
        // whole-buffer arm adds exactly width * height; (e) is asserted after
        // (d) below, from these stored deltas.
        let mut first_frame = [(0u64, 0u64, 0u64); 2];
        for (idx, &w) in [cpu, render].iter().enumerate() {
            let other = if w == cpu { render } else { cpu };
            bed.state.windows.get_mut(&other).unwrap().dirty = false;
            bed.state.windows.get_mut(&w).unwrap().dirty = true;
            let bw = {
                let b = bed.state.windows[&w].buffers.as_ref().unwrap();
                u64::from(b.width) * u64::from(b.height)
            };
            let frames_before = bed.state.paint_stats.frames;
            let before = bed.state.paint_stats.damage_area;
            bed.state.paint(w);
            bed.settle();
            first_frame[idx] = (
                bed.state.paint_stats.frames - frames_before,
                bed.state.paint_stats.damage_area - before,
                bw,
            );
            // leave the next measurement a clean other window
            bed.state.windows.get_mut(&other).unwrap().dirty = false;
        }

        // (a) frame and buffer unchanged
        for w in [cpu, render] {
            let s = &bed.state.windows[&w];
            assert_eq!(
                s.frame,
                crate::xvfb::decor::FrameGeom::framed(right),
                "S {scale} pending {pending}: frame follows the tiled state"
            );
        }
        let dims2 = {
            let b = bed.state.windows[&cpu].buffers.as_ref().unwrap();
            (b.width, b.height)
        };
        assert_eq!(dims, dims2, "S {scale} pending {pending}: same buffer size");
        assert_eq!(
            pools,
            bed.mutter.books().pools_made,
            "S {scale} pending {pending}: no realloc"
        );

        // (b) byte-identical
        assert_same_bytes(
            &attached_bytes(&bed, cpu),
            &attached_bytes(&bed, render),
            &format!("retile same buffer: S {scale} pending {pending}"),
        );

        // (c) the new left margin is zero in both buffers
        let margin = RESIZE_MARGIN as usize * scale as usize;
        for w in [cpu, render] {
            let bytes = attached_bytes(&bed, w);
            let b = bed.state.windows[&w].buffers.as_ref().unwrap();
            let stride = usize::from(b.width) * 4;
            for row in 0..usize::from(b.height) {
                for col in 0..margin {
                    let at = row * stride + col * 4;
                    assert_eq!(
                        &bytes[at..at + 4],
                        &[0, 0, 0, 0],
                        "S {scale} pending {pending}: left margin row {row} col {col}"
                    );
                }
            }
        }

        // (d) equal to a forced full frame of the same window
        for w in [cpu, render] {
            let incremental = attached_bytes(&bed, w);
            {
                let s = bed.state.windows.get_mut(&w).expect("shown");
                if let Some(b) = s.buffers.as_mut() {
                    b.ready = [false; 2];
                    b.cleared = [false; 2];
                    b.last_slot = None;
                    b.pending = [Vec::new(), Vec::new()];
                }
                s.damage_rects = Vec::new();
                s.dirty = true;
            }
            bed.settle();
            assert_same_bytes(
                &incremental,
                &attached_bytes(&bed, w),
                &format!("retile same buffer: full frame S {scale} pending {pending}"),
            );
        }

        // (e) the first frame after the retile damages exactly the whole buffer
        for (idx, &w) in [cpu, render].iter().enumerate() {
            let (frames, damage, bw) = first_frame[idx];
            assert_eq!(
                frames, 1,
                "S {scale} pending {pending}: one frame committed for {w}"
            );
            assert_eq!(
                damage, bw,
                "S {scale} pending {pending}: wl damage {damage} != whole buffer {bw}"
            );
        }

        // (f) paths
        let (frames, _masked) = render_counts(&bed, render);
        assert!(frames > 0, "S {scale} pending {pending}: RENDER frames");
        assert_eq!(
            render_counts(&bed, cpu),
            (0, 0),
            "S {scale} pending {pending}: CPU frames"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// v_retile: a tile and a direct retile (Super+Left, Super+Right on a
    /// window tiled left, and back) at the size X has already ask the client
    /// for nothing, so each configure's ack goes at once with the content
    /// commit that lays the window out in its new frame (the margin on the
    /// untiled side): no damage and no 100 ms bound, as mutter moves an X11
    /// window at once on its own Xwayland (window-x11.c:1390-1417) and a
    /// Wayland toplevel at the commit that acks (meta-window-wayland.c:
    /// 597-598). (a)-(c) each configure commits once in its own turn, at S=1,
    /// at S=2 and at S=2 with the desktop's monitor at 125 % (the fractional
    /// pass also checks the commit's geometry, buffer and viewport
    /// destination); (d) a retile while the last commit's frame callback is
    /// outstanding commits at that callback, not before it. Mutation M1: drop
    /// `&& !keeps_size` in `configure_states`
    /// (the damage wait for every state change): (a) fails for "tile left",
    /// in every pass (each runs under `catch_unwind`, so a failing pass shows
    /// its own assertion and does not hide the passes after it).
    #[cfg(feature = "gnome")]
    #[test]
    fn a_same_size_retile_acks_and_commits_in_its_own_turn() {
        // (S, the monitor's fractional scale): the integer passes are
        // v_retile's, exactly as they are; the third adds 125 %.
        let mut failed: Vec<String> = Vec::new();
        for (scale, fractional) in [(1u32, None), (2, None), (2, Some(1.25))] {
            let label = match fractional {
                Some(f) => format!("S{scale}@{f}"),
                None => format!("S{scale}"),
            };
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                same_size_retile_case(scale, fractional)
            })) {
                // the failed assertion of this pass, named by the pass (the
                // integer messages say "S 2", shared by the S=2 integer and
                // the 125 % pass; the hook also printed it when caught)
                let msg = e
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_string()))
                    .unwrap_or_else(|| "panicked".to_string());
                failed.push(format!("{label}: {msg}"));
            }
        }
        assert!(failed.is_empty(), "{failed:?}: a pass failed");
    }

    #[cfg(feature = "gnome")]
    fn same_size_retile_case(scale: u32, fractional: Option<f64>) {
        use crate::xvfb::decor::{
            FrameGeom, HEADER_HEIGHT, RESIZE_MARGIN, TILE_BOTTOM, TILE_LEFT, TILE_RIGHT, TILE_TOP,
        };
        use crate::xvfb::reverse::{buffer_x, frame_x, logical_x};
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, scale);
        if let Some(f) = fractional {
            // the desktop's monitor at 125 %, S staying 2: the header gains
            // the seam row (frame::header_overlap decides it from this
            // scale alone); every parent value below stays the S x logical
            // conversion of the frame (`frame_x`)
            set_monitor_scale(&mut bed, f);
        }
        let w = shown_depth(&mut bed, 24, 220, 140);
        bed.client.sync().unwrap();
        bed.settle();
        let x_size = bed.state.windows[&w].x_size();
        let last = content_commits(&bed, w, 0)
            .pop()
            .expect("the window's frame");
        let geometry = last.geometry.expect("a committed window geometry");
        let size = (geometry.2, geometry.3);
        let left = TILE_LEFT | TILE_TOP | TILE_BOTTOM;
        let right = TILE_RIGHT | TILE_TOP | TILE_BOTTOM;
        // xdg_toplevel_state 5 TILED_LEFT, 6 TILED_RIGHT, 7 TILED_TOP, 8 TILED_BOTTOM
        let steps: [(&str, [u32; 3], u8, i32); 3] = [
            ("tile left", [5, 7, 8], left, 0),
            ("retile right", [6, 7, 8], right, RESIZE_MARGIN),
            ("retile left", [5, 7, 8], left, 0),
        ];
        let mut buffer = None;
        let mut destination = None;
        for (step, states, tiles, margin_x) in steps {
            let before = content_count(&bed, w);
            let serial = configure_states(&mut bed, w, size, &states);
            let after = content_commits(&bed, w, before);
            // (a) one content commit in the configure's own turn, acking it
            assert_eq!(after.len(), 1, "S {scale} {step}: {after:?}");
            assert_eq!(after[0].acked, Some(serial), "S {scale} {step}: the ack");
            // (b) X keeps its size and the window its geometry size; the
            // margin is on the untiled side
            let s = &bed.state.windows[&w];
            assert_eq!(s.x_size(), x_size, "S {scale} {step}: X was resized");
            assert_eq!(s.frame, FrameGeom::framed(tiles), "S {scale} {step}");
            assert!(!s.commit_hold.holding(), "S {scale} {step}: a hold is left");
            let g = after[0].geometry.expect("the commit's window geometry");
            assert_eq!((g.2, g.3), size, "S {scale} {step}: the geometry size");
            assert_eq!(
                g.0, margin_x,
                "S {scale} {step}: the frame's x in the surface"
            );
            // (c) a retile keeps the buffer size: it moves the margin only
            if buffer.is_some() {
                assert_eq!(after[0].buffer, buffer, "S {scale} {step}: buffer size");
            }
            buffer = after[0].buffer;
            // The fractional pass's own checks (the integer lines above are
            // v_retile's, untouched).  Every expected value follows from the
            // product's rules: the step's frame `framed(tiles)` in X pixels
            // (`frame_x`: 12 and 46 logical px times S), the surface box
            // around the 220x140 content (`surface_size`: 220 + 0 + 24 by
            // 140 + 0 + 92 + 0 = 244x232; the side margin is 24 X px on the
            // untiled side and 0 on the tiled one, top and bottom are
            // tiled), that padded to a whole S by `buffer_x` and divided by S
            // by `logical_x`; and the geometry of `frame_geometry`: the
            // visible frame (content + header) at logical size, its origin
            // the left and top margins rounded up.
            if let Some(f) = fractional {
                let fx = frame_x(FrameGeom::framed(tiles), scale);
                let (sx, sy) = fx.surface_size(x_size);
                let buf = buffer_x(true, i32::from(sx), i32::from(sy), scale);
                assert_eq!(
                    after[0].buffer,
                    Some(buf),
                    "S{scale}@{f} {step}: the buffer: the surface box {sx}x{sy} padded to S"
                );
                let dest = logical_x(buf.0, buf.1, scale);
                assert_eq!(
                    after[0].destination,
                    Some(dest),
                    "S{scale}@{f} {step}: the viewport destination: buffer / S.  Not the
                     geometry box g.0 + g.2 x g.1 + g.3: that is the visible frame and
                     leaves out the 24 X px margin on the untiled side"
                );
                let s = i32::try_from(scale).expect("S fits");
                assert_eq!(
                    after[0].buffer,
                    Some((dest.0 * s, dest.1 * s)),
                    "S{scale}@{f} {step}: the buffer is the destination x S (V6)"
                );
                // (c') a retile moves the margin from side to side inside the
                // same surface: like the buffer, the destination is unchanged
                if destination.is_some() {
                    assert_eq!(
                        after[0].destination, destination,
                        "S{scale}@{f} {step}: the destination moved"
                    );
                }
                destination = after[0].destination;
                let (gw, gh) = fx.window_size(x_size);
                let (lgw, lgh) = logical_x(i32::from(gw), i32::from(gh), scale);
                assert_eq!(
                    g,
                    (margin_x, 0, lgw, lgh),
                    "S{scale}@{f} {step}: the geometry: origin = the step's left and top
                     margins (top is tiled: 0), size = content + header at logical S"
                );
            }
        }
        // The fractional desktop scale's own mark is the seam row:
        // `header_overlap(1.25)` is 1 (0 at whole scales), so the header's
        // buffer and destination carry one logical row more than its 46
        // (`header_buffer_size`) while the parent's box above stays the plain
        // S x logical conversion.
        if let Some(f) = fractional {
            let header = bed.state.windows[&w]
                .chrome
                .as_ref()
                .expect("the framed window has a header")
                .surface
                .id()
                .protocol_id();
            let hc = buffer_commit(&bed, header);
            assert_eq!(
                hc.destination,
                Some((i32::from(x_size.0) / 2, HEADER_HEIGHT + 1)),
                "S{scale}@{f}: the header's destination covers the seam row"
            );
            assert_eq!(
                hc.buffer,
                Some((
                    i32::from(x_size.0),
                    (HEADER_HEIGHT + 1) * i32::try_from(scale).expect("S fits")
                )),
                "S{scale}@{f}: the seam row is painted at buffer scale S"
            );
        }
        // (d) the window's last frame is not presented yet (its callback is
        // outstanding): the retile's commit goes at that callback, not at the
        // 100 ms bound and not before
        bed.mutter.books().hold_frames = true;
        bed.damaged(w);
        bed.settle();
        assert!(
            bed.state.windows[&w].frame_pending,
            "S {scale}: a frame outstanding"
        );
        let before = content_count(&bed, w);
        let serial = configure_states(&mut bed, w, size, &[6, 7, 8]);
        assert_eq!(
            content_count(&bed, w),
            before,
            "S {scale}: before the callback"
        );
        bed.mutter.books().hold_frames = false;
        bed.mutter.release_frames();
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1, "S {scale}: at the callback: {after:?}");
        assert_eq!(after[0].acked, Some(serial), "S {scale}: the retile's ack");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// v_retile's guard: a resize the client has not drawn yet keeps its
    /// hold through a later state configure at that size (a tile partner
    /// adds the fourth tiled edge), so the undrawn pixmap is never committed;
    /// the client's damage then commits once, acking the newest configure.
    /// Mutation M4: in `configure_states`, end the hold in force when
    /// `keeps_size` (`s.commit_hold = CommitHold::default()`): the commit
    /// before the damage fails the "no commit" assertion.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_same_size_state_configure_keeps_the_hold_of_an_undrawn_resize() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        let w = shown_framed(&mut bed);
        let x_before = bed.state.windows[&w].x_size();
        let geometry = content_commits(&bed, w, 0)
            .pop()
            .and_then(|c| c.geometry)
            .expect("a committed window geometry");
        let size = (geometry.2 + 100, geometry.3 + 60);
        let before = content_count(&bed, w);
        configure_states(&mut bed, w, size, &[5, 7, 8]);
        let x_size = bed.state.windows[&w].x_size();
        assert_ne!(x_size, x_before, "X was resized");
        assert!(
            bed.state.windows[&w].commit_hold.holding(),
            "the resize's hold"
        );
        let serial = configure_states(&mut bed, w, size, &[5, 6, 7, 8]);
        assert_eq!(bed.state.windows[&w].x_size(), x_size, "no second resize");
        assert_eq!(
            content_count(&bed, w),
            before,
            "a commit before the client drew the new size"
        );
        bed.damaged(w);
        bed.settle();
        let after = content_commits(&bed, w, before);
        assert_eq!(after.len(), 1, "{after:?}");
        assert_eq!(after[0].acked, Some(serial), "the newest configure");
        let g = after[0].geometry.expect("the commit's window geometry");
        assert_eq!((g.2, g.3), size, "the new size");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// v_retile, a configure that asks for the size X has already (not the
    /// echo of a committed geometry that a retile is): a maximise of a window
    /// whose X size is the maximised content size (`configure_size` finds the
    /// asked size equal to X's) and the restore to its framed geometry (its
    /// content is X's size: "X has that size already") each commit once in
    /// the configure's own turn, acking it, with the header detached and
    /// re-attached in that commit; X keeps its size. mutter moves an X11
    /// window at once on its own Xwayland for a state that resizes nothing
    /// (window-x11.c:1390-1417). At S=1 and S=2. Mutation M1 (drop
    /// `&& !keeps_size`): the maximise commits nothing.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_same_size_maximise_and_restore_commit_in_their_own_turn() {
        for scale in [1u32, 2] {
            same_size_maximise_case(scale);
        }
    }

    #[cfg(feature = "gnome")]
    fn same_size_maximise_case(scale: u32) {
        use crate::xvfb::decor::FrameGeom;
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, scale);
        let w = shown_depth(&mut bed, 24, 220, 140);
        bed.client.sync().unwrap();
        bed.settle();
        let x_size = bed.state.windows[&w].x_size();
        assert_eq!(bed.state.windows[&w].border, 0, "S {scale}: no X border");
        let framed = content_commits(&bed, w, 0)
            .pop()
            .and_then(|c| c.geometry)
            .expect("a committed window geometry");
        let framed = (framed.2, framed.3);
        // the maximised content is the X window itself, in logical pixels
        let sc = scale as i32;
        let content = (i32::from(x_size.0) / sc, i32::from(x_size.1) / sc);
        for (step, size, header) in [("maximise", content, false), ("restore", framed, true)] {
            // xdg_toplevel_state 1 MAXIMIZED, 4 ACTIVATED
            let states: &[u32] = if header { &[4] } else { &[1, 4] };
            let before = content_count(&bed, w);
            let serial = configure_states(&mut bed, w, size, states);
            let after = content_commits(&bed, w, before);
            assert_eq!(after.len(), 1, "S {scale} {step}: {after:?}");
            assert_eq!(after[0].acked, Some(serial), "S {scale} {step}: the ack");
            let s = &bed.state.windows[&w];
            assert_eq!(s.x_size(), x_size, "S {scale} {step}: X was resized");
            assert!(!s.commit_hold.holding(), "S {scale} {step}: a hold is left");
            assert_eq!(s.frame.is_framed(), header, "S {scale} {step}: the frame");
            if !header {
                assert_eq!(s.frame, FrameGeom::NONE, "S {scale} {step}");
            }
            let c = s.chrome.as_ref().expect("the window's chrome");
            assert_eq!(c.shown, header, "S {scale} {step}: the header");
            let g = after[0].geometry.expect("the commit's window geometry");
            assert_eq!((g.2, g.3), size, "S {scale} {step}: the geometry size");
        }
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// The five disjoint rectangles as the reverse thread reads them: directly
    /// into `damage_rects` (X may report one bounding box for a fill), after
    /// the pixels are really in the window pixmap.
    fn five_rect_frame(bed: &mut Bed, w: Window, gc: u32) -> Vec<(i32, i32, i32, i32)> {
        let rects = [
            (4, 4, 7, 5),
            (40, 8, 9, 6),
            (12, 40, 5, 11),
            (60, 50, 13, 7),
            (90, 70, 6, 9),
        ];
        let xrects: Vec<(i16, i16, u16, u16)> = rects
            .iter()
            .map(|&(x, y, w, h)| (x as i16, y as i16, w as u16, h as u16))
            .collect();
        fill_colored(bed, w, gc, &xrects, 0x00ff_00ff);
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        let damage: Vec<(i32, i32, i32, i32)> = rects.to_vec();
        let s = bed.state.windows.get_mut(&w).unwrap();
        s.damage_rects = damage.clone();
        s.dirty = true;
        damage
    }

    #[test]
    fn five_damage_rectangles_are_one_reply_on_render_and_five_on_the_cpu() {
        for render in [false, true] {
            let Some(mut bed) = Bed::new(true, []) else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            let w = shown_plain(&mut bed, 160, 120);
            force_path(&mut bed, w, render);
            let gc = bed.client.generate_id().unwrap();
            bed.client
                .create_gc(gc, w, &x11rb::protocol::xproto::CreateGCAux::new())
                .unwrap();
            bed.client.sync().unwrap();
            bed.settle();
            warm_both(&mut bed, w);
            bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
            let damage = five_rect_frame(&mut bed, w, gc);
            let s = bed.state.windows.get_mut(&w).unwrap();
            s.damage_rects = damage;
            s.dirty = true;
            bed.state.paint(w);
            let stats = bed.state.paint_stats;
            assert_eq!(stats.image_requests, 5, "five content rectangles, {render}");
            if render {
                assert_eq!(stats.sync_replies, 1, "one RENDER round trip");
                assert_eq!(stats.cpu_bytes, 0, "no bridge writes on RENDER");
            } else {
                assert_eq!(stats.sync_replies, 5, "one GetImage reply per rectangle");
                assert!(stats.cpu_bytes > 0, "the CPU moved the rows");
            }
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    fn last_opaque(bed: &Bed, w: Window) -> Option<Vec<(i32, i32, i32, i32)>> {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        buffer_commit(bed, surface).opaque
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_framed_depth_24_window_declares_its_opaque_content() {
        for scale in [1u32, 2] {
            let Some(mut bed) = framed_bed(true) else {
                return;
            };
            set_sync_scale(&mut bed, scale);
            let w = shown_framed(&mut bed);
            bed.settle();
            let s = &bed.state.windows[&w];
            let f = s.frame;
            let (lw, lh) = (
                i32::from(s.width) / scale as i32,
                i32::from(s.height) / scale as i32,
            );
            let cr = 15;
            // the content's logical origin: the left margin, and the top
            // margin plus the header above it
            let (x0, y0) = (f.left, f.top + f.header);
            let want = vec![
                (x0, y0, lw, lh - cr),
                (x0 + cr, y0 + lh - cr, lw - 2 * cr, cr),
            ];
            assert_eq!(last_opaque(&bed, w), Some(want.clone()), "S = {scale}");
            // mutter keeps the region across commits: it is sent once, and
            // every later damage frame's commit still has it
            let c0 = opaque_sets(&bed, w);
            assert!(c0 >= 1, "S = {scale}: set at the first frame");
            for k in 0..3 {
                let before = buffer_commit_count(&bed, w);
                bed.damaged(w);
                bed.settle();
                assert!(
                    buffer_commit_count(&bed, w) > before,
                    "damage frame {k} committed"
                );
                assert_eq!(
                    last_opaque(&bed, w),
                    Some(want.clone()),
                    "damage frame {k}, S = {scale}"
                );
                assert_eq!(
                    opaque_sets(&bed, w),
                    c0,
                    "damage frame {k}, S = {scale}: sent only on change"
                );
            }
            // tiled left: the left corners are square, only the right corner
            // square is cut away
            bed.state.configure_states(
                w,
                TopStates {
                    maximized: false,
                    fullscreen: false,
                    tiles: crate::xvfb::decor::TILE_LEFT,
                    activated: true,
                    resizing: false,
                    suspended: false,
                },
                false,
                &bed.qh,
            );
            bed.settle();
            bed.damaged(w);
            bed.settle();
            let s = &bed.state.windows[&w];
            let f = s.frame;
            let (lw, lh) = (
                i32::from(s.width) / scale as i32,
                i32::from(s.height) / scale as i32,
            );
            let (x0, y0) = (f.left, f.top + f.header);
            let want = vec![(x0, y0, lw, lh - cr), (x0, y0 + lh - cr, lw - cr, cr)];
            assert_eq!(last_opaque(&bed, w), Some(want), "tiled left, S = {scale}");
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn no_opaque_region_for_depth_32_shape_or_xrgb() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w32 = shown_depth(&mut bed, 32, 200, 120);
        assert_eq!(last_opaque(&bed, w32), None, "depth 32 keeps its alpha");
        // an unframed, unpadded depth-24 window is XRGB8888: no opaque region
        let Some(mut plain_bed) = Bed::new(true, []) else {
            return;
        };
        let plain = shown_plain(&mut plain_bed, 160, 120);
        assert_eq!(
            last_opaque(&plain_bed, plain),
            None,
            "XRGB8888 has no alpha"
        );

        // shaped: None, and back to Some once the shape covers the window
        let w = shown_framed(&mut bed);
        bed.settle();
        assert!(last_opaque(&bed, w).is_some());
        let c0 = opaque_sets(&bed, w);
        use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
        use x11rb::protocol::xproto::{ClipOrdering, Rectangle};
        bed.client
            .shape_rectangles(
                SO::SET,
                SK::BOUNDING,
                ClipOrdering::UNSORTED,
                w,
                0,
                0,
                &[Rectangle {
                    x: 3,
                    y: 3,
                    width: 40,
                    height: 30,
                }],
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.sync().unwrap();
        bed.damaged(w);
        bed.settle();
        assert_eq!(last_opaque(&bed, w), None, "a shaped window has none");
        assert_eq!(opaque_sets(&bed, w), c0 + 1, "one set_opaque_region(NULL)");
        let (cw, ch) = {
            let s = &bed.state.windows[&w];
            (s.width as u16, s.height as u16)
        };
        bed.client
            .shape_rectangles(
                SO::SET,
                SK::BOUNDING,
                ClipOrdering::UNSORTED,
                w,
                0,
                0,
                &[Rectangle {
                    x: 0,
                    y: 0,
                    width: cw,
                    height: ch,
                }],
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.sync().unwrap();
        bed.damaged(w);
        bed.settle();
        assert!(
            last_opaque(&bed, w).is_some(),
            "its content is opaque again"
        );
        assert_eq!(opaque_sets(&bed, w), c0 + 2, "one more set");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn without_shared_pixmaps_the_cpu_path_is_used_and_replies_per_rectangle() {
        use x11rb::protocol::xproto::ImageFormat;
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // what new_state keeps when the server reports no shared pixmaps
        bed.state.copy_formats = None;
        let w = shown_plain(&mut bed, 160, 120);
        assert!(
            !bed.state.windows[&w].buffers.as_ref().unwrap().render,
            "no shared pixmaps: CPU for this window"
        );
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &x11rb::protocol::xproto::CreateGCAux::new())
            .unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        warm_both(&mut bed, w);
        bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
        let damage = five_rect_frame(&mut bed, w, gc);
        let s = bed.state.windows.get_mut(&w).unwrap();
        s.damage_rects = damage;
        s.dirty = true;
        bed.state.paint(w);
        let stats = bed.state.paint_stats;
        assert_eq!(stats.sync_replies, 5, "one reply per GetImage");
        assert_eq!(stats.image_requests, 5);
        bed.settle();
        let reference = bed
            .client
            .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, 160, 120, !0)
            .unwrap()
            .reply()
            .unwrap()
            .data;
        assert_same_bytes(
            &attached_bytes(&bed, w),
            &reference,
            "the CPU fallback frame",
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    fn resource_counts(bed: &Bed) -> (u32, u32) {
        use x11rb::protocol::res;
        res::query_version(&bed.state.x, 1, 2)
            .unwrap()
            .reply()
            .unwrap();
        let atom = |name: &[u8]| {
            bed.state
                .x
                .intern_atom(false, name)
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let (pixmap, picture) = (atom(b"PIXMAP"), atom(b"PICTURE"));
        let r = res::query_client_resources(&bed.state.x, bed.state.x.setup().resource_id_base)
            .unwrap()
            .reply()
            .unwrap();
        let count = |a| {
            r.types
                .iter()
                .find(|t| t.resource_type == a)
                .map_or(0, |t| t.count)
        };
        (count(pixmap), count(picture))
    }

    #[test]
    fn resizes_hide_show_and_destroy_return_the_pixmap_and_picture_counts() {
        for framed in [false, true] {
            resizes_hide_show_and_destroy_body(framed);
        }
    }

    /// 50 resizes past the headroom, hide/show and destroy of one RENDER
    /// window (framed: with its corner masks): its slot pixmaps and pictures
    /// and its source picture exist while it is shown, and every one is
    /// freed again; no X error.
    fn resizes_hide_show_and_destroy_body(framed: bool) {
        use x11rb::protocol::xproto::{CreateGCAux, ImageFormat};
        let Some(mut bed) = (if framed {
            framed_bed(true)
        } else {
            Bed::new(true, []).or_else(|| {
                eprintln!("skipped: no Xvfb here");
                None
            })
        }) else {
            return;
        };
        if render_formats(&bed).is_none() {
            return;
        }
        let show = |bed: &mut Bed| {
            if framed {
                shown_framed(bed)
            } else {
                shown_plain(bed, 160, 120)
            }
        };
        if framed {
            // the corner masks are kept per radius for the connection: a
            // first framed window of the same radius makes them
            let first = show(&mut bed);
            assert!(bed.state.corner_masks.contains_key(&15), "masks of r 15");
            bed.client.unmap_window(first).unwrap();
            bed.settle();
            assert!(!bed.state.windows.contains_key(&first), "hidden");
        }
        let base = resource_counts(&bed);
        let above = |bed: &Bed, what: &str| {
            let now = resource_counts(bed);
            assert!(
                now.0 > base.0 && now.1 > base.1,
                "{what} (framed {framed}): the slot pixmaps, their pictures and the source \
                 picture exist: {now:?} vs {base:?} before the window"
            );
        };
        let w = show(&mut bed);
        bed.settle();
        assert!(
            render_counts(&bed, w).0 > 0,
            "framed {framed}: shown through RENDER"
        );
        above(&bed, "shown");
        for k in 0..50u32 {
            let (width, height) = if k % 2 == 0 { (420, 320) } else { (40, 30) };
            bed.resize(w, width, height);
            bed.settle();
        }
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "hidden");
        bed.client.map_window(w).unwrap();
        bed.settle();
        bed.painted(w);
        bed.settle();
        assert!(bed.state.windows.contains_key(&w), "shown again");
        // a resize then a frame really shows the new content
        bed.resize(w, 120, 90);
        bed.settle();
        let gc = bed.client.generate_id().unwrap();
        bed.client.create_gc(gc, w, &CreateGCAux::new()).unwrap();
        fill_colored(&bed, w, gc, &[(0, 0, 120, 90)], 0x0012_3456);
        bed.settle();
        above(&bed, "shown again and resized");
        if framed {
            // the content's centre (its corners are rounded)
            let s = &bed.state.windows[&w];
            assert_eq!((s.width, s.height), (120, 90));
            let (ox, oy) = bed.state.frame_x(s.frame).content_origin();
            let stride = usize::from(buffer_size(&bed, w).0) * 4;
            let px = (oy as usize + 45) * stride + (ox as usize + 60) * 4;
            assert_eq!(
                &attached_bytes(&bed, w)[px..px + 4],
                &[0x56, 0x34, 0x12, 0xff],
                "the frame after the last resize"
            );
        } else {
            let reference = bed
                .client
                .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, 120, 90, !0)
                .unwrap()
                .reply()
                .unwrap()
                .data;
            assert_same_bytes(
                &attached_bytes(&bed, w),
                &reference,
                "the frame after the last resize",
            );
        }
        bed.client.unmap_window(w).unwrap();
        bed.settle();
        assert_eq!(
            resource_counts(&bed),
            base,
            "framed {framed}: PIXMAP/PICTURE counts are back after the hide"
        );
        // shown again, then destroyed while shown
        bed.client.map_window(w).unwrap();
        bed.settle();
        bed.painted(w);
        bed.damaged(w);
        bed.settle();
        assert!(
            bed.state.windows.contains_key(&w),
            "shown before the destroy"
        );
        above(&bed, "shown before the destroy");
        bed.client.destroy_window(w).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&w), "destroyed");
        assert_eq!(
            resource_counts(&bed),
            base,
            "framed {framed}: PIXMAP/PICTURE counts are back after the destroy"
        );
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn content_below_twice_the_corner_radius_keeps_the_cpu_path() {
        let Some(mut bed) = framed_bed(true) else {
            eprintln!("skipped: no cairo/pango or Xvfb here");
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_depth(&mut bed, 24, 20, 20);
        assert!(
            !bed.state.windows[&w].buffers.as_ref().unwrap().render,
            "20 x 20 content is below 2r = 30"
        );
        // growing past 2r at the next (re)allocation switches it to RENDER
        bed.resize(w, 100, 100);
        bed.settle();
        bed.damaged(w);
        bed.settle();
        assert!(
            bed.state.windows[&w].buffers.as_ref().unwrap().render,
            "100 x 100 content uses RENDER"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn show_copy_parsing_only_cpu_forces_the_cpu_path() {
        use std::ffi::OsStr;
        assert!(super::super::show_copy_cpu(Some(OsStr::new("cpu"))));
        assert!(!super::super::show_copy_cpu(None));
        assert!(!super::super::show_copy_cpu(Some(OsStr::new("render"))));
        assert!(!super::super::show_copy_cpu(Some(OsStr::new("CPU"))));
    }

    /// One GC per window, for `fill_colored`.
    fn gcs_for(bed: &Bed, windows: [Window; 2]) -> [u32; 2] {
        windows.map(|w| {
            let gc = bed.client.generate_id().unwrap();
            bed.client
                .create_gc(gc, w, &x11rb::protocol::xproto::CreateGCAux::new())
                .unwrap();
            gc
        })
    }

    /// The size of `w`'s content buffers (X pixels).
    fn buffer_size(bed: &Bed, w: Window) -> (u16, u16) {
        let b = bed.state.windows[&w].buffers.as_ref().expect("buffers");
        (b.width, b.height)
    }

    /// The RENDER formats the testbed's Xvfb gives, or None (logged): no
    /// MIT-SHM shared pixmaps or no RENDER formats there.
    fn render_formats(bed: &Bed) -> Option<crate::xvfb::reverse::CopyFormats> {
        let f = bed.state.copy_formats;
        if f.is_none() {
            eprintln!("skipped: this Xvfb has no RENDER copy path (shared pixmaps, formats)");
        }
        f
    }

    /// Two damage notifications that come while a frame is in flight (its
    /// frame callback not done yet) are both in the next frame, on both
    /// paths: the second adds to the window's damage. It replaced it, so the
    /// first rectangle (already taken from the Damage object) was never
    /// copied: a stale tile until it was drawn again (found by
    /// run_render_copy.sh's frozen probes, whose RENDER and CPU shots differed
    /// where the two paths had lost different tiles).
    #[test]
    fn damage_that_comes_while_a_frame_is_in_flight_is_all_painted() {
        use x11rb::protocol::xproto::ImageFormat;
        for render in [false, true] {
            let Some(mut bed) = Bed::new(true, []) else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            let w = shown_plain(&mut bed, 160, 120);
            force_path(&mut bed, w, render);
            let [gc, _] = gcs_for(&bed, [w, w]);
            bed.client.sync().unwrap();
            bed.settle();
            warm_both(&mut bed, w);
            assert!(
                !bed.state.windows[&w].frame_pending,
                "no frame in flight yet"
            );
            // a frame is in flight: the paints below wait for its callback
            bed.state.windows.get_mut(&w).unwrap().frame_pending = true;
            for (rect, color) in [
                ((10, 10, 20, 20), 0x00ff_0000),
                ((100, 60, 30, 20), 0x0000_ff00),
            ] {
                fill_colored(&bed, w, gc, &[rect], color);
                bed.client.sync().unwrap();
                bed.state.x.sync().unwrap();
                // the DamageNotify is worked (and taken from the Damage object)
                bed.turn();
            }
            let commits = buffer_commit_count(&bed, w);
            // the callback comes: the next frame paints what is pending
            {
                let s = bed.state.windows.get_mut(&w).unwrap();
                s.frame_pending = false;
                s.dirty = true;
            }
            bed.state.paint(w);
            bed.settle();
            assert_eq!(
                buffer_commit_count(&bed, w),
                commits + 1,
                "render {render}: one frame"
            );
            let reference = bed
                .client
                .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, 160, 120, !0)
                .unwrap()
                .reply()
                .unwrap()
                .data;
            assert_same_bytes(
                &attached_bytes(&bed, w),
                &reference,
                &format!("render {render}: both damaged rectangles are in the frame"),
            );
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    /// A window that redraws all of itself every frame is copied once per
    /// frame on both paths: the previous frame's damage that this frame's
    /// contains is not composited (RENDER) or copied between the slots (CPU)
    /// first, only to be overwritten. Same bytes as the X window.
    #[test]
    fn a_whole_window_redraw_is_copied_once_per_frame() {
        use x11rb::protocol::xproto::ImageFormat;
        for render in [false, true] {
            let Some(mut bed) = Bed::new(true, []) else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            let (width, height) = (160u16, 120u16);
            let w = shown_plain(&mut bed, width, height);
            force_path(&mut bed, w, render);
            let [gc, _] = gcs_for(&bed, [w, w]);
            bed.client.sync().unwrap();
            bed.settle();
            warm_both(&mut bed, w);
            let whole = u64::from(width) * u64::from(height) * 4;
            for (k, color) in [0x0011_2233u32, 0x0044_5566, 0x0077_8899]
                .into_iter()
                .enumerate()
            {
                bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
                fill_colored(&bed, w, gc, &[(0, 0, width, height)], color);
                bed.settle();
                let p = bed.state.paint_stats;
                let ctx = format!("render {render}, frame {k}: {p:?}");
                assert_eq!(p.frames, 1, "{ctx}");
                assert_eq!(p.image_requests, 1, "{ctx}: one content copy");
                assert_eq!(p.image_bytes, whole, "{ctx}");
                if render {
                    assert_eq!(p.cpu_bytes, 0, "{ctx}");
                } else {
                    // the rows moved to the stride, no slot-to-slot copy
                    assert_eq!(p.cpu_bytes, whole, "{ctx}");
                }
                let reference = bed
                    .client
                    .get_image(ImageFormat::Z_PIXMAP, w, 0, 0, width, height, !0)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .data;
                assert_same_bytes(&attached_bytes(&bed, w), &reference, &ctx);
            }
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        }
    }

    /// S0: a window whose RENDER setup failed keeps the CPU path: the next
    /// reallocations neither try RENDER again nor log and wait for it again.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_failed_render_setup_is_not_retried_at_the_next_resizes() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let Some(f) = render_formats(&bed) else {
            return;
        };
        // a framed window's slots are ARGB8888: the A8 format as their
        // picture format cannot be made on a depth-32 pixmap (BadMatch at
        // ensure_copy_dst); its depth-24 source picture is fine
        bed.state.copy_formats = Some(crate::xvfb::reverse::CopyFormats { argb: f.a8, ..f });
        let w = shown_depth(&mut bed, 24, 220, 140);
        {
            let s = &bed.state.windows[&w];
            assert!(s.render_failed, "the slot destination failed");
            assert_eq!(s.render_fallbacks, 1, "the first frame's failed setup");
        }
        for (width, height) in [(240u16, 160u16), (260, 180)] {
            bed.resize(w, width.into(), height.into());
            bed.settle();
            bed.damaged(w);
            bed.settle();
            let s = &bed.state.windows[&w];
            let b = s.buffers.as_ref().unwrap();
            assert_eq!(
                b.content,
                ((width, height), s.frame),
                "reallocated for the new size"
            );
            assert!(!b.render, "{width}x{height}: still the CPU path");
        }
        let s = &bed.state.windows[&w];
        assert_eq!(
            s.render_fallbacks, 1,
            "one failed RENDER setup, not one more per reallocation"
        );
        assert_eq!(s.render_frames, 0);
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S2 (Fix 1 a): at S = 2, 102 and 101 X px share one buffer; the
    /// content change inside it clears the slots on both paths, so no column
    /// of the old content stays in the padding (nor a row after 78 -> 77).
    #[cfg(feature = "gnome")]
    #[test]
    fn a_narrower_content_in_the_same_buffer_leaves_no_stale_column() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        if render_formats(&bed).is_none() {
            return;
        }
        set_sync_scale(&mut bed, 2);
        let cpu = shown_depth(&mut bed, 32, 102, 78);
        let render = shown_depth(&mut bed, 32, 102, 78);
        force_path(&mut bed, cpu, false);
        force_path(&mut bed, render, true);
        let gcs = gcs_for(&bed, [cpu, render]);
        let draw = |bed: &mut Bed, size: (u16, u16), color: u32| {
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                fill_colored(bed, w, gc, &[(0, 0, size.0, size.1)], color);
            }
            bed.settle();
        };
        draw(&mut bed, (102, 78), 0xff33_6699);
        let at = buffer_size(&bed, render);
        let stride = usize::from(at.0) * 4;
        for (size, colors) in [
            ((101u16, 78u16), [0xff99_6633u32, 0x8040_2010]),
            ((101, 77), [0xff10_2030, 0xc030_2010]),
        ] {
            for w in [cpu, render] {
                bed.resize(w, size.0.into(), size.1.into());
            }
            bed.settle();
            let before = render_counts(&bed, render).0;
            // two frames, one in each slot: each attached frame is checked
            for (k, color) in colors.into_iter().enumerate() {
                draw(&mut bed, size, color);
                let ctx = format!(
                    "{}x{} in a {}x{} buffer, frame {k}",
                    size.0, size.1, at.0, at.1
                );
                assert_eq!(buffer_size(&bed, render), at, "{ctx}: the same buffer");
                assert_eq!(buffer_size(&bed, cpu), at, "{ctx}: the same buffer");
                let (a, b) = (attached_bytes(&bed, cpu), attached_bytes(&bed, render));
                assert_same_bytes(&a, &b, &ctx);
                for (y, row) in b.chunks(stride).enumerate() {
                    assert_eq!(
                        &row[4 * 101..4 * 102],
                        &[0u8; 4],
                        "{ctx}: row {y}, column 101 (the padding)"
                    );
                }
                if size.1 == 77 {
                    assert!(
                        b[77 * stride..78 * stride].iter().all(|&v| v == 0),
                        "{ctx}: row 77 (the padding) is clear"
                    );
                }
            }
            let ctx = format!("{}x{}", size.0, size.1);
            assert!(
                render_counts(&bed, render).0 >= before + 2,
                "{ctx}: the RENDER window's frames went through RENDER"
            );
            assert_eq!(render_counts(&bed, cpu).0, 0, "{ctx}: the CPU window");
        }
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S2 (Fix 1 b): a framed depth-24 window at S = 2 going from 220x140 to
    /// 219x139 keeps its buffer; the X-pixel column right of the new content
    /// and the row below it (the margins) are clear on both paths.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_smaller_framed_content_in_the_same_buffer_leaves_clear_margins() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        if render_formats(&bed).is_none() {
            return;
        }
        set_sync_scale(&mut bed, 2);
        let cpu = shown_depth(&mut bed, 24, 220, 140);
        let render = shown_depth(&mut bed, 24, 220, 140);
        force_path(&mut bed, cpu, false);
        force_path(&mut bed, render, true);
        let gcs = gcs_for(&bed, [cpu, render]);
        let draw = |bed: &mut Bed, size: (u16, u16), color: u32| {
            for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
                fill_colored(bed, w, gc, &[(0, 0, size.0, size.1)], color);
            }
            bed.settle();
        };
        draw(&mut bed, (220, 140), 0x0033_6699);
        let at = buffer_size(&bed, render);
        for w in [cpu, render] {
            bed.resize(w, 219, 139);
        }
        bed.settle();
        let before = render_counts(&bed, render).0;
        // two frames, one in each slot: each attached frame is checked
        for (k, color) in [0x0099_6633u32, 0x0010_2030].into_iter().enumerate() {
            draw(&mut bed, (219, 139), color);
            let ctx = format!("framed 219x139 at S = 2, frame {k}");
            assert_eq!(buffer_size(&bed, render), at, "{ctx}: the 220x140 buffer");
            assert_eq!(buffer_size(&bed, cpu), at, "{ctx}: the 220x140 buffer");
            let (a, b) = (attached_bytes(&bed, cpu), attached_bytes(&bed, render));
            assert_same_bytes(&a, &b, &ctx);
            let s = &bed.state.windows[&render];
            assert_eq!((s.width, s.height), (219, 139));
            let (ox, oy) = bed.state.frame_x(s.frame).content_origin();
            let (ox, oy) = (ox as usize, oy as usize);
            let stride = usize::from(at.0) * 4;
            assert!(ox + 219 < usize::from(at.0) && oy + 139 < usize::from(at.1));
            for y in oy..oy + 139 {
                let px = y * stride + (ox + 219) * 4;
                assert_eq!(
                    &b[px..px + 4],
                    &[0u8; 4],
                    "{ctx}: row {y}, the column right of the content"
                );
            }
            let row = (oy + 139) * stride;
            assert!(
                b[row + ox * 4..row + (ox + 220) * 4]
                    .iter()
                    .all(|&v| v == 0),
                "{ctx}: the row below the content is clear"
            );
        }
        assert!(render_counts(&bed, render).0 >= before + 2, "RENDER frames");
        assert_eq!(render_counts(&bed, cpu).0, 0, "the CPU window");
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// How many `set_opaque_region` requests `w`'s surface got.
    fn opaque_sets(bed: &Bed, w: Window) -> u32 {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.mutter
            .books()
            .opaque_sets
            .get(&surface)
            .copied()
            .unwrap_or(0)
    }

    /// S3 (Fix 2 c): maximised, a framed depth-24 window's buffer is
    /// XRGB8888 and its opaque region is cleared (one NULL); restored, it
    /// gets the framed region back (one more set).
    #[cfg(feature = "gnome")]
    #[test]
    fn a_maximised_xrgb_window_clears_its_opaque_region_and_gets_it_back() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        let w = shown_framed(&mut bed);
        bed.settle();
        let framed = last_opaque(&bed, w);
        assert!(framed.is_some(), "the framed window declares its content");
        let (content, header) = {
            let s = &bed.state.windows[&w];
            ((s.width, s.height), s.frame.header)
        };
        let c0 = opaque_sets(&bed, w);
        let configure = |bed: &mut Bed, size: (i32, i32), maximized: bool| {
            let states = TopStates {
                maximized,
                activated: true,
                ..TopStates::default()
            };
            let c = Configured {
                window: w,
                size,
                states,
                before: false,
                asks: true,
            };
            bed.state.configure_size(&c, true);
            bed.state.configure_states(w, states, false, &bed.qh);
            bed.settle();
            bed.damaged(w);
            bed.settle();
        };
        configure(&mut bed, (1280, 688), true);
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let last = buffer_commit(&bed, surface);
        assert_eq!(last.buffer, Some((1280, 688)), "the maximised content");
        assert_eq!(
            bed.state.windows[&w].buffers.as_ref().unwrap().format,
            wayland_client::protocol::wl_shm::Format::Xrgb8888
        );
        assert_eq!(last.opaque, None, "an XRGB8888 buffer declares none");
        assert_eq!(opaque_sets(&bed, w), c0 + 1, "one set_opaque_region(NULL)");
        // a framed window's configure size is its window geometry: the
        // header and the content (S = 1)
        configure(
            &mut bed,
            (i32::from(content.0), i32::from(content.1) + header),
            false,
        );
        let s = &bed.state.windows[&w];
        assert_eq!((s.width, s.height), content, "restored to its own size");
        assert_eq!(last_opaque(&bed, w), framed, "the framed region again");
        assert_eq!(opaque_sets(&bed, w), c0 + 2, "one more set");
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S4 (Fix 4 a): a corner mask the server refuses (the depth-32 ARGB
    /// format on a depth-8 pixmap: BadMatch) is an error, nothing is cached,
    /// and none of its requests' errors reaches the event queue.
    #[test]
    fn a_refused_corner_mask_is_an_error_and_not_cached() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let Some(f) = render_formats(&bed) else {
            return;
        };
        let root = bed.state.root;
        let made = super::super::frame::ensure_corner_mask(
            &mut bed.state.corner_masks,
            &bed.state.x,
            root,
            15,
            f.argb,
        );
        assert!(made.is_err(), "a wrong A8 format must fail: {made:?}");
        assert!(bed.state.corner_masks.is_empty(), "nothing cached");
        bed.settle();
        assert_eq!(bed.state.x_errors, Vec::<String>::new(), "no stray X error");
        // the right format is made and cached (the failure was the format)
        let made = super::super::frame::ensure_corner_mask(
            &mut bed.state.corner_masks,
            &bed.state.x,
            root,
            15,
            f.a8,
        );
        assert!(made.is_ok(), "{made:?}");
        assert!(bed.state.corner_masks.contains_key(&15));
        bed.settle();
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
    }

    /// S4: a slot pixmap the server refuses (a segment it never attached) is
    /// the error `ensure_copy_dst` returns (not the picture's that follows
    /// from it), and neither error reaches the event queue.
    #[test]
    fn a_refused_slot_pixmap_is_the_error_returned_and_leaves_no_x_error() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let Some(f) = render_formats(&bed) else {
            return;
        };
        // on the CPU path: no slot destination exists yet
        bed.state.copy_formats = None;
        let w = shown_plain(&mut bed, 160, 120);
        let root = bed.state.root;
        let x = &bed.state.x;
        let b = bed
            .state
            .windows
            .get_mut(&w)
            .and_then(|s| s.buffers.as_mut())
            .unwrap();
        let seg = b.seg;
        b.seg = x.generate_id().unwrap();
        let made = super::super::frame::ensure_copy_dst(x, root, b, 0, f);
        b.seg = seg;
        assert!(b.copy_dst[0].is_none(), "nothing kept");
        let e = format!("{:?}", made.expect_err("an unknown segment must fail"));
        assert!(
            e.contains("ShmBadSeg"),
            "the pixmap's error is the cause: {e}"
        );
        bed.settle();
        assert_eq!(bed.state.x_errors, Vec::<String>::new(), "no stray X error");
    }

    /// S4 (Fix 4 b): a framed RENDER window whose corner mask fails falls
    /// back to the CPU in that frame (and stays there), byte for byte the CPU
    /// window's, with no X error.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_failed_corner_mask_frame_is_painted_on_the_cpu() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let Some(f) = render_formats(&bed) else {
            return;
        };
        set_sync_scale(&mut bed, 1);
        // shown on the CPU, so no mask of this radius is cached yet
        bed.state.copy_formats = None;
        let cpu = shown_depth(&mut bed, 24, 220, 140);
        let render = shown_depth(&mut bed, 24, 220, 140);
        assert!(bed.state.corner_masks.is_empty());
        bed.state.copy_formats = Some(crate::xvfb::reverse::CopyFormats { a8: f.argb, ..f });
        force_path(&mut bed, cpu, false);
        force_path(&mut bed, render, true);
        let gcs = gcs_for(&bed, [cpu, render]);
        for (w, gc) in [(cpu, gcs[0]), (render, gcs[1])] {
            fill_colored(&bed, w, gc, &[(0, 0, 220, 140)], 0x0033_6699);
        }
        bed.settle();
        let s = &bed.state.windows[&render];
        assert_eq!(s.render_frames, 0, "the frame took the CPU path");
        assert!(s.render_failed, "and the window stays there");
        assert!(!s.buffers.as_ref().unwrap().render);
        assert!(bed.state.corner_masks.is_empty(), "no mask cached");
        assert_same_bytes(
            &attached_bytes(&bed, cpu),
            &attached_bytes(&bed, render),
            "the CPU fallback frame",
        );
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S5 (Fix 5): a RENDER window's first frame after a resize waits for
    /// three replies (GetGeometry at the naming, the new slot's destination
    /// check, the frame's sync), not five.
    #[test]
    fn a_resized_render_window_waits_for_three_replies() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        if render_formats(&bed).is_none() {
            return;
        }
        let w = shown_plain(&mut bed, 160, 120);
        force_path(&mut bed, w, true);
        bed.damaged(w);
        bed.settle();
        assert!(bed.state.windows[&w].source_picture.is_some());
        let [gc, _] = gcs_for(&bed, [w, w]);
        bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
        bed.resize(w, 200, 150);
        bed.settle();
        fill_colored(&bed, w, gc, &[(0, 0, 200, 150)], 0x0012_3456);
        bed.settle();
        let p = bed.state.paint_stats;
        assert_eq!(p.frames, 1, "one frame after the resize: {p:?}");
        assert_eq!(buffer_size(&bed, w), (200, 150), "reallocated");
        assert!(
            p.sync_replies <= 3,
            "GetGeometry, the destination check and the sync: {p:?}"
        );
        assert_eq!(render_counts(&bed, w).0, 2, "both frames through RENDER");
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S5 (Fix 5): a CPU window's naming is one reply and makes no RENDER
    /// picture.
    #[test]
    fn a_cpu_window_names_its_pixmap_with_one_reply_and_no_picture() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let Some(f) = render_formats(&bed) else {
            return;
        };
        // shown on the CPU from its first frame (no RENDER resource yet),
        // then kept there with RENDER available
        bed.state.copy_formats = None;
        let w = shown_plain(&mut bed, 160, 120);
        bed.state.copy_formats = Some(f);
        force_path(&mut bed, w, false);
        bed.damaged(w);
        bed.settle();
        let [gc, _] = gcs_for(&bed, [w, w]);
        bed.client.sync().unwrap();
        let counts = resource_counts(&bed);
        bed.state.paint_stats = crate::xvfb::reverse::PaintStats::default();
        bed.resize(w, 200, 150);
        bed.settle();
        fill_colored(&bed, w, gc, &[(0, 0, 200, 150)], 0x0012_3456);
        bed.settle();
        let p = bed.state.paint_stats;
        assert_eq!(p.frames, 1, "one frame after the resize: {p:?}");
        assert!(bed.state.windows[&w].source_picture.is_none());
        assert_eq!(
            p.sync_replies,
            1 + p.image_requests,
            "the naming's one check plus one reply per GetImage: {p:?}"
        );
        assert_eq!(
            resource_counts(&bed).1,
            counts.1,
            "no RENDER picture for a CPU window's pixmap"
        );
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S5 (Fix 5): a framed window too small for RENDER at S = 2 (40 px <
    /// 2r = 60) becomes RENDER at S = 1 (2r = 30) without a rename (a scale
    /// change keeps the X size): its source picture is made lazily on that
    /// first RENDER frame.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_that_becomes_render_at_a_scale_change_gets_its_picture_lazily() {
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        if render_formats(&bed).is_none() {
            return;
        }
        set_sync_scale(&mut bed, 2);
        let w = shown_depth(&mut bed, 24, 40, 40);
        let pixmap = {
            let s = &bed.state.windows[&w];
            assert!(
                !s.buffers.as_ref().unwrap().render,
                "40 px < 2r = 60 at S = 2"
            );
            assert!(s.source_picture.is_none(), "no picture on the CPU path");
            s.pixmap.expect("named")
        };
        let at = buffer_size(&bed, w);
        set_sync_scale(&mut bed, 1);
        bed.damaged(w);
        bed.settle();
        let s = &bed.state.windows[&w];
        assert_ne!(buffer_size(&bed, w), at, "reallocated at S = 1");
        assert!(
            s.buffers.as_ref().unwrap().render,
            "40 px >= 2r = 30 at S = 1"
        );
        assert_eq!(s.pixmap, Some(pixmap), "not renamed");
        assert!(s.source_picture.is_some(), "the picture was made lazily");
        assert!(s.render_frames >= 1, "and the frame went through RENDER");
        assert_eq!(bed.state.x_errors, Vec::<String>::new());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    /// S6 (Fix 6): the formats are matched by their channel shifts too: BGR
    /// formats with the same masks listed first are not taken.
    #[test]
    fn copy_formats_are_chosen_by_channel_shifts_not_only_masks() {
        use x11rb::protocol::render::{
            Directformat, PictType, Pictforminfo, QueryPictFormatsReply,
        };
        // id, depth, (alpha shift, mask), red, green, blue shifts, RGB mask
        let format =
            |id: u32, depth: u8, alpha: (u16, u16), rgb: (u16, u16, u16), mask: u16| Pictforminfo {
                id,
                type_: PictType::DIRECT,
                depth,
                direct: Directformat {
                    red_shift: rgb.0,
                    red_mask: mask,
                    green_shift: rgb.1,
                    green_mask: mask,
                    blue_shift: rgb.2,
                    blue_mask: mask,
                    alpha_shift: alpha.0,
                    alpha_mask: alpha.1,
                },
                colormap: 0,
            };
        let reply = QueryPictFormatsReply {
            sequence: 0,
            length: 0,
            num_depths: 0,
            num_visuals: 0,
            formats: vec![
                format(1, 32, (24, 0xff), (0, 8, 16), 0xff), // a8b8g8r8
                format(2, 24, (0, 0), (0, 8, 16), 0xff),     // x8b8g8r8
                format(3, 32, (0, 0xff), (24, 16, 8), 0xff), // b8g8r8a8
                format(4, 32, (24, 0xff), (16, 8, 0), 0xff), // a8r8g8b8
                format(5, 24, (0, 0), (16, 8, 0), 0xff),     // x8r8g8b8
                format(6, 8, (0, 0xff), (0, 0, 0), 0),       // a8
            ],
            screens: Vec::new(),
            subpixels: Vec::new(),
        };
        let f = super::super::copy_formats_from(&reply).expect("all three are listed");
        assert_eq!((f.argb, f.xrgb, f.a8), (4, 5, 6), "the RGB-order formats");
        // without a8r8g8b8 there is no ARGB format to take
        let mut bgr = reply.clone();
        bgr.formats.retain(|f| f.id != 4);
        assert!(super::super::copy_formats_from(&bgr).is_none());
    }

    /// The client's next event matching `want`, within `ms`. Nothing flushes the bridge's connection here: what
    /// this waits for must already be on the wire.
    fn wait_for_event(
        client: &RustConnection,
        ms: i32,
        want: impl Fn(&x11rb::protocol::Event) -> bool,
    ) -> Option<x11rb::protocol::Event> {
        use std::os::fd::AsRawFd as _;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms as u64);
        loop {
            if let Some(ev) = client.poll_for_event().unwrap() {
                if want(&ev) {
                    return Some(ev);
                }
                continue; // (a MappingNotify reaches every client)
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let left = u32::try_from((deadline - now).as_millis())
                .unwrap_or(u32::MAX)
                .min(i32::MAX as u32) as i32;
            let mut pfd = libc::pollfd {
                fd: client.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pfd, 1, left.max(1)) } < 0 {
                return None;
            }
        }
    }

    #[test]
    fn an_injected_button_reaches_the_x_server_before_the_loop_flushes() {
        // ux/input-flush: the XTest press of a click used to wait for the loop's flush, which is after
        // after_dispatch's repaints (headers, shadows); it leaves with the input event now, before any pass runs
        let mut bed = bed!(true, []);
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        // the reverse pointer over the window, then the press (BTN_LEFT, as
        // wl_pointer gives it): both are on the wire when the calls return
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.button(0x110, true);
        let press = wait_for_event(&bed.client, 1000, |ev| {
            matches!(ev, x11rb::protocol::Event::ButtonPress(_))
        })
        .expect("the press is on the wire before any pass ran");
        assert!(
            matches!(press, x11rb::protocol::Event::ButtonPress(e) if e.event == w && e.detail == 1),
            "{press:?}"
        );
    }

    #[test]
    fn an_injected_key_reaches_the_x_server_before_the_loop_flushes() {
        // ux/input-flush, the keyboard: the key leaves with its input event, not with the loop's flush after the
        // repaints
        let mut bed = bed!(true, []);
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS),
            )
            .unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        // the reverse keyboard on the window, then the key (evdev 30, keycode
        // 38): both are on the wire when the calls return
        bed.state.focus_x(w);
        bed.state.key(30, true);
        let press = wait_for_event(&bed.client, 1000, |ev| {
            matches!(ev, x11rb::protocol::Event::KeyPress(_))
        })
        .expect("the key is on the wire before any pass ran");
        assert!(
            matches!(press, x11rb::protocol::Event::KeyPress(e) if e.event == w && e.detail == 38),
            "{press:?}"
        );
    }

    #[test]
    fn an_event_read_into_the_queue_before_the_poll_is_worked_in_the_same_pass() {
        // ux/input-flush: the events first_frames_sized's replies pulled into x11rb's queue waited for the next
        // pass (the poll slept on the empty socket, up to a second, without the window sync's own traffic); they
        // are worked before the flush now, which is where the poll waits
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        assert_eq!(bed.state.windows[&w].csd, None);
        // the window paints its first frame in first_frames_sized: its reply
        // read is the pass's last read of X, and it pulls the answers' events
        // into the queue. While first_size is set, the paint of the dirty
        // loop before it does nothing (frame.rs), so the read happens in
        // first_frames_sized alone
        {
            let s = bed.state.windows.get_mut(&w).unwrap();
            s.frames = 0;
            s.buffers = None;
            s.dirty = true;
            s.first_size = true;
        }
        // a property change queued on the bridge's own connection, unflushed:
        // its PropertyNotify comes out with the reply read above
        let gtk = bed.atom(b"_GTK_FRAME_EXTENTS");
        bed.state
            .x
            .change_property32(
                PropMode::REPLACE,
                w,
                gtk,
                x11rb::protocol::xproto::AtomEnum::CARDINAL,
                &[24u32, 24, 24, 24],
            )
            .unwrap();
        bed.turn();
        let s = &bed.state.windows[&w];
        assert!(
            s.csd.is_some(),
            "the PropertyNotify was worked before the pass ended: {:?}",
            s.csd
        );
        assert!(
            bed.state.x.poll_for_event().unwrap().is_none(),
            "nothing waits in the queue for the poll"
        );
    }
    #[test]
    fn a_gtk_csd_titlebar_press_opens_gnomes_window_menu_at_the_pointer() {
        let mut bed = bed!(true, []);
        let w = bed.window((40, 60, 300, 200), false, &[]);
        bed.settle();
        let toplevel = match &bed.state.windows[&w].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };
        let seat = bed.state.seat.as_ref().expect("a seat").id().protocol_id();
        // the press GTK saw on this window; a later press on another surface
        // must not supply its serial
        bed.state.press_serial = 999;
        bed.state.windows.get_mut(&w).unwrap().press_serial = 1234;
        let (_, lines) = crate::logcap::capture(|| {
            bed.gtk_show_window_menu(w, 140, 120);
            bed.settle();
        });
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(
            books.show_window_menus,
            vec![(toplevel, seat, 1234, 100, 60)],
            "{lines:?}"
        );
    }

    #[test]
    fn _net_wm_moveresize_cancel_is_a_logged_no_op() {
        let mut bed = bed!(true, []);
        let w = bed.window((40, 60, 300, 200), false, &[]);
        bed.settle();
        let (_, lines) = crate::logcap::capture(|| {
            bed.moveresize(w, 11, 1);
            bed.settle();
        });
        assert!(
            lines
                .iter()
                .any(|(_, l)| l.contains("cancel") && l.contains("nothing to cancel")),
            "{lines:?}"
        );
        assert!(bed.mutter.books().show_window_menus.is_empty());
        assert!(bed.mutter.books().errors.is_empty());
    }

    #[test]
    fn a_wm_class_change_after_map_sends_a_new_app_id_once() {
        let mut bed = bed!(true, []);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "xwlbridge-reverse-app-id-{}-{nanos}",
            std::process::id()
        ));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        for id in ["old", "new"] {
            std::fs::write(
                apps.join(format!("{id}.desktop")),
                "[Desktop Entry]\nType=Application\nName=X\n",
            )
            .unwrap();
        }
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        bed.state.desktop_index_checked = Some(Instant::now());

        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"old\0Old\0",
            )
            .unwrap();
        bed.client.map_window(id).unwrap();
        bed.settle();
        assert_eq!(
            bed.mutter.books().app_ids.last().map(|(_, s)| s.as_str()),
            Some("old")
        );

        bed.client
            .change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"new\0New\0",
            )
            .unwrap();
        bed.settle();
        assert_eq!(
            bed.mutter.books().app_ids.last().map(|(_, s)| s.as_str()),
            Some("new")
        );
        let sent = bed.mutter.books().app_ids.len();

        // the same values again: nothing is sent
        bed.client
            .change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"new\0New\0",
            )
            .unwrap();
        bed.settle();
        assert_eq!(bed.mutter.books().app_ids.len(), sent);
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn toplevel_of(bed: &Bed, w: Window) -> u32 {
        match &bed.state.windows[&w].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        }
    }

    #[test]
    fn a_compound_text_wm_name_reaches_the_desktop_decoded() {
        let mut bed = bed!(true, []);
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let compound = bed.atom(b"COMPOUND_TEXT");
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                u32::from(AtomEnum::WM_NAME),
                compound,
                b"Gr\x1b-A\xfc\xdfe",
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let toplevel = toplevel_of(&bed, w);
        let books = bed.mutter.books();
        assert_eq!(
            books
                .titles
                .iter()
                .filter(|(t, _)| *t == toplevel)
                .map(|(_, title)| title.as_str())
                .next_back(),
            Some("Grüße"),
            "{:?}",
            books.titles
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_4000_character_title_is_sent_cut_to_512_characters() {
        let mut bed = bed!(true, []);
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let net = bed.atom(b"_NET_WM_NAME");
        let utf8 = bed.atom(b"UTF8_STRING");
        bed.client
            .change_property8(PropMode::REPLACE, w, net, utf8, "x".repeat(4000).as_bytes())
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let toplevel = toplevel_of(&bed, w);
        let books = bed.mutter.books();
        assert_eq!(
            books
                .titles
                .iter()
                .filter(|(t, _)| *t == toplevel)
                .map(|(_, title)| title.as_str())
                .next_back(),
            Some("x".repeat(512).as_str()),
            "{:?}",
            books.titles
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn a_4000_character_multibyte_title_is_cut_only_by_the_request() {
        let mut bed = bed!(true, []);
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let net = bed.atom(b"_NET_WM_NAME");
        let utf8 = bed.atom(b"UTF8_STRING");
        bed.client
            .change_property8(PropMode::REPLACE, w, net, utf8, "é".repeat(4000).as_bytes())
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let toplevel = toplevel_of(&bed, w);
        let books = bed.mutter.books();
        // mutter's rule keeps all 4000 (the first 513 bytes hold 256
        // characters); one set_title carries 2041 of them, 4082 bytes
        assert_eq!(
            books
                .titles
                .iter()
                .filter(|(t, _)| *t == toplevel)
                .map(|(_, title)| title.as_str())
                .next_back(),
            Some("é".repeat(2041).as_str()),
            "{:?}",
            books.titles
        );
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn another_hosts_client_gets_the_suffix_and_the_visible_name() {
        let mut bed = bed!(true, []);
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let net = bed.atom(b"_NET_WM_NAME");
        let utf8 = bed.atom(b"UTF8_STRING");
        let machine = bed.atom(b"WM_CLIENT_MACHINE");
        let visible = bed.atom(b"_NET_WM_VISIBLE_NAME");
        bed.client
            .change_property8(PropMode::REPLACE, w, net, utf8, b"title")
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                machine,
                AtomEnum::STRING,
                b"otherhost",
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let toplevel = toplevel_of(&bed, w);
        {
            let books = bed.mutter.books();
            assert_eq!(
                books
                    .titles
                    .iter()
                    .filter(|(t, _)| *t == toplevel)
                    .map(|(_, title)| title.as_str())
                    .next_back(),
                Some("title (on otherhost)"),
                "{:?}",
                books.titles
            );
            assert_eq!(books.errors, Vec::<String>::new());
        }
        let shown = bed
            .client
            .get_property(false, w, visible, utf8, 0, 1024)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(shown.value, b"title (on otherhost)");
    }

    #[test]
    fn this_hosts_client_gets_no_suffix_and_no_visible_name() {
        let mut bed = bed!(true, []);
        let w = unmapped_window(&bed, (20, 20, 200, 150));
        let net = bed.atom(b"_NET_WM_NAME");
        let utf8 = bed.atom(b"UTF8_STRING");
        let machine = bed.atom(b"WM_CLIENT_MACHINE");
        let visible = bed.atom(b"_NET_WM_VISIBLE_NAME");
        bed.client
            .change_property8(PropMode::REPLACE, w, net, utf8, b"title")
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                machine,
                AtomEnum::STRING,
                crate::xvfb::text::local_hostname().as_bytes(),
            )
            .unwrap();
        bed.client.map_window(w).unwrap();
        bed.settle();
        let toplevel = toplevel_of(&bed, w);
        {
            let books = bed.mutter.books();
            assert_eq!(
                books
                    .titles
                    .iter()
                    .filter(|(t, _)| *t == toplevel)
                    .map(|(_, title)| title.as_str())
                    .next_back(),
                Some("title"),
                "{:?}",
                books.titles
            );
            assert_eq!(books.errors, Vec::<String>::new());
        }
        let reply = bed
            .client
            .get_property(false, w, visible, utf8, 0, 1024)
            .unwrap()
            .reply()
            .unwrap();
        assert!(reply.value.is_empty(), "{reply:?}");
        // a later change to another machine follows (PropertyNotify)
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                machine,
                AtomEnum::STRING,
                b"otherhost",
            )
            .unwrap();
        bed.settle();
        let shown = bed
            .client
            .get_property(false, w, visible, utf8, 0, 1024)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(shown.value, b"title (on otherhost)");
    }

    #[test]
    fn an_unmatched_window_gets_a_generated_entry_and_resends_its_app_id() {
        let mut bed = bed!(true, []);
        // its windows never draw: the entry is due at the turn after the show (v_firstframe A3)
        bed.state.pending_entry_bound = Duration::ZERO;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "xwlbridge-reverse-generated-{}-{nanos}",
            std::process::id()
        ));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("matched.desktop"),
            "[Desktop Entry]\nType=Application\nName=Matched\nStartupWMClass=matched\n",
        )
        .unwrap();
        bed.state.desktop_files = true;
        bed.state.desktop_files_dir = Some(apps.clone());
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps.clone()],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        bed.state.desktop_index_checked = Some(Instant::now());

        let matched = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                matched,
                bed.root,
                20,
                20,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                matched,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"matched\0Matched\0",
            )
            .unwrap();
        bed.client.map_window(matched).unwrap();
        bed.settle();
        assert!(!apps.join("xwlbridge-matched.desktop").exists());
        let matched_toplevel = match &bed.state.windows[&matched].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };

        let unmatched = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                unmatched,
                bed.root,
                40,
                40,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                unmatched,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"unmatched\0Unmatched\0",
            )
            .unwrap();
        bed.client.map_window(unmatched).unwrap();
        bed.settle();
        let path = apps.join("xwlbridge-Unmatched.desktop");
        let entry = std::fs::read_to_string(&path).unwrap();
        assert!(entry.contains("StartupWMClass=Unmatched"), "{entry}");
        assert!(crate::xvfb::identity::is_generated(&entry));
        let toplevel = match &bed.state.windows[&unmatched].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };
        let app_ids = |bed: &Bed, toplevel: u32| {
            bed.mutter
                .books()
                .app_ids
                .iter()
                .filter(|(t, _)| *t == toplevel)
                .map(|(_, id)| id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(app_ids(&bed, toplevel), ["Unmatched"]);
        assert_eq!(app_ids(&bed, matched_toplevel), ["matched"]);
        // the extension is not there, so the 1 s and 3 s resends have the 8 s
        // fallback behind them
        assert_eq!(bed.state.desktop_resends.len(), 3);
        assert!(
            bed.state.desktop_resends[2]
                .2
                .saturating_duration_since(Instant::now())
                > Duration::from_secs(7)
        );

        for expected in 2..=4 {
            bed.state.desktop_resends[0].2 = Instant::now() - Duration::from_millis(1);
            bed.state.desktop_resends_due();
            bed.settle();
            let got = app_ids(&bed, toplevel);
            assert_eq!(got.len(), expected, "{got:?}");
            assert!(got.iter().all(|id| id == "Unmatched"), "{got:?}");
        }
        assert!(bed.state.desktop_resends.is_empty());

        // the shell rescanned its applications: the generated window's app id
        // is sent once more, while the one matching an installed app is left
        // alone
        let generated_before = app_ids(&bed, toplevel).len();
        let matched_before = app_ids(&bed, matched_toplevel).len();
        bed.state
            .sync_event(crate::xvfb::winsync::Event::AppsChanged(0));
        bed.settle();
        let generated = app_ids(&bed, toplevel);
        assert_eq!(generated.len(), generated_before + 1, "{generated:?}");
        assert!(
            generated.iter().all(|id| id == "Unmatched"),
            "{generated:?}"
        );
        assert_eq!(
            app_ids(&bed, matched_toplevel).len(),
            matched_before,
            "an installed app's window is not resent"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// V36 tests: desktop files on, in a fresh data home (`.0`) whose
    /// applications directory (`.1`) is the index's only one. The early
    /// decision waits an hour, so only [`expire_early`] makes it due: what a
    /// test sees never depends on how fast the host runs it.
    fn early_home(bed: &mut Bed, tag: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "xwlbridge-reverse-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        bed.state.desktop_files = true;
        bed.state.desktop_files_dir = Some(apps.clone());
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps.clone()],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        bed.state.desktop_index_checked = Some(Instant::now());
        bed.state.early_delay = Duration::from_secs(3600);
        (root, apps)
    }

    /// Every armed early decision is due (as when its 250 ms passed), and the
    /// bridge's loop runs them.
    fn expire_early(bed: &mut Bed) {
        for at in bed.state.early_windows.values_mut().flatten() {
            *at = Instant::now() - Duration::from_millis(1);
        }
        bed.settle();
    }

    /// An unmapped top-level of the client: `WM_CLASS` (`instance\0Class\0`)
    /// unless empty, and `WM_NORMAL_HINTS` (PSize) when `hints`.
    fn unmapped(bed: &Bed, class: &[u8], hints: bool) -> Window {
        let w = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w,
                bed.root,
                30,
                30,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        if !class.is_empty() {
            bed.client
                .change_property8(
                    PropMode::REPLACE,
                    w,
                    AtomEnum::WM_CLASS,
                    AtomEnum::STRING,
                    class,
                )
                .unwrap();
        }
        if hints {
            normal_hints(bed, w);
        }
        w
    }

    /// `WM_NORMAL_HINTS` with PSize 200x150, as a toolkit sets it before the map.
    fn normal_hints(bed: &Bed, w: Window) {
        let mut words = [0u32; 18];
        words[0] = 1 << 3;
        (words[3], words[4]) = (200, 150);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &words,
            )
            .unwrap();
    }

    /// A 64x64 `_NET_WM_ICON` of one colour.
    fn early_icon(bed: &Bed, w: Window, argb: u32) {
        let atom = bed.atom(b"_NET_WM_ICON");
        let mut words = vec![64, 64];
        words.extend(std::iter::repeat_n(argb, 64 * 64));
        bed.client
            .change_property32(PropMode::REPLACE, w, atom, AtomEnum::CARDINAL, &words)
            .unwrap();
    }

    /// A WINDOW property of `w`.
    fn window_prop(bed: &Bed, w: Window, name: &[u8], value: Window) {
        let atom = bed.atom(name);
        bed.client
            .change_property32(PropMode::REPLACE, w, atom, AtomEnum::WINDOW, &[value])
            .unwrap();
    }

    /// This process's early-entry list in the data home `root`, if there is one.
    fn early_list(root: &std::path::Path) -> Option<String> {
        use crate::xvfb::identity;
        let owner = identity::EarlyOwner::current().unwrap();
        std::fs::read_to_string(identity::early_list_path(
            &root.join(identity::EARLY_LIST_DIR),
            owner,
        ))
        .ok()
    }

    /// The entry's `Icon=` file.
    fn entry_icon(entry: &str) -> PathBuf {
        entry
            .lines()
            .find_map(|l| l.strip_prefix("Icon=").map(PathBuf::from))
            .expect("Icon= in the generated entry")
    }

    /// The app ids sent for `w`'s toplevel.
    fn sent_app_ids(bed: &Bed, w: Window) -> Vec<String> {
        let toplevel = match &bed.state.windows[&w].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };
        bed.mutter
            .books()
            .app_ids
            .iter()
            .filter(|(t, _)| *t == toplevel)
            .map(|(_, id)| id.clone())
            .collect()
    }

    fn unmapped_now(bed: &Bed, w: Window) -> bool {
        bed.client
            .get_window_attributes(w)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
            == x11rb::protocol::xproto::MapState::UNMAPPED
    }

    #[test]
    fn an_unmatched_windows_generated_entry_is_written_before_its_map() {
        // V36: a prepared top-level (WM_CLASS and WM_NORMAL_HINTS, unmapped)
        // gets its generated entry at its early deadline, not at the map; the
        // map's refresh sees the same contents and writes nothing twice. The
        // early entry is still cleaned as before when it goes stale.
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early");
        let w = unmapped(&bed, b"early\0Early\0", true);
        bed.settle();
        expire_early(&mut bed);
        assert!(unmapped_now(&bed, w), "the window is not mapped yet");
        assert!(!bed.state.windows.contains_key(&w));
        let path = apps.join("xwlbridge-Early.desktop");
        let entry = std::fs::read_to_string(&path).unwrap();
        assert!(entry.contains("StartupWMClass=Early"), "{entry}");
        assert!(crate::xvfb::identity::is_generated(&entry));
        assert_eq!(bed.state.desktop_resends.len(), 3);
        assert!(bed.mutter.books().app_ids.is_empty());

        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(sent_app_ids(&bed, w), ["Early"]);
        // the early write scheduled its resends; the map's refresh found the
        // same contents (WriteOutcome::Unchanged) and scheduled none
        assert_eq!(bed.state.desktop_resends.len(), 3);
        assert_eq!(bed.state.generated_writes, 1);

        // the early entry is removed like any other when stale
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60))
            .unwrap();
        drop(file);
        assert_eq!(crate::xvfb::identity::clean_generated(&apps).unwrap(), 1);
        assert!(!path.exists());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_early_entry_waits_for_properties_set_after_the_create() {
        // V36 T1: WM_CLASS and WM_NORMAL_HINTS come in a later flush than the
        // CreateNotify, after the decision armed there found nothing to write:
        // their PropertyNotify arms it again, and the entry is written while
        // the window is still unmapped
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t1");
        let w = unmapped(&bed, b"", false);
        bed.settle();
        assert!(bed.state.early_windows.contains_key(&w));
        expire_early(&mut bed);
        assert_eq!(bed.state.early_windows.get(&w), Some(&None));
        let path = apps.join("xwlbridge-Later.desktop");
        assert!(!path.exists());

        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"later\0Later\0",
            )
            .unwrap();
        normal_hints(&bed, w);
        bed.settle();
        assert!(!path.exists(), "nothing before the deadline");
        expire_early(&mut bed);
        assert!(unmapped_now(&bed, w));
        let entry = std::fs::read_to_string(&path).unwrap();
        assert!(entry.contains("StartupWMClass=Later"), "{entry}");
        assert_eq!(bed.state.generated_writes, 1);
        let list = early_list(&root).expect("the entry is listed");
        assert!(list.contains(path.to_str().unwrap()), "{list}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_early_entry_is_one_write_for_a_burst_of_properties() {
        // V36 T2: WM_CLASS and hints, then _NET_WM_ICON 100 ms later in a
        // separate flush, unmapped: one write, which has the icon
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t2");
        let w = unmapped(&bed, b"burst\0Burst\0", true);
        bed.settle();
        std::thread::sleep(Duration::from_millis(100));
        early_icon(&bed, w, 0xff33_6699);
        bed.settle();
        expire_early(&mut bed);
        assert!(unmapped_now(&bed, w));
        let entry = std::fs::read_to_string(apps.join("xwlbridge-Burst.desktop")).unwrap();
        assert!(entry_icon(&entry).is_file(), "{entry}");
        assert_eq!(bed.state.generated_writes, 1, "one write for the burst");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_early_entry_is_refreshed_before_the_map_for_its_own_client() {
        // V36: an icon set after the early write, before the map: the entry
        // matches now, but it is this client's own provisional one, so it is
        // refreshed at the icon's deadline (not at the map, where a rewrite
        // would be a visible swap); the map then writes nothing
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-refresh");
        let w = unmapped(&bed, b"refresh\0Refresh\0", true);
        bed.settle();
        expire_early(&mut bed);
        let path = apps.join("xwlbridge-Refresh.desktop");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("Icon="));
        early_icon(&bed, w, 0xff70_8090);
        bed.settle();
        expire_early(&mut bed);
        let entry = std::fs::read_to_string(&path).unwrap();
        assert!(entry_icon(&entry).is_file(), "{entry}");
        assert_eq!(bed.state.generated_writes, 2);
        let list = early_list(&root).unwrap();
        let hash = crate::xvfb::identity::entry_hash(&entry);
        assert!(
            list.contains(&format!("{hash:016x} ")),
            "the list has the new contents: {list}"
        );
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(bed.state.generated_writes, 2, "nothing at the map");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_window_mapped_before_its_deadline_is_written_once_at_its_map() {
        // V36 T3: mapped 100 ms after WM_CLASS: no early write, one write at
        // the map, and no provisional entry
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t3");
        // it never draws: its entry is due at the turn after the show (v_firstframe A3)
        bed.state.pending_entry_bound = Duration::ZERO;
        let w = unmapped(&bed, b"prompt\0Prompt\0", true);
        bed.settle();
        std::thread::sleep(Duration::from_millis(100));
        let path = apps.join("xwlbridge-Prompt.desktop");
        assert!(!path.exists(), "no early write before its deadline");
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert!(
            !bed.state.early_windows.contains_key(&w),
            "the map cancels it"
        );
        expire_early(&mut bed);
        let entry = std::fs::read_to_string(&path).unwrap();
        assert!(entry.contains("StartupWMClass=Prompt"), "{entry}");
        assert_eq!(bed.state.generated_writes, 1);
        assert!(bed.state.provisional.lock().unwrap().entries.is_empty());
        assert_eq!(early_list(&root), None);
        assert_eq!(sent_app_ids(&bed, w), ["Prompt"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_early_entry_for_leaders_helpers_and_unprepared_windows() {
        // V36 T4: leaders (named by another window of the client, or leading
        // themselves without a window type), InputOnly and override-redirect
        // windows, an empty class half, no hints and no type, and an embed
        // client get no entry before a map; a typed top-level (the control)
        // gets one
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t4");
        let leader = unmapped(&bed, b"leadera\0Leadera\0", true);
        let follower = unmapped(&bed, b"", false);
        window_prop(&bed, follower, b"WM_CLIENT_LEADER", leader);
        let group = unmapped(&bed, b"groupb\0Groupb\0", true);
        let member = unmapped(&bed, b"", false);
        let mut hints = [0u32; 9];
        hints[0] = 1 << 6;
        hints[8] = group;
        bed.client
            .change_property32(
                PropMode::REPLACE,
                member,
                AtomEnum::WM_HINTS,
                AtomEnum::WM_HINTS,
                &hints,
            )
            .unwrap();
        let selfled = unmapped(&bed, b"selfc\0Selfc\0", true);
        window_prop(&bed, selfled, b"WM_CLIENT_LEADER", selfled);
        let input_only = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                input_only,
                bed.root,
                0,
                0,
                10,
                10,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                input_only,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"inputd\0Inputd\0",
            )
            .unwrap();
        normal_hints(&bed, input_only);
        let or = unmapped(&bed, b"ore\0Ore\0", true);
        bed.client
            .change_window_attributes(or, &ChangeWindowAttributesAux::new().override_redirect(1))
            .unwrap();
        unmapped(&bed, b"emptyf\0\0", true);
        unmapped(&bed, b"bareg\0Bareg\0", false);
        let embed = unmapped(&bed, b"embedh\0Embedh\0", true);
        let xembed = bed.atom(b"_XEMBED_INFO");
        bed.client
            .change_property32(PropMode::REPLACE, embed, xembed, xembed, &[0, 1])
            .unwrap();
        let typed = unmapped(&bed, b"typedi\0Typedi\0", false);
        let window_type = bed.atom(b"_NET_WM_WINDOW_TYPE");
        let normal = bed.atom(b"_NET_WM_WINDOW_TYPE_NORMAL");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                typed,
                window_type,
                AtomEnum::ATOM,
                &[normal],
            )
            .unwrap();
        bed.settle();
        expire_early(&mut bed);
        let written = |name: &str| apps.join(format!("xwlbridge-{name}.desktop")).exists();
        assert!(
            written("Typedi"),
            "the control: a typed top-level is written"
        );
        for (name, what) in [
            ("Leadera", "a window another names as WM_CLIENT_LEADER"),
            ("Groupb", "a window another names as WM_HINTS window_group"),
            ("Selfc", "its own WM_CLIENT_LEADER without a window type"),
            ("Inputd", "an InputOnly window"),
            ("Ore", "an override-redirect window"),
            ("emptyf", "an empty class half"),
            ("Bareg", "no WM_NORMAL_HINTS and no _NET_WM_WINDOW_TYPE"),
            ("Embedh", "an embed client (_XEMBED_INFO)"),
        ] {
            assert!(!written(name), "{what}: no early entry");
        }
        assert_eq!(bed.state.generated_writes, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_early_entry_goes_with_its_never_mapped_window() {
        // V36 T5: an eligible window that never maps: the entry is written at
        // the deadline and goes (with its PNG and its list line) when the
        // window is destroyed, or reparented away from the root
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t5");
        let w = unmapped(&bed, b"latent\0Latent\0", true);
        early_icon(&bed, w, 0xff10_2030);
        let moved = unmapped(&bed, b"moved\0Moved\0", true);
        bed.settle();
        expire_early(&mut bed);
        let path = apps.join("xwlbridge-Latent.desktop");
        let moved_path = apps.join("xwlbridge-Moved.desktop");
        let png = entry_icon(&std::fs::read_to_string(&path).unwrap());
        assert!(png.is_file());
        assert!(moved_path.exists());
        let list = early_list(&root).unwrap();
        assert!(list.contains(path.to_str().unwrap()), "{list}");

        bed.client.destroy_window(w).unwrap();
        bed.settle();
        assert!(!path.exists(), "the entry goes with its window");
        assert!(!png.exists(), "and its PNG");
        let list = early_list(&root).unwrap();
        assert!(!list.contains(path.to_str().unwrap()), "{list}");

        let parent = unmapped(&bed, b"", false);
        bed.client.reparent_window(moved, parent, 0, 0).unwrap();
        bed.settle();
        assert!(!moved_path.exists(), "a window reparented away keeps none");
        assert_eq!(early_list(&root), None, "the list goes when empty");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_early_entry_used_by_a_shown_window_stays() {
        // V36 T6: written early, then the window maps with that app id (it is
        // confirmed) and is destroyed: the entry stays, written once
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t6");
        let w = unmapped(&bed, b"used\0Used\0", true);
        bed.settle();
        expire_early(&mut bed);
        let path = apps.join("xwlbridge-Used.desktop");
        assert!(path.exists());
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(sent_app_ids(&bed, w), ["Used"]);
        assert!(bed.state.provisional.lock().unwrap().entries.is_empty());
        assert_eq!(early_list(&root), None);
        bed.client.destroy_window(w).unwrap();
        bed.settle();
        assert!(path.exists(), "a used entry lives like any generated one");
        assert_eq!(bed.state.generated_writes, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_matched_generated_entry_of_an_earlier_run_is_left_alone() {
        // V36 T7: an earlier run's generated entry (same StartupWMClass,
        // another Exec: the app started by another path, or the bridge
        // moved) that the index matches is not rewritten, before the map or
        // at it: the shell's app would go stale and swap the shown window
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t7");
        let path = apps.join("xwlbridge-Older.desktop");
        let earlier = crate::xvfb::identity::generated_entry(
            "Older",
            "Older",
            "/old/bin/xwlbridge",
            Some("/usr/bin/older"),
            None,
        );
        std::fs::write(&path, &earlier).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60))
            .unwrap();
        drop(file);
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps.clone()],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        let w = unmapped(&bed, b"older\0Older\0", true);
        bed.settle();
        expire_early(&mut bed);
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(sent_app_ids(&bed, w), ["Older"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), earlier);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        assert_eq!(bed.state.generated_writes, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wm_class_change_before_the_map_moves_the_early_entry() {
        // V36 T9: WM_CLASS changed after the early write, before the map: the
        // old entry goes at once, the new one is written once at its own
        // deadline
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-t9");
        let w = unmapped(&bed, b"first\0First\0", true);
        bed.settle();
        expire_early(&mut bed);
        let first = apps.join("xwlbridge-First.desktop");
        let second = apps.join("xwlbridge-Second.desktop");
        assert!(first.exists());
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"second\0Second\0",
            )
            .unwrap();
        bed.settle();
        assert!(!first.exists(), "the old identity's entry goes");
        assert!(!second.exists(), "the new one waits for its deadline");
        expire_early(&mut bed);
        assert!(second.exists());
        assert_eq!(bed.state.generated_writes, 2);
        let list = early_list(&root).unwrap();
        assert!(list.contains(second.to_str().unwrap()), "{list}");
        assert!(!list.contains(first.to_str().unwrap()), "{list}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_early_entry_is_kept_for_another_prepared_window_of_its_client() {
        // V36: two prepared windows of one client with the same app id (a
        // window re-made before its show): one write; the writer's destroy
        // hands the entry to the other, whose destroy removes it
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-heir");
        let a = unmapped(&bed, b"twice\0Twice\0", true);
        let b = unmapped(&bed, b"twice\0Twice\0", true);
        bed.settle();
        expire_early(&mut bed);
        let path = apps.join("xwlbridge-Twice.desktop");
        assert!(path.exists());
        assert_eq!(bed.state.generated_writes, 1);
        let writer = bed.state.provisional.lock().unwrap().entries[0].writer;
        let heir = if writer == a { b } else { a };
        bed.client.destroy_window(writer).unwrap();
        bed.settle();
        assert!(path.exists(), "kept for the other prepared window");
        assert_eq!(
            bed.state.provisional.lock().unwrap().entries[0].writer,
            heir
        );
        bed.client.destroy_window(heir).unwrap();
        bed.settle();
        assert!(!path.exists(), "no window of it is left");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_clean_exit_removes_the_early_entries_nobody_used() {
        // V36: the bridge's clean exit removes its unconfirmed early entries
        // (with their PNGs and the list), keeps a confirmed one, and writes no
        // early entry after it
        let mut bed = bed!(true, []);
        let (root, apps) = early_home(&mut bed, "early-exit");
        let w = unmapped(&bed, b"exiting\0Exiting\0", true);
        early_icon(&bed, w, 0xff40_5060);
        let shown = unmapped(&bed, b"shown\0Shown\0", true);
        bed.settle();
        expire_early(&mut bed);
        let path = apps.join("xwlbridge-Exiting.desktop");
        let shown_path = apps.join("xwlbridge-Shown.desktop");
        let png = entry_icon(&std::fs::read_to_string(&path).unwrap());
        bed.client.map_window(shown).unwrap();
        bed.settle();
        assert!(early_list(&root).is_some());
        let removed = bed.state.provisional.lock().unwrap().withdraw();
        assert_eq!(removed, 1);
        assert!(
            !path.exists() && !png.exists(),
            "the unused entry and its PNG go"
        );
        assert!(shown_path.exists(), "the used one stays");
        assert_eq!(early_list(&root), None);
        unmapped(&bed, b"late\0Late\0", true);
        bed.settle();
        expire_early(&mut bed);
        assert!(!apps.join("xwlbridge-Late.desktop").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_generated_entry_carries_the_net_wm_icon_and_updates_once_a_minute() {
        let mut bed = bed!(true, []);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "xwlbridge-reverse-icon-{}-{nanos}",
            std::process::id()
        ));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        bed.state.desktop_files = true;
        // it never draws: its entry is due at the turn after the show (v_firstframe A3)
        bed.state.pending_entry_bound = Duration::ZERO;
        bed.state.desktop_files_dir = Some(apps.clone());
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps.clone()],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        bed.state.desktop_index_checked = Some(Instant::now());

        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"unmatched\0Unmatched\0",
            )
            .unwrap();
        let icon_atom = bed
            .client
            .intern_atom(false, b"_NET_WM_ICON")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        let set_icon = |bed: &Bed, argb: u32| {
            let mut words = vec![64, 64];
            words.extend(std::iter::repeat_n(argb, 64 * 64));
            bed.client
                .change_property32(PropMode::REPLACE, id, icon_atom, AtomEnum::CARDINAL, &words)
                .unwrap();
        };
        bed.client.map_window(id).unwrap();
        bed.settle();
        // the entry is written at map; the icon arrives after (a Chromium or
        // Electron window sets _NET_WM_ICON once it has drawn)
        set_icon(&bed, 0xffff_0000);
        bed.settle();

        let path = apps.join("xwlbridge-Unmatched.desktop");
        let icon_of = || {
            std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("Icon=").map(PathBuf::from))
                .expect("Icon= in the generated entry")
        };
        let first = icon_of();
        assert!(first.is_absolute(), "{}", first.display());
        assert!(first.is_file(), "{}", first.display());
        assert_eq!(
            first
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .file_name()
                .unwrap(),
            "64x64",
            "{}",
            first.display()
        );
        assert!(
            first
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("xwlbridge-Unmatched-")
        );

        // different pixels within a minute: the entry keeps its icon and file
        set_icon(&bed, 0xffff_00ff);
        bed.settle();
        assert_eq!(icon_of(), first);
        assert!(first.exists());

        // after a minute the icon is read again: new file, Icon= updated, old gone
        let name = crate::xvfb::identity::generated_file_name("Unmatched").unwrap();
        bed.state.desktop_icons.get_mut(&name).unwrap().checked =
            Instant::now() - Duration::from_secs(61);
        set_icon(&bed, 0xff00_ff00);
        bed.settle();
        let second = icon_of();
        assert_ne!(second, first);
        assert!(second.is_file(), "{}", second.display());
        assert!(!first.exists(), "the old PNG goes: {}", first.display());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nodesktopfiles_writes_no_entry() {
        let mut bed = bed!(true, []);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "xwlbridge-reverse-nodesktopfiles-{}-{nanos}",
            std::process::id()
        ));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        bed.state.desktop_files = false;
        bed.state.desktop_files_dir = Some(apps.clone());
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps.clone()],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        bed.state.desktop_index_checked = Some(Instant::now());

        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_property8(
                PropMode::REPLACE,
                id,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"unmatched\0Unmatched\0",
            )
            .unwrap();
        bed.client.map_window(id).unwrap();
        bed.settle();
        assert!(!apps.join("xwlbridge-Unmatched.desktop").exists());
        assert!(bed.state.desktop_resends.is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }
    /// The desktop's keyboard is on `w` with `serial`: the bridge's state, as
    /// `keyboard.rs`'s Enter sets it, and the fake mutter's matching fact.
    fn focus_keyboard(bed: &mut Bed, w: Window, serial: u32) {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.state.keyboard_on = Some(w);
        bed.state.keyboard_away = false;
        bed.state.keyboard_enter_serial = serial;
        bed.mutter.books().keyboard_focus = Some((surface, serial));
    }

    /// Two windows of the same application (A1 grants an activation between
    /// them) and their surface numbers.
    fn two_windows(bed: &mut Bed) -> (Window, Window, u32, u32) {
        let a = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let b = bed.window((360, 20, 300, 200), false, &[]);
        bed.settle();
        let sa = bed.state.windows[&a].surface.id().protocol_id();
        let sb = bed.state.windows[&b].surface.id().protocol_id();
        (a, b, sa, sb)
    }

    #[cfg(feature = "gnome")]
    fn input_focus_fact(client: u32, time: u32, focus: Window) -> crate::xvfb::wmfacts::Fact {
        crate::xvfb::wmfacts::Fact {
            client,
            time,
            what: crate::xvfb::wmfacts::What::SetInputFocus {
                focus,
                revert_to: 2,
                focus_time: 0,
            },
        }
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn xsetinputfocus_between_its_own_shown_windows_moves_the_desktop_keyboard() {
        // E5: the client's X focus goes from its window A to its B while the
        // desktop's keyboard is on A: one Focus request, at the translated X
        // time, without a raise or an activation.
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["activate", "focus"]);
        bed.state.announce_wm().unwrap();
        let (a, b, _, _) = two_windows(&mut bed);
        let client = bed.state.windows[&a].client;
        focus_keyboard(&mut bed, a, 700);
        bed.state.last_input = Some(crate::xvfb::activation::Input {
            app: client,
            c_ms: 10_000,
            x_ms: 5_000,
        });
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.state
            .set_input_focus_fact(&input_focus_fact(client, 5_500, b));
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            [Request::Focus {
                xid: b,
                timestamp: 10_500,
            }]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn xsetinputfocus_to_another_clients_window_does_nothing() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["focus"]);
        bed.state.announce_wm().unwrap();
        let (a, _, _, _) = two_windows(&mut bed);
        let client = bed.state.windows[&a].client;
        // a window of another X client (another connection)
        let other = bed._xvfb.connect();
        let id = other.generate_id().unwrap();
        other
            .create_window(
                0,
                id,
                bed.root,
                700,
                20,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        other.map_window(id).unwrap();
        bed.settle();
        focus_keyboard(&mut bed, a, 700);
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.state
            .set_input_focus_fact(&input_focus_fact(client, 5_500, id));
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            Vec::<Request>::new(),
            "never another client's window"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn xsetinputfocus_without_the_desktop_keyboard_on_the_client_does_nothing() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["focus"]);
        bed.state.announce_wm().unwrap();
        let (a, b, _, _) = two_windows(&mut bed);
        let client = bed.state.windows[&a].client;
        // a native window has the keyboard: none of ours does
        bed.state.keyboard_on = None;
        bed.state.keyboard_away = true;
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.state
            .set_input_focus_fact(&input_focus_fact(client, 5_500, b));
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            Vec::<Request>::new(),
            "A1: the app must hold the keyboard"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn xsetinputfocus_to_a_child_subwindow_does_nothing() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["focus"]);
        bed.state.announce_wm().unwrap();
        let (a, _, _, _) = two_windows(&mut bed);
        let client = bed.state.windows[&a].client;
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                a,
                5,
                5,
                40,
                30,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        focus_keyboard(&mut bed, a, 700);
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.state
            .set_input_focus_fact(&input_focus_fact(client, 5_500, child));
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            Vec::<Request>::new(),
            "a child is X-internal focus"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn xsetinputfocus_without_the_focus_feature_does_nothing() {
        use crate::xvfb::winsync::Request;

        let mut bed = bed!(false, []);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["activate"]);
        bed.state.announce_wm().unwrap();
        let (a, b, _, _) = two_windows(&mut bed);
        let client = bed.state.windows[&a].client;
        focus_keyboard(&mut bed, a, 700);
        bed.state.sync.as_mut().unwrap().sent.clear();

        bed.state
            .set_input_focus_fact(&input_focus_fact(client, 5_500, b));
        assert_eq!(
            bed.state.sync.as_ref().unwrap().sent,
            Vec::<Request>::new(),
            "an old extension: no Focus method"
        );
    }

    #[test]
    fn xdg_activation_uses_the_input_surface_and_its_enter_serial() {
        // A2: the token's surface is the requesting (keyboard-focused) one,
        // with the enter serial mutter checks; the target only goes in
        // activate. This is the activation of a window that is not focused.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (a, b, sa, sb) = two_windows(&mut bed);
        assert!(!bed.state.state_synced(), "no window extension");
        let seat = bed.state.seat.as_ref().expect("a seat").id().protocol_id();
        focus_keyboard(&mut bed, a, 700);

        bed.activate(b, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 1);
        let token = &books.activation_tokens[0];
        assert_eq!(token.serial, Some((700, seat)), "the enter serial");
        assert_eq!(token.surface, Some(sa), "the surface with the input");
        assert!(token.committed && token.destroyed);
        assert_eq!(books.activations.len(), 1);
        assert_eq!(books.activations[0].0, sb, "the target surface");
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Activated]
        );
    }

    #[test]
    fn xdg_activation_stays_granted_after_a_key_press_and_release() {
        // A2: after a key was pressed and released no key is held; the enter
        // serial is still the one mutter accepts. A press serial left behind
        // is not what the token may name.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (a, b, sa, sb) = two_windows(&mut bed);
        let seat = bed.state.seat.as_ref().expect("a seat").id().protocol_id();
        focus_keyboard(&mut bed, a, 700);
        bed.state.press_serial = 900;

        bed.activate(b, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 1);
        let token = &books.activation_tokens[0];
        assert_eq!(token.serial, Some((700, seat)), "still the enter serial");
        assert_eq!(token.surface, Some(sa));
        assert_eq!(books.activations[0].0, sb);
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Activated]
        );
    }

    #[test]
    fn xdg_activation_without_input_asks_without_serial_or_surface() {
        // A2: a granted activation with no shown window holding the keyboard
        // or the pointer cannot claim input: the token names neither, so
        // mutter shows "is ready" instead of activating.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (_, b, _, sb) = two_windows(&mut bed);
        assert_eq!(bed.state.keyboard_on, None);
        assert_eq!(bed.state.pointer_on, None);

        bed.activate(b, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 1);
        let token = &books.activation_tokens[0];
        assert_eq!(token.serial, None);
        assert_eq!(token.surface, None);
        assert!(token.committed && token.destroyed);
        assert_eq!(books.activations[0].0, sb);
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Attention]
        );
    }

    #[test]
    fn xdg_activation_falls_back_to_the_pointer_grab() {
        // A2: with no keyboard focus on a shown window, a press on A makes
        // its surface and press serial the ones mutter can grant.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (a, b, sa, sb) = two_windows(&mut bed);
        let seat = bed.state.seat.as_ref().expect("a seat").id().protocol_id();
        bed.state.keyboard_on = None;
        bed.state.pointer_on = Some(a);
        bed.state.press_serial = 800;
        bed.mutter.books().pointer_grab = Some((sa, 800));

        bed.activate(b, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 1);
        let token = &books.activation_tokens[0];
        assert_eq!(token.serial, Some((800, seat)));
        assert_eq!(token.surface, Some(sa));
        assert_eq!(books.activations[0].0, sb);
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Activated]
        );
    }

    #[test]
    fn xdg_attention_tokens_name_no_input() {
        // A2: DEMANDS_ATTENTION and urgency each ask for a token without a
        // serial and without a surface: GNOME demands attention.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (a, b, _, _) = two_windows(&mut bed);
        let demand = bed.atom(b"_NET_WM_STATE_DEMANDS_ATTENTION");
        bed.ask_state(a, 1, demand, 0);
        bed.settle();
        let wm_hints = bed.atom(b"WM_HINTS");
        bed.client
            .change_property32(
                PropMode::REPLACE,
                b,
                wm_hints,
                wm_hints,
                &[1 << 8, 1, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 2);
        for token in &books.activation_tokens {
            assert_eq!(token.serial, None, "attention has no serial");
            assert_eq!(token.surface, None, "attention names no surface");
            assert!(token.committed && token.destroyed);
        }
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Attention; 2]
        );
    }

    #[test]
    fn xdg_activation_is_not_used_for_a_target_that_went_before_done() {
        // A2: the target goes between the token's commit and its done: no
        // activate, the token destroyed, no protocol error. The window is
        // taken out of the shown ones as `hide` does; its wl_surface is kept
        // alive, so a missing check would show as an activate here instead of
        // being dropped by a dead proxy.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (_, b, _, _) = two_windows(&mut bed);
        bed.activate(b, 1, 1_000);
        bed.client.sync().unwrap();
        // sends the token's commit; its done is not dispatched yet
        bed.turn();
        bed.state.windows.remove(&b);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 1);
        assert!(books.activation_tokens[0].committed);
        assert!(books.activation_tokens[0].destroyed);
        assert!(books.activations.is_empty());
        assert!(books.activation_outcomes.is_empty());
    }

    #[test]
    fn xdg_activation_survives_the_requesting_window_going_before_done() {
        // A2: the requesting (focused) window A went before done while the
        // target B lives: the token was only named at commit, so B activates.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (a, b, _, sb) = two_windows(&mut bed);
        focus_keyboard(&mut bed, a, 700);
        bed.activate(b, 1, 1_000);
        bed.turn();
        bed.client.destroy_window(a).unwrap();
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activation_tokens.len(), 1);
        assert!(books.activation_tokens[0].destroyed);
        assert_eq!(books.activations.len(), 1);
        assert_eq!(books.activations[0].0, sb);
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Activated]
        );
    }

    /// ux/core-crossing: the agent's grab parks the core pointer (device 2) at the screen centre, under a shown
    /// window W that selects `mask` (and EnterWindow); the reverse pointer is off it, and the fixer runs on what
    /// this agent reports, which does not re-park device 2 (the fixer's case: the time until it does). The
    /// agent's connection (it holds the grab) and W.
    fn parked_under_a_shown_window(bed: &mut Bed, mask: EventMask) -> (RustConnection, Window) {
        use crate::xvfb::Agent;
        use crate::xvfb::crossing::{Fixer, Sprite, sprite_crossing, sprite_path};
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        let agent = bed._xvfb.connect();
        agent
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let (devs, _kfocus) = Agent::setup_reverse(&agent, bed.root).unwrap();
        let sprite: &'static Sprite = Box::leak(Box::new(Sprite::new()));
        let at = *sprite_path(&agent, bed.root, 2).unwrap().last().unwrap();
        sprite.grabbed(bed.root, at);
        bed.state.crossing = Fixer::new(
            sprite,
            devs.pointer,
            devs.keyboard,
            bed.root,
            Some(bed._xvfb.connect()),
        );
        bed.state.crossing.start(&bed.state.x);
        // the reverse pointer starts at the centre too: off to a corner, then a shown window over the centre
        agent
            .xinput_xi_warp_pointer(x11rb::NONE, bed.root, 0, 0, 0, 0, 0, 0, devs.pointer)
            .unwrap()
            .check()
            .unwrap();
        let w = bed.window((220, 140, 200, 200), false, &[]);
        bed.settle();
        agent.get_input_focus().unwrap().reply().unwrap();
        while let Some(ev) = agent.poll_for_event().unwrap() {
            if let Some(c) = sprite_crossing(&ev) {
                sprite.crossed(c);
            }
        }
        assert_eq!(
            sprite.get().1.map(|s| s.window),
            Some(w),
            "device 2's window"
        );
        bed.state.crossing.refresh(&bed.state.x);
        bed.state.crossing.flush(&bed.state.x);
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::ENTER_WINDOW | mask),
            )
            .unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        (agent, w)
    }

    /// The first EnterNotify or ButtonPress W's client gets is the bridge's EnterNotify on W, and the next
    /// ButtonPress is `button`'s on W.
    fn the_bridges_enter_then_the_press(bed: &Bed, w: Window, button: u8) {
        let first = wait_for_event(&bed.client, 1000, |ev| {
            matches!(
                ev,
                x11rb::protocol::Event::EnterNotify(_) | x11rb::protocol::Event::ButtonPress(_)
            )
        });
        assert!(
            matches!(&first, Some(x11rb::protocol::Event::EnterNotify(e))
                if e.event == w && e.response_type & 0x80 != 0),
            "the bridge's EnterNotify first: {first:?}"
        );
        let press = wait_for_event(&bed.client, 1000, |ev| {
            matches!(ev, x11rb::protocol::Event::ButtonPress(_))
        });
        assert!(
            matches!(&press, Some(x11rb::protocol::Event::ButtonPress(e))
                if e.event == w && e.detail == button),
            "then the press of button {button}: {press:?}"
        );
    }

    #[test]
    fn the_withheld_enter_goes_before_a_click_right_after_the_motion() {
        // ux/core-crossing: the X server withholds the reverse master's core EnterNotify from the window device
        // 2 is on; the bridge sends it, and a click right after the motion waits for it (`crossing_settle`), as
        // the press follows the crossing on a server with one pointer
        let mut bed = bed!(true, []);
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.button(0x110, true);
        the_bridges_enter_then_the_press(&bed, w, 1);
    }

    #[test]
    fn the_withheld_enter_goes_before_a_wheel_step_right_after_the_motion() {
        // ux/core-crossing: the same for the wheel (wl_pointer Enter and its AxisDiscrete in one dispatch): GTK
        // 2 drops a scroll on a top-level that has not had its EnterNotify (gdkwindow.c, gtk-2-24:
        // get_pointer_window is NULL unless it is `toplevel_under_pointer`)
        let mut bed = bed!(true, []);
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.wheel(
            wayland_client::protocol::wl_pointer::Axis::VerticalScroll,
            -1,
        );
        the_bridges_enter_then_the_press(&bed, w, 4);
    }

    /// ux/core-crossing, the bridge's raise (fb2): two shown top-levels that both cover device 2's position (the
    /// screen centre), A on top of B in X, device 2 in A and parked on the root by the agent's real `Park`, the
    /// reverse pointer in A at `rev` (root coordinates). B's client selects EnterWindow and ButtonPress on B;
    /// `b_shape`: B's bounding shape (B-local rectangles).
    struct Raising {
        agent: RustConnection,
        park: crate::xvfb::crossing::Park,
        sprite: &'static crate::xvfb::crossing::Sprite,
        a: Window,
        b: Window,
        /// B's children (`Raising::with_children`).
        kids: Vec<Window>,
    }

    /// B's outer rectangle, over device 2's position (A is (220, 140, 200, 200)).
    const RAISED_B: (i16, i16, u16, u16) = (240, 200, 200, 200);

    impl Raising {
        fn new(
            bed: &mut Bed,
            rev: (i16, i16),
            b_rect: (i16, i16, u16, u16),
            b_shape: Option<&[x11rb::protocol::xproto::Rectangle]>,
        ) -> Raising {
            Self::with_children(bed, rev, b_rect, b_shape, &[])
        }

        /// With X child windows of B (B-local rectangles), whose EnterNotify B's client selects too.
        fn with_children(
            bed: &mut Bed,
            rev: (i16, i16),
            b_rect: (i16, i16, u16, u16),
            b_shape: Option<&[x11rb::protocol::xproto::Rectangle]>,
            children: &[(i16, i16, u16, u16)],
        ) -> Raising {
            use crate::xvfb::Agent;
            use crate::xvfb::crossing::{Fixer, Park, Sprite, core_position, sprite_path};
            use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
            use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ClipOrdering};
            let agent = bed._xvfb.connect();
            agent
                .xinput_xi_query_version(2, 2)
                .unwrap()
                .reply()
                .unwrap();
            let (devs, kfocus) = Agent::setup_reverse(&agent, bed.root).unwrap();
            let sprite: &'static Sprite = Box::leak(Box::new(Sprite::new()));
            let at = *sprite_path(&agent, bed.root, 2).unwrap().last().unwrap();
            sprite.grabbed(bed.root, at);
            let (cx, cy) = core_position(&agent, bed.root).unwrap();
            sprite.at(cx, cy);
            let park = Park::new(&agent, bed.root, kfocus, Agent::core_grab_mask());
            // the reverse pointer starts at the centre too: off to a corner first
            agent
                .xinput_xi_warp_pointer(x11rb::NONE, bed.root, 0, 0, 0, 0, 0, 0, devs.pointer)
                .unwrap()
                .check()
                .unwrap();
            bed.state.crossing = Fixer::new(
                sprite,
                devs.pointer,
                devs.keyboard,
                bed.root,
                Some(bed._xvfb.connect()),
            );
            bed.state.crossing.start(&bed.state.x);
            let b = bed.window(b_rect, false, &[]);
            if let Some(rects) = b_shape {
                bed.client
                    .shape_rectangles(
                        SO::SET,
                        SK::BOUNDING,
                        ClipOrdering::UNSORTED,
                        b,
                        0,
                        0,
                        rects,
                    )
                    .unwrap();
            }
            let kids: Vec<Window> = children
                .iter()
                .map(|&(x, y, w, h)| {
                    let id = bed.client.generate_id().unwrap();
                    bed.client
                        .create_window(
                            0,
                            id,
                            b,
                            x,
                            y,
                            w,
                            h,
                            0,
                            WindowClass::INPUT_OUTPUT,
                            0,
                            &CreateWindowAux::new().event_mask(EventMask::ENTER_WINDOW),
                        )
                        .unwrap();
                    bed.client.map_window(id).unwrap();
                    id
                })
                .collect();
            let a = bed.window((220, 140, 200, 200), false, &[]);
            let mut r = Raising {
                agent,
                park,
                sprite,
                a,
                b,
                kids,
            };
            bed.settle();
            r.parked_in(bed, a);
            // the reverse pointer into A, as the desktop pointer moves it
            bed.state
                .motion(a, f64::from(rev.0 - 220), f64::from(rev.1 - 140), None);
            // (on -engine xwayland's bed the motion goes through the Wayland seat: read by Xwayland first)
            bed.state.seat_barrier();
            bed.settle();
            r.parked_in(bed, a);
            let at = bed
                .state
                .x
                .xinput_xi_query_pointer(bed.root, devs.pointer)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(at.child, a, "the reverse pointer in A");
            bed.client
                .change_window_attributes(
                    b,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::ENTER_WINDOW | EventMask::BUTTON_PRESS),
                )
                .unwrap();
            bed.client.sync().unwrap();
            while bed.client.poll_for_event().unwrap().is_some() {}
            r
        }

        /// The agent's loop, once: its grab's events, then the park when due.
        fn agent_turn(&mut self) {
            self.agent.sync().unwrap();
            while let Some(ev) = self.agent.poll_for_event().unwrap() {
                self.park.event(self.sprite, &ev);
            }
            self.park.run(&self.agent);
            self.agent.sync().unwrap();
            while let Some(ev) = self.agent.poll_for_event().unwrap() {
                self.park.event(self.sprite, &ev);
            }
        }

        /// The agent's turns until device 2's sprite is in `w` and parked on the root, and the reverse thread's.
        fn parked_in(&mut self, bed: &mut Bed, w: Window) {
            for _ in 0..20 {
                self.agent_turn();
                if let Some(st) = self.sprite.get().1
                    && st.window == bed.root
                    && st.sprite == w
                {
                    bed.settle();
                    return;
                }
                bed.settle();
            }
            panic!("device 2 parked in {w:#x}: {:?}", self.sprite.get());
        }

        /// B's client's EnterNotify and ButtonPress events on B, in order, once the reverse thread's requests are
        /// done: ("enter", send_event, detail) or ("press", send_event, button).
        fn on_b(&self, bed: &Bed) -> Vec<(&'static str, bool, u8)> {
            bed.state.x.sync().unwrap();
            bed.client.sync().unwrap();
            let mut out = Vec::new();
            while let Some(ev) = bed.client.poll_for_event().unwrap() {
                let sent = ev.sent_event();
                match ev {
                    x11rb::protocol::Event::EnterNotify(e) if e.event == self.b => {
                        out.push(("enter", sent, u8::from(e.detail)));
                    }
                    x11rb::protocol::Event::ButtonPress(e) if e.event == self.b => {
                        out.push(("press", sent, e.detail));
                    }
                    _ => {}
                }
            }
            out
        }

        /// [`Raising::on_b`] once Xwayland has read what went to its Wayland seat (`Bed::on_xwayland_as`): the
        /// press through the seat is not on the bridge's X connection, whose sync alone would not wait for it.
        fn on_b_after_the_seat(&self, bed: &mut Bed) -> Vec<(&'static str, bool, u8)> {
            bed.state.seat_barrier();
            self.on_b(bed)
        }
    }

    /// Where the reverse pointer is in A: clear of B (the raise moves only device 2: the XTest motion crosses into
    /// B), and over B (the raise's restructure crosses the reverse pointer into B too).
    const RAISE_VARIANTS: [(&str, (i16, i16)); 2] =
        [("motion", (400, 160)), ("restructure", (300, 250))];

    /// What pointer.rs does for the desktop pointer's Enter of B, in one dispatch: the raise, then the motion into
    /// it (B-local 190, 190: root 430, 390, clear of A).
    fn enter_raised(bed: &mut Bed, r: &Raising) {
        bed.state.raise_for_pointer(r.b);
        bed.state.motion(r.b, 190.0, 190.0, None);
    }

    /// What B's client gets, the same in each of the two variants.
    #[allow(clippy::type_complexity)]
    fn raise_variants(
        want: Vec<(&'static str, bool, u8)>,
    ) -> Vec<(&'static str, Vec<(&'static str, bool, u8)>)> {
        RAISE_VARIANTS
            .iter()
            .map(|&(what, _)| (what, want.clone()))
            .collect()
    }

    /// The bridge's EnterNotify on B (detail Nonlinear: from A), then the press of `button`, and nothing else.
    fn the_bridges_enter_then(button: u8) -> Vec<(&'static str, bool, u8)> {
        vec![("enter", true, 3), ("press", false, button)]
    }

    #[test]
    fn a_click_right_after_a_raising_enter_waits_for_the_bridges_enter() {
        // ux/core-crossing (fb2 fix 1): the bridge raises B for the desktop pointer's Enter, the raise moves device
        // 2's sprite from A into B (B covers its position), so PointerWindows[2] is B for the reverse master's
        // crossing into it and the X server withholds B's EnterNotify; a click in the same dispatch waits for the
        // bridge's (GTK 2 ignores a press on a top-level its EnterNotify did not reach)
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = bed!(true, []);
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            bed.state.button(0x110, true);
            got.push((what, r.on_b(&bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(1)));
    }

    #[test]
    fn a_wheel_step_right_after_a_raising_enter_waits_for_the_bridges_enter() {
        // ux/core-crossing (fb2 fix 1): the same for a wheel step (button 4)
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = bed!(true, []);
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            bed.state.wheel(
                wayland_client::protocol::wl_pointer::Axis::VerticalScroll,
                -1,
            );
            got.push((what, r.on_b(&bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(4)));
    }

    #[test]
    fn a_click_after_the_enters_follow_up_motion_waits_for_the_bridges_enter() {
        // ux/core-crossing (fb2 B1): mutter sends wl_pointer.motion with the enter's coordinates right after a
        // motion-driven wl_pointer.enter, and more motion may follow before the button in the same dispatch: the
        // raise's crossing is still unread, so the press waits for the bridge's EnterNotify
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = bed!(true, []);
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            bed.state.motion(r.b, 190.0, 190.0, Some(1));
            bed.state.motion(r.b, 192.0, 190.0, Some(2));
            bed.state.button(0x110, true);
            got.push((what, r.on_b(&bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(1)));
    }

    #[test]
    fn a_wheel_step_after_the_enters_follow_up_motion_waits_for_the_bridges_enter() {
        // ux/core-crossing (fb2 B1): the same for a wheel step
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = bed!(true, []);
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            bed.state.motion(r.b, 190.0, 190.0, Some(1));
            bed.state.motion(r.b, 192.0, 190.0, Some(2));
            bed.state.wheel(
                wayland_client::protocol::wl_pointer::Axis::VerticalScroll,
                -1,
            );
            got.push((what, r.on_b(&bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(4)));
    }

    #[test]
    fn a_raising_enter_gets_one_enter_also_when_the_agent_parked_first() {
        // ux/core-crossing (fb2, the verifier's C1): the agent parks device 2 again and the fixer takes that report
        // before the reverse thread reads the crossing: B still gets exactly one EnterNotify, the bridge's (the rule
        // withheld the X server's: normally no park lands between the raise and its motion)
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = bed!(true, []);
            let mut r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            r.agent_turn();
            let st = r.sprite.get().1.unwrap();
            assert_eq!(
                (st.window, st.sprite),
                (bed.root, r.b),
                "{what}: parked, device 2 in B"
            );
            bed.state.crossing.refresh(&bed.state.x);
            bed.turn();
            got.push((what, r.on_b(&bed)));
        }
        assert_eq!(got, raise_variants(vec![("enter", true, 3)]));
    }

    #[test]
    fn a_click_after_a_raising_enter_the_agent_parked_first_waits_for_the_bridges_enter() {
        // ux/core-crossing (fb2, the verifier's C1, with a click): the agent's park and its report are in before the
        // click, which settles the crossing first: one EnterNotify, the bridge's, then the press
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = bed!(true, []);
            let mut r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            r.agent_turn();
            bed.state.crossing.refresh(&bed.state.x);
            bed.state.button(0x110, true);
            got.push((what, r.on_b(&bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(1)));
    }

    #[test]
    fn a_raising_enter_into_a_child_window_gets_the_x_servers_enter_then_the_bridges_virtual_one() {
        // ux/core-crossing (fb2 fix 4, measured): B has X child windows, C over device 2's position (the raise puts
        // device 2's sprite in C) and D where the desktop pointer goes in. The rule withholds only B's virtual
        // EnterNotify (B is C's ancestor): D's comes from the X server, then the bridge's NonlinearVirtual one on B
        // (naming D), then the press; a server with one pointer sends B's before D's
        let mut bed = bed!(true, []);
        let r = Raising::with_children(
            &mut bed,
            RAISE_VARIANTS[0].1,
            RAISED_B,
            None,
            &[(60, 20, 60, 60), (150, 150, 50, 50)],
        );
        let (c, d) = (r.kids[0], r.kids[1]);
        enter_raised(&mut bed, &r);
        bed.state.button(0x110, true);
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut got = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            let sent = ev.sent_event();
            match ev {
                x11rb::protocol::Event::EnterNotify(e) if [r.b, c, d].contains(&e.event) => {
                    got.push((
                        "enter",
                        e.event,
                        sent,
                        u8::from(e.detail),
                        u8::from(e.mode),
                        e.child,
                    ));
                }
                x11rb::protocol::Event::ButtonPress(e) if e.event == r.b => {
                    got.push(("press", e.event, sent, e.detail, 0, e.child));
                }
                _ => {}
            }
        }
        assert_eq!(
            got,
            vec![
                ("enter", d, false, 3, 0, x11rb::NONE),
                ("enter", r.b, true, 4, 0, d),
                ("press", r.b, false, 1, 0, d),
                // the press's implicit grab on B (its ButtonPress selection) runs its own crossing from D, mode Grab
                // (ActivatePointerGrab, dix/events.c), on both servers
                ("enter", r.b, false, 2, 1, x11rb::NONE),
            ]
        );
    }

    #[test]
    fn a_raise_that_does_not_move_the_core_pointer_sends_nothing() {
        use x11rb::protocol::xproto::Rectangle;
        // ux/core-crossing (fb2, the verifier's C1): B's rectangle covers device 2's position, but its shape does
        // not (its right half only): the raise leaves device 2 in A and parked, and the X server sends B's
        // EnterNotify itself, once; the fixer checks and sends nothing
        let right = [Rectangle {
            x: 100,
            y: 0,
            width: 100,
            height: 200,
        }];
        let mut bed = bed!(true, []);
        let mut r = Raising::new(&mut bed, RAISE_VARIANTS[0].1, RAISED_B, Some(&right));
        // (the root's own Inferior crossing into A, while parked, was the fixer's)
        let sent = bed.state.crossing.sent();
        enter_raised(&mut bed, &r);
        assert!(
            bed.state.crossing.unsettled(),
            "B's rectangle covers device 2: checked"
        );
        bed.state.button(0x110, true);
        r.agent_turn();
        bed.settle();
        assert_eq!(r.on_b(&bed), vec![("enter", false, 3), ("press", false, 1)]);
        assert_eq!(bed.state.crossing.sent(), sent, "nothing sent");
        assert_eq!(
            r.sprite.get().1.map(|s| s.sprite),
            Some(r.a),
            "device 2 stays in A"
        );
        // B clear of device 2's position: nothing to check, and a click right after the motion pays no round trip
        let mut bed = bed!(true, []);
        let mut r = Raising::new(&mut bed, RAISE_VARIANTS[0].1, (340, 200, 200, 200), None);
        let sent = bed.state.crossing.sent();
        bed.state.raise_for_pointer(r.b);
        bed.state.motion(r.b, 150.0, 190.0, None);
        assert!(
            !bed.state.crossing.unsettled(),
            "B clear of device 2: no settle before a click"
        );
        bed.state.button(0x110, true);
        r.agent_turn();
        bed.settle();
        assert_eq!(r.on_b(&bed), vec![("enter", false, 3), ("press", false, 1)]);
        assert_eq!(bed.state.crossing.sent(), sent, "nothing sent");
    }

    // ---- G7 (fb2 item 4): the core crossings' fixer with the Wayland seat as the sink, on -engine xwayland
    // -showwindows (`Bed::on_xwayland_as`): the seat's motion is no XTest request, so the fixer's request number for
    // it is a no-op's or a round trip's sent before it (`seatroute::State::seat_motion`); these are the stock bed's
    // cases above, with what they assert, plus the races made to happen: Xwayland stopped (SIGSTOP) where X requests
    // must go before seat input, and the wlhost thread stalled (`Seat::stall`) where seat input must go before X
    // requests or a query.

    macro_rules! seat_bed {
        () => {
            match Bed::on_xwayland_as(true) {
                Some(b) => b,
                None => {
                    eprintln!("skipped: no Xwayland here");
                    return;
                }
            }
        };
    }

    /// Stops the bed's Xwayland (SIGSTOP) and has it go on `ms` later.
    fn stop_engine(bed: &Bed, ms: u64) -> std::thread::JoinHandle<()> {
        let pid = i32::try_from(bed.engine_pid()).unwrap();
        // SAFETY: kill sends a signal to the bed's own Xwayland
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        std::thread::sleep(Duration::from_millis(20));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(ms));
            // SAFETY: as above
            unsafe { libc::kill(pid, libc::SIGCONT) };
        })
    }

    /// The wlhost thread sleeps `ms` before it writes the seat input queued after this.
    fn stall_seat(bed: &Bed, ms: u64) {
        bed.state
            .seat_route
            .as_ref()
            .unwrap()
            .seat()
            .stall(Duration::from_millis(ms));
    }

    /// One wheel notch up through the desktop's wl_pointer (wl_seat v8: axis_source, axis_value120, axis, frame),
    /// as mutter sends it: on the seat, Xwayland's smooth scroll and dix's emulated core button 4.
    fn notch_up(bed: &mut Bed, w: Window) {
        use wayland_client::protocol::wl_pointer;
        use wayland_client::{Dispatch, WEnum};
        bed.state.pointer_on = Some(w);
        let p = bed.state.pointer.clone().expect("the bridge has a pointer");
        for ev in [
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(wl_pointer::AxisSource::Wheel),
            },
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value120: -120,
            },
            wl_pointer::Event::Axis {
                time: 5,
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value: -10.0,
            },
            wl_pointer::Event::Frame,
        ] {
            Dispatch::<wl_pointer::WlPointer, ()>::event(
                &mut bed.state,
                &p,
                ev,
                &(),
                &bed.wl,
                &bed.qh,
            );
        }
        bed.state.x.flush().unwrap();
    }

    #[test]
    fn on_the_seat_the_withheld_enter_goes_before_a_click_right_after_the_motion() {
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        assert!(bed.state.seat_active(), "the seat is the sink");
        bed.state.button(0x110, true);
        the_bridges_enter_then_the_press(&bed, w, 1);
    }

    /// The X round trips the pointer's input waited for so far on the seat (`seatroute::SeatRoute::round_trips`).
    fn seat_round_trips(bed: &Bed) -> u32 {
        bed.state.seat_route.as_ref().unwrap().round_trips.get()
    }

    #[test]
    fn on_the_seat_a_click_after_a_key_and_a_due_motion_pays_one_round_trip() {
        // G7b item 3 (the G7r2 verifier's correction 5): a click right after a key (whose XTest request the seat's
        // next input must follow) and a motion whose crossing is not settled yet: `crossing_settle`'s round trip
        // also orders the key, so the click through the seat pays no second one
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.button(0x110, true);
        bed.state.button(0x110, false);
        // (the first click read by Xwayland before the settle, so that what it makes is worked there)
        bed.state.seat_barrier();
        bed.settle();
        // inside W: due (device 2 is parked under W), with no crossing to send
        bed.state.motion(w, 110.0, 80.0, None);
        assert!(bed.state.crossing.unsettled(), "the motion is due");
        let sent = bed.state.crossing.sent();
        // what the key handler does: its mark, then the XTest key (KEY_A)
        bed.state.x_input_follows();
        bed.state.key(30, true);
        let before = seat_round_trips(&bed);
        bed.state.button(0x110, true);
        assert_eq!(
            seat_round_trips(&bed) - before,
            1,
            "the settle's round trip, and none of the seat's own"
        );
        assert!(!bed.state.crossing.unsettled(), "settled");
        assert_eq!(bed.state.crossing.sent(), sent, "nothing withheld");
        bed.state.button(0x110, false);
        bed.state.x_input_follows();
        bed.state.key(30, false);
        bed.settle();
    }

    /// p50 and p95 of `ms`.
    fn quantiles(mut ms: Vec<f64>) -> (f64, f64) {
        ms.sort_by(f64::total_cmp);
        let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
        (at(0.5), at(0.95))
    }

    #[test]
    #[ignore = "a measurement: run explicitly (`--include-ignored with_the_fixer_on_measured --nocapture`)"]
    fn on_the_seat_the_handlers_with_the_fixer_on_measured() {
        // G7b items 3 and 5 (the G7r2 judge's note 4), the reverse thread's time in two handlers with the core
        // crossings' fixer on (every session has it), on the seat and on XTest (the route off) by turns: (a) a click
        // right after a key and a due motion, 200 each; (b) the enter whose raise may move device 2 into the window
        // (`Raising`: the seat's motion then waits for the seat's barrier), 10 each, a bed of its own each time.
        // Printed, not asserted
        let set_route = |bed: &mut Bed, seat: bool| {
            bed.state.seat_route.as_mut().unwrap().set_route(seat);
        };
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.button(0x110, true);
        bed.state.button(0x110, false);
        bed.settle();
        let mut click = [Vec::new(), Vec::new()];
        for i in 0..400u32 {
            let seat = (i / 2) % 2 == 1;
            set_route(&mut bed, seat);
            bed.state.motion(w, 110.0 + f64::from(i % 2), 80.0, None);
            bed.state.x_input_follows();
            bed.state.key(30, true);
            let t0 = Instant::now();
            bed.state.button(0x110, true);
            click[usize::from(seat)].push(t0.elapsed().as_secs_f64() * 1000.0);
            bed.state.button(0x110, false);
            bed.state.x_input_follows();
            bed.state.key(30, false);
            bed.settle();
            while bed.client.poll_for_event().unwrap().is_some() {}
        }
        let mut enter = [Vec::new(), Vec::new()];
        for i in 0..20u32 {
            let seat = i % 2 == 1;
            let mut bed = seat_bed!();
            let r = Raising::new(&mut bed, RAISE_VARIANTS[0].1, RAISED_B, None);
            set_route(&mut bed, seat);
            let t0 = Instant::now();
            enter_raised(&mut bed, &r);
            enter[usize::from(seat)].push(t0.elapsed().as_secs_f64() * 1000.0);
            assert!(!bed.state.crossing.raising(), "the raise's motion went");
        }
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        for (what, ms) in [
            ("a click after a key and a due motion", click),
            ("a raising enter", enter),
        ] {
            let [x, s] = ms.map(quantiles);
            println!(
                "fixer on, {what}: handler XTest p50/p95 {:.3}/{:.3} ms, seat {:.3}/{:.3} ms (loadavg {})",
                x.0,
                x.1,
                s.0,
                s.1,
                load.trim()
            );
        }
    }

    #[test]
    fn on_the_seat_the_withheld_enter_goes_before_a_wheel_notch_right_after_the_motion() {
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        assert!(bed.state.seat_active(), "the seat is the sink");
        notch_up(&mut bed, w);
        the_bridges_enter_then_the_press(&bed, w, 4);
    }

    #[test]
    fn on_the_seat_a_click_right_after_a_raising_enter_waits_for_the_bridges_enter() {
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = seat_bed!();
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            assert!(bed.state.seat_active(), "the seat is the sink");
            enter_raised(&mut bed, &r);
            bed.state.button(0x110, true);
            got.push((what, r.on_b_after_the_seat(&mut bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(1)));
    }

    #[test]
    fn on_the_seat_a_wheel_notch_right_after_a_raising_enter_waits_for_the_bridges_enter() {
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = seat_bed!();
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            enter_raised(&mut bed, &r);
            notch_up(&mut bed, r.b);
            got.push((what, r.on_b_after_the_seat(&mut bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(4)));
    }

    #[test]
    fn on_the_seat_the_withheld_enter_goes_before_a_click_while_the_motion_is_on_its_way() {
        // the motion is not yet written to Xwayland when the click comes: `crossing_settle` waits for Xwayland to
        // have read it (a seat barrier) before its round trip, so that the round trip's answer comes after the
        // motion's crossing events, and the bridge's EnterNotify goes before the press
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        stall_seat(&bed, 100);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.button(0x110, true);
        the_bridges_enter_then_the_press(&bed, w, 1);
    }

    #[test]
    fn on_the_seat_the_withheld_enter_goes_before_a_click_with_xwayland_stopped_over_the_motion() {
        // Xwayland stopped while the motion goes out: woken, it works the seat's motion before any X request, so the
        // crossing comes with the number of the request before the bridge's last one unless the bridge waited for
        // the X server first (the fixer marks the motion due: a round trip)
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        let resume = stop_engine(&bed, 200);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.button(0x110, true);
        resume.join().unwrap();
        the_bridges_enter_then_the_press(&bed, w, 1);
    }

    #[test]
    fn on_the_seat_a_click_after_a_raising_enter_and_more_requests_waits_for_the_bridges_enter() {
        // a parity check with the stock bed: the raise's motion is not yet written to Xwayland when the bridge goes
        // on with another X request (the loop's next turn, here one request), then a click: the bridge's EnterNotify
        // still goes before the press. It does not fail without the raise's seat barrier: with a later request
        // number the crossing is not tied to the raise, but the agent has not parked device 2 again here, so the
        // fixer's verification finds it in B and sends the same EnterNotify. The test that fails without that
        // barrier is `on_the_seat_a_raising_enter_gets_one_enter_also_when_the_agent_parked_first`.
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = seat_bed!();
            let r = Raising::new(&mut bed, rev, RAISED_B, None);
            stall_seat(&bed, 100);
            enter_raised(&mut bed, &r);
            bed.state.x.no_operation().unwrap().ignore_error();
            bed.state.x.flush().unwrap();
            bed.state.button(0x110, true);
            got.push((what, r.on_b_after_the_seat(&mut bed)));
        }
        assert_eq!(got, raise_variants(the_bridges_enter_then(1)));
    }

    #[test]
    fn on_the_seat_the_roots_leave_the_loop_sent_goes_before_the_next_motions_events() {
        // device 2 parked on the root by the agent's Park: the root's own crossings are what the X server withholds.
        // The reverse pointer comes from the root's background into A, the loop sends the root's LeaveNotify, and
        // the next motion inside A, which the fixer does not mark due (parked, and the pointer in a top-level), goes
        // after it: an X round trip first (`seat_motion`'s `wrote`), with Xwayland stopped before the fixer's event
        // is written out
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        let mut bed = seat_bed!();
        let r = Raising::new(&mut bed, RAISE_VARIANTS[0].1, RAISED_B, None);
        bed.state.motion(r.a, -200.0, -120.0, None);
        bed.state.seat_barrier();
        bed.settle();
        for (w, mask) in [
            (bed.root, EventMask::LEAVE_WINDOW),
            (r.a, EventMask::POINTER_MOTION),
        ] {
            bed.client
                .change_window_attributes(w, &ChangeWindowAttributesAux::new().event_mask(mask))
                .unwrap();
        }
        bed.client.sync().unwrap();
        while bed.client.poll_for_event().unwrap().is_some() {}
        bed.state.motion(r.a, 100.0, 50.0, None);
        bed.state.seat_barrier();
        bed.state.x.sync().unwrap();
        let resumed = loop_reads_with_xwayland_stopped_before_the_write(&mut bed);
        bed.state.motion(r.a, 110.0, 50.0, None);
        resumed.recv().unwrap().join().unwrap();
        bed.state.seat_barrier();
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut got = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            match ev {
                x11rb::protocol::Event::LeaveNotify(e) if e.event == bed.root => {
                    got.push(("leave", e.response_type & 0x80 != 0, e.root_x));
                }
                x11rb::protocol::Event::MotionNotify(e) if e.event == r.a => {
                    got.push(("motion", false, e.root_x));
                }
                _ => {}
            }
        }
        let leave = got.iter().position(|e| *e == ("leave", true, 320));
        let second = got.iter().position(|e| *e == ("motion", false, 330));
        assert!(
            leave.is_some() && second.is_some() && leave < second,
            "the bridge's LeaveNotify on the root, then the second motion's MotionNotify: {got:?}"
        );
    }

    #[test]
    fn on_the_seat_a_raising_enter_gets_one_enter_also_when_the_agent_parked_first() {
        // the stock case above (the agent parks device 2 again and the fixer takes that report before it reads the
        // crossing), with the raise's motion not yet written to Xwayland when the bridge goes on with another request
        // (the loop's next turn): the crossing comes with the raise's motion's request number, which ties it to the
        // raise and device 2's path from before it, only because the bridge waits for Xwayland to have read that
        // motion (`seat_motion`'s barrier after a raise); with a later number the parked device 2 verifies and the
        // EnterNotify the X server withheld is never sent
        let mut got = Vec::new();
        for (what, rev) in RAISE_VARIANTS {
            let mut bed = seat_bed!();
            let mut r = Raising::new(&mut bed, rev, RAISED_B, None);
            stall_seat(&bed, 100);
            enter_raised(&mut bed, &r);
            bed.state.x.no_operation().unwrap().ignore_error();
            bed.state.x.flush().unwrap();
            r.agent_turn();
            let st = r.sprite.get().1.unwrap();
            assert_eq!(
                (st.window, st.sprite),
                (bed.root, r.b),
                "{what}: parked, device 2 in B"
            );
            bed.state.crossing.refresh(&bed.state.x);
            bed.state.seat_barrier();
            bed.state.x.sync().unwrap();
            bed.turn();
            got.push((what, r.on_b_after_the_seat(&mut bed)));
        }
        assert_eq!(got, raise_variants(vec![("enter", true, 3)]));
    }

    #[test]
    fn on_the_seat_a_due_motions_crossing_once_worked_leaves_nothing_to_settle() {
        // Xwayland stopped over a motion the fixer marks due: woken, it works the seat's motion before any X request,
        // so its crossing has the motion's own request number (and the loop's working it settles the motion, so that
        // the next click pays no round trip for it) only if the bridge's round trip came first
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        // nothing else orders the motion: the fixer's selections and the bridge's requests so far are done
        bed.state.x.sync().unwrap();
        let _ = bed.state.crossing.take_wrote();
        bed.state.seat_x_done();
        let resume = stop_engine(&bed, 200);
        bed.state.motion(w, 100.0, 75.0, None);
        assert!(bed.state.crossing.unsettled(), "the motion is due");
        resume.join().unwrap();
        bed.state.seat_barrier();
        bed.state.x.sync().unwrap();
        bed.turn();
        assert!(
            !bed.state.crossing.unsettled(),
            "the loop worked the motion's crossing: the next click needs no settle"
        );
        bed.state.button(0x110, true);
        the_bridges_enter_then_the_press(&bed, w, 1);
    }

    /// The loop's read of the reverse thread's X events (`turn`'s first part): the fixer works the crossings and
    /// sends what the X server withheld; Xwayland is stopped once it has sent them and before they are written
    /// out (`Fixer::before_write`), and goes on 200 ms later (the handle comes on the channel). So the fixer's
    /// events wait in Xwayland's socket with the seat input the bridge sends next, which Xwayland, woken, works
    /// first unless the bridge waited for the X server.
    fn loop_reads_with_xwayland_stopped_before_the_write(
        bed: &mut Bed,
    ) -> std::sync::mpsc::Receiver<std::thread::JoinHandle<()>> {
        let pid = i32::try_from(bed.engine_pid()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        bed.state.crossing.before_write = Some(Box::new(move || {
            // SAFETY: kill sends a signal to the bed's own Xwayland
            assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
            std::thread::sleep(Duration::from_millis(20));
            let resume = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                // SAFETY: as above
                unsafe { libc::kill(pid, libc::SIGCONT) };
            });
            let _ = tx.send(resume);
        }));
        let sent = bed.state.crossing.sent();
        while let Some((ev, seq)) = bed.state.x.poll_for_event_with_sequence().unwrap() {
            bed.state.x_event(ev, seq, &bed.qh);
        }
        bed.state.crossing.flush(&bed.state.x);
        assert!(
            bed.state.crossing.sent() > sent,
            "the loop sent the EnterNotify"
        );
        assert!(
            !bed.state.crossing.unsettled(),
            "the motion's crossing is worked: no settle before the next input"
        );
        rx
    }

    #[test]
    fn on_the_seat_the_enter_the_loop_sent_goes_before_the_next_click() {
        // the motion's crossing is worked by the loop (no click yet), which sends the withheld EnterNotify; the click
        // that follows goes through the seat after it: an X round trip first (`seat_send`'s `fixed`)
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::BUTTON_PRESS);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.seat_barrier();
        bed.state.x.sync().unwrap();
        let resumed = loop_reads_with_xwayland_stopped_before_the_write(&mut bed);
        bed.state.button(0x110, true);
        resumed.recv().unwrap().join().unwrap();
        the_bridges_enter_then_the_press(&bed, w, 1);
    }

    #[test]
    fn on_the_seat_the_enter_the_loop_sent_goes_before_the_next_motions_events() {
        // a parity check with the stock bed: the same with a motion inside the window next, whose MotionNotify goes
        // after the bridge's EnterNotify. It does not fail without `seat_motion`'s `wrote`: with device 2 parked
        // under the window the fixer marks every motion due, which orders it by itself. The test that fails without
        // `wrote` is `on_the_seat_the_roots_leave_the_loop_sent_goes_before_the_next_motions_events` (device 2 on
        // the root, the next motion not due).
        let mut bed = seat_bed!();
        let (_agent, w) = parked_under_a_shown_window(&mut bed, EventMask::POINTER_MOTION);
        bed.state.motion(w, 100.0, 75.0, None);
        bed.state.seat_barrier();
        bed.state.x.sync().unwrap();
        let resumed = loop_reads_with_xwayland_stopped_before_the_write(&mut bed);
        bed.state.motion(w, 110.0, 75.0, None);
        resumed.recv().unwrap().join().unwrap();
        bed.state.seat_barrier();
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut got = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            match ev {
                x11rb::protocol::Event::EnterNotify(e) if e.event == w => {
                    got.push(("enter", e.response_type & 0x80 != 0, e.root_x));
                }
                x11rb::protocol::Event::MotionNotify(e) if e.event == w => {
                    got.push(("motion", false, e.root_x));
                }
                _ => {}
            }
        }
        let enter = got.iter().position(|e| *e == ("enter", true, 320));
        let second = got.iter().position(|e| *e == ("motion", false, 330));
        assert!(
            enter.is_some() && second.is_some() && enter < second,
            "the bridge's EnterNotify, then the second motion's MotionNotify: {got:?}"
        );
    }

    #[test]
    fn a_tray_token_activates_the_clients_window_once() {
        // A3: GNOME's token from the tray icon activates the window the app
        // raises, as it does on GNOME's own Xwayland, without A1's rule.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        provide_token(&bed, client, "gnome-token");

        bed.activate(w, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(
            books.activations,
            vec![(surface, "gnome-token".to_string())]
        );
        assert!(books.activation_tokens.is_empty(), "no A1 token");
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Activated]
        );
        drop(books);

        // used once: the next request takes A1's normal path
        bed.activate(w, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(
            books
                .activations
                .iter()
                .filter(|(_, token)| token == "gnome-token")
                .count(),
            1
        );
        assert_eq!(books.activation_tokens.len(), 1, "A1's own token");
    }

    #[test]
    fn an_expired_tray_token_leaves_a1_in_charge() {
        // A3: 15 s after GNOME gave it, the token is not used.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        use_fake_clock(&mut bed);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        provide_token(&bed, client, "gnome-token");
        advance(15_001);

        bed.activate(w, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert!(
            books
                .activations
                .iter()
                .all(|(_, token)| token != "gnome-token"),
            "{:?}",
            books.activations
        );
        assert_eq!(books.activation_tokens.len(), 1, "A1's own token");
    }

    #[test]
    fn a_tray_token_is_only_for_the_clients_own_window() {
        // A3: the token is the icon's client's, not another client's that
        // asks to activate its own window.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let a = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let (_other, b) = other_window(&bed, (360, 20, 300, 200));
        bed.settle();
        let client_a = bed.state.client_of(a);
        let client_b = bed.state.client_of(b);
        assert_ne!(client_a, client_b);
        provide_token(&bed, client_a, "gnome-token");

        bed.activate(b, 1, 1_000);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert!(
            books
                .activations
                .iter()
                .all(|(_, token)| token != "gnome-token"),
            "{:?}",
            books.activations
        );
        assert_eq!(books.activation_tokens.len(), 1, "A1's own token");
    }

    #[test]
    fn a_tray_token_activates_a_new_window_its_client_maps() {
        // A3: an app that shows a hidden window on Activate, instead of
        // raising one, gets the token at the map.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let first = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let client = bed.state.client_of(first);
        provide_token(&bed, client, "gnome-token");

        let new = bed.window((360, 20, 300, 200), false, &[]);
        bed.settle();
        let surface = bed.state.windows[&new].surface.id().protocol_id();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(
            books.activations,
            vec![(surface, "gnome-token".to_string())]
        );
        assert!(books.activation_tokens.is_empty(), "no A1 token");
        assert_eq!(
            books.activation_outcomes,
            vec![ActivationOutcome::Activated]
        );
    }

    #[test]
    fn _net_supported_announces_activation_and_attention_with_xdg_activation() {
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let supported = root_atoms(&bed, b"_NET_SUPPORTED");
        let active = bed.atom(b"_NET_ACTIVE_WINDOW");
        let demands = bed.atom(b"_NET_WM_STATE_DEMANDS_ATTENTION");
        assert!(supported.contains(&active), "{supported:?}");
        assert!(supported.contains(&demands), "{supported:?}");
    }

    /// A compositor surface for a blank X cursor (mouse-look's trigger).
    fn blank_cursor(bed: &mut Bed) {
        use super::super::CursorImage;
        let compositor = bed.state.compositor.clone().expect("a compositor");
        let surface = bed.state.surfaces.create(&compositor, &bed.qh, 0);
        bed.state.cursor = Some(CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 0,
            blank: true,
        });
    }

    /// Warps the reverse master's X pointer to root `(x, y)`.
    fn warp(bed: &Bed, x: i16, y: i16) {
        use x11rb::protocol::xinput::ConnectionExt as _;
        bed.client
            .xinput_xi_warp_pointer(
                x11rb::NONE,
                bed.root,
                0,
                0,
                0,
                0,
                i32::from(x) << 16,
                i32::from(y) << 16,
                bed.state.devs.pointer,
            )
            .unwrap();
        bed.client.sync().unwrap();
    }

    fn assert_inverse(bed: &Bed, w: Window) {
        let scale = bed.state.scale();
        let s = &bed.state.windows[&w];
        let (ox, oy) = s.frame.content_origin();
        let (x0, y0) = (i32::from(s.at.0), i32::from(s.at.1));
        for (dx, dy) in [(0, 0), (10, 10), (37, 29)] {
            let x = (x0 + dx * i32::try_from(scale).unwrap()) as i16;
            let y = (y0 + dy * i32::try_from(scale).unwrap()) as i16;
            let (sx, sy) = bed.state.surface_point_of(w, x, y).expect("mapped");
            let pos = bed
                .state
                .to_desk(w, sx - f64::from(ox), sy - f64::from(oy))
                .expect("shown");
            let (bx, by) =
                crate::xvfb::selfdrag::root_position(pos, bed.state.screen, f64::from(scale));
            assert!(
                (i32::from(bx) - i32::from(x)).abs() <= 1
                    && (i32::from(by) - i32::from(y)).abs() <= 1,
                "{x},{y} -> {sx},{sy} -> {bx},{by} (S {scale})"
            );
            // the hint is surface-local: the content origin is included, not
            // cancelled by the roundtrip above
            let (ex, ey) =
                if let Some(p) = s.present.as_ref().filter(|p| p.dest.0 > 0 && p.dest.1 > 0) {
                    let (cx, cy) = super::super::present_surface_point(
                        f64::from(x),
                        f64::from(y),
                        p.origin,
                        p.game,
                        p.dest,
                        p.offset,
                        f64::from(scale),
                    );
                    (cx + f64::from(ox), cy + f64::from(oy))
                } else if s.viewport.is_some() {
                    let k = f64::from(s.scales.input_scale(scale));
                    (
                        f64::from(x - s.at.0) / k + f64::from(ox),
                        f64::from(y - s.at.1) / k + f64::from(oy),
                    )
                } else {
                    let k = f64::from(scale);
                    (
                        f64::from(x - s.at.0) / k + f64::from(ox),
                        f64::from(y - s.at.1) / k + f64::from(oy),
                    )
                };
            assert!(
                (sx - ex).abs() < 0.01 && (sy - ey).abs() < 0.01,
                "{x},{y} -> {sx},{sy}, expected {ex},{ey} (content origin {ox},{oy}, S {scale})"
            );
        }
    }

    #[test]
    fn surface_point_of_inverts_to_desk_unframed_and_framed() {
        let mut plain = bed!(false, []);
        let w = plain.window((20, 30, 120, 90), false, &[]);
        plain.settle();
        assert_inverse(&plain, w);

        let Some(mut framed) = Bed::framed(false) else {
            eprintln!("skipped: no decorations here");
            return;
        };
        let w = framed.window((20, 30, 120, 90), false, &[]);
        framed.settle();
        assert_inverse(&framed, w);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn surface_point_of_inverts_to_desk_at_2x_unframed_and_framed() {
        let mut plain = bed!(false, []);
        set_sync_scale(&mut plain, 2);
        let w = plain.window((20, 30, 120, 90), false, &[]);
        plain.settle();
        assert_inverse(&plain, w);

        let Some(mut bed) = Bed::framed(false) else {
            eprintln!("skipped: no decorations here");
            return;
        };
        set_sync_scale(&mut bed, 2);
        let w = bed.window((20, 30, 120, 90), false, &[]);
        bed.settle();
        assert_inverse(&bed, w);
    }

    #[test]
    fn absolute_motion_is_suppressed_while_pending_and_active_and_resumes_after_unlock() {
        let mut bed = bed!(false, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        blank_cursor(&mut bed);
        warp(&bed, 80, 80);
        bed.state.last_pos = Some((80, 80));
        bed.state.pointer_on = Some(w);
        bed.state.lock_pointer(w, false);
        bed.settle();
        assert!(bed.state.lock.as_ref().is_some_and(|l| l.pending));
        // pending: absolute motion does not move the X pointer
        let before = bed.state.query_pointer().unwrap();
        bed.state.motion(w, 100.0, 100.0, None);
        bed.settle();
        assert_eq!(bed.state.query_pointer(), Some(before), "pending");
        // but relative deltas do, from the first event
        let rel = bed.mutter.books().relative_pointers.last().unwrap().0;
        bed.mutter.relative_motion(rel, 5.0, 4.0);
        bed.settle();
        let relative = bed.state.query_pointer().unwrap();
        assert_ne!(relative, before, "relative motion while pending");
        // active: still no absolute motion
        let lp = bed
            .mutter
            .books()
            .locked_pointer_ids
            .last()
            .unwrap()
            .to_owned();
        bed.mutter.lock_event(lp, true);
        bed.settle();
        assert!(bed.state.lock.as_ref().is_some_and(|l| l.active));
        let before = bed.state.query_pointer().unwrap();
        bed.state.motion(w, 150.0, 120.0, None);
        bed.settle();
        assert_eq!(bed.state.query_pointer(), Some(before), "active");
        // unlocked: absolute motion is back
        bed.state.unlock();
        bed.settle();
        bed.state.motion(w, 150.0, 120.0, None);
        bed.settle();
        let pos = bed.state.to_desk(w, 150.0, 120.0).unwrap();
        assert_eq!(
            bed.state.query_pointer(),
            Some(crate::xvfb::selfdrag::root_position(
                pos,
                bed.state.screen,
                f64::from(bed.state.scale())
            ))
        );
    }

    #[test]
    fn a_pending_lock_falls_back_to_absolute_motion_after_250_ms() {
        let mut bed = bed!(false, []);
        use_fake_clock(&mut bed);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        blank_cursor(&mut bed);
        warp(&bed, 80, 80);
        bed.state.last_pos = Some((80, 80));
        bed.state.pointer_on = Some(w);
        bed.state.lock_pointer(w, false);
        bed.settle();
        assert!(bed.state.lock.as_ref().is_some_and(|l| l.pending));
        advance(251);
        bed.state.motion(w, 150.0, 120.0, None);
        bed.settle();
        assert!(bed.state.lock.is_none(), "the pending lock fell back");
        let pos = bed.state.to_desk(w, 150.0, 120.0).unwrap();
        assert_eq!(
            bed.state.query_pointer(),
            Some(crate::xvfb::selfdrag::root_position(
                pos,
                bed.state.screen,
                f64::from(bed.state.scale())
            )),
            "absolute motion resumed"
        );
    }

    #[test]
    fn the_relative_pointer_lives_with_wl_pointer_not_with_a_lock() {
        let mut bed = bed!(false, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        blank_cursor(&mut bed);
        for _ in 0..2 {
            bed.state.lock_pointer(w, false);
            bed.settle();
            assert!(bed.state.lock.is_some());
            bed.state.unlock();
            bed.settle();
        }
        let books = bed.mutter.books();
        assert_eq!(books.relative_pointers.len(), 1, "one for wl_pointer");
        assert_eq!(books.lock_pointers.len(), 2, "a lock each time");
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_warp_lock_on_a_framed_window_at_2x_hints_the_x_pointer_surface_position() {
        let Some(mut bed) = Bed::framed(false) else {
            eprintln!("skipped: no decorations here");
            return;
        };
        set_sync_scale(&mut bed, 2);
        let w = bed.window((20, 30, 160, 120), false, &[]);
        bed.settle();
        bed.painted(w);
        bed.settle();
        blank_cursor(&mut bed);
        warp(&bed, 100, 90);
        bed.state.last_pos = Some((100, 90));
        bed.state.pointer_on = Some(w);
        bed.state.lock_pointer(w, false);
        bed.settle();
        let (lp, rel, hint) = {
            let books = bed.mutter.books();
            assert_eq!(books.lock_pointers.len(), 1);
            (
                books.locked_pointer_ids[0],
                books.relative_pointers[0].0,
                *books.hints.last().expect("the warp's hint"),
            )
        };
        let expected = bed.state.surface_point_of(w, 100, 90).unwrap();
        assert!(
            (hint.1 - expected.0).abs() < 0.01 && (hint.2 - expected.1).abs() < 0.01,
            "warp hint {hint:?}, expected {expected:?}"
        );
        // after a relative step that moved the X pointer, the hint is the X
        // pointer's surface-local position (content origin included)
        bed.mutter.lock_event(lp, true);
        bed.settle();
        let before = bed.mutter.books().hints.len();
        bed.mutter.relative_motion(rel, 3.0, 2.0);
        bed.settle();
        let books = bed.mutter.books();
        assert!(books.hints.len() > before, "a hint after the step");
        let (px, py) = bed.state.query_pointer().unwrap();
        let expected = bed.state.surface_point_of(w, px, py).unwrap();
        let hint = *books.hints.last().unwrap();
        assert!(
            (hint.1 - expected.0).abs() < 0.01 && (hint.2 - expected.1).abs() < 0.01,
            "step hint {hint:?}, X pointer {px},{py} at {expected:?}"
        );
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// Sets `w`'s `_NET_STARTUP_ID` (UTF8_STRING), as GTK 3, Qt and Electron
    /// put it on their toplevel.
    fn set_startup_id(bed: &Bed, w: Window, id: &[u8]) {
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_STARTUP_ID"),
                bed.atom(b"UTF8_STRING"),
                id,
            )
            .unwrap();
    }

    /// A new client window at 20,20, 300x200, not yet mapped.
    fn startup_unmapped_window(bed: &Bed) -> Window {
        let id = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                id,
                bed.root,
                20,
                20,
                300,
                200,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        id
    }

    /// A window mapped with its `_NET_STARTUP_ID` already set.
    fn window_with_startup_id(bed: &Bed, id: &[u8]) -> Window {
        let w = startup_unmapped_window(bed);
        set_startup_id(bed, w, id);
        bed.client.map_window(w).unwrap();
        w
    }

    #[test]
    fn a_startup_id_on_a_mapped_window_activates_it_once() {
        // A4: a GNOME launcher's startup id reaches xdg_activation with the
        // window's surface, completing the launch as on GNOME's Xwayland.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let id = "gnome-shell/App/1-0-host_TIME42";
        let w = window_with_startup_id(&bed, id.as_bytes());
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activations, vec![(surface, id.to_string())]);
    }

    #[test]
    fn a_startup_id_set_after_map_is_used_once_and_a_new_one_again() {
        // A4: PropertyNotify on a shown toplevel; an app that keeps the same
        // property must not activate on every notification.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let first = b"gnome-shell/App/1-0-host_TIME42";
        set_startup_id(&bed, w, first);
        bed.settle();
        assert_eq!(
            bed.mutter.books().activations,
            vec![(surface, String::from_utf8_lossy(first).into_owned())]
        );
        set_startup_id(&bed, w, first);
        bed.settle();
        assert_eq!(bed.mutter.books().activations.len(), 1, "same id, once");
        let second = "gnome-shell/App/2-0-host_TIME43";
        set_startup_id(&bed, w, second.as_bytes());
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(
            books.activations,
            vec![
                (surface, String::from_utf8_lossy(first).into_owned()),
                (surface, second.to_string()),
            ]
        );
    }

    #[test]
    fn a_startup_id_on_the_client_leader_activates_the_toplevel() {
        // A4: GTK 3 also writes the id on its client-leader window.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let leader = startup_unmapped_window(&bed);
        let w = startup_unmapped_window(&bed);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"WM_CLIENT_LEADER"),
                AtomEnum::WINDOW,
                &[leader],
            )
            .unwrap();
        let id = "gnome-shell/App/1-0-host_TIME42";
        set_startup_id(&bed, leader, id.as_bytes());
        bed.client.map_window(w).unwrap();
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert_eq!(books.activations, vec![(surface, id.to_string())]);
        drop(books);
        // and a new id written on the leader after map (PropertyNotify)
        let second = "gnome-shell/App/2-0-host_TIME43";
        set_startup_id(&bed, leader, second.as_bytes());
        bed.settle();
        assert_eq!(
            bed.mutter.books().activations,
            vec![(surface, id.to_string()), (surface, second.to_string())]
        );
    }

    #[test]
    fn an_over_long_or_non_utf8_startup_id_is_ignored() {
        // A4: a cut id would name another launch, so a longer one is not sent.
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let long = "x".repeat(wire::ACTIVATE_TOKEN + 1);
        let w = window_with_startup_id(&bed, long.as_bytes());
        bed.settle();
        set_startup_id(&bed, w, b"\xff\xfe");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert!(books.activations.is_empty());
    }

    #[test]
    fn without_xdg_activation_a_startup_id_sends_nothing() {
        // A4: no global, no activation, and no panic on the shared connection.
        let Some(mut bed) = Bed::without_activation() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        bed.state.announce_wm().unwrap();
        let w = window_with_startup_id(&bed, b"gnome-shell/App/1-0-host_TIME42");
        bed.settle();
        assert!(bed.state.windows.contains_key(&w));
        let books = bed.mutter.books();
        assert_eq!(books.errors, Vec::<String>::new());
        assert!(books.activations.is_empty());
    }

    /// The bridge's one data device (DND-0).
    fn data_device(bed: &Bed) -> u32 {
        let books = bed.mutter.books();
        assert_eq!(books.data_devices.len(), 1, "one data device");
        books.data_devices[0].0
    }

    /// A drag offer with a type and the actions mutter offers.
    fn drag_offer(bed: &Bed, device: u32) -> u32 {
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, "text/plain");
        bed.mutter.offer_source_actions(offer, 7);
        bed.mutter.offer_action(offer, 1);
        offer
    }

    #[test]
    fn the_data_device_is_made_once_whichever_way_the_globals_arrive() {
        // DND-0: the seat and wl_data_device_manager may arrive in either
        // order; exactly one get_data_device comes.
        let bed = bed!(true, []);
        assert_eq!(bed.mutter.books().data_devices.len(), 1);
        let mut bed = match Bed::new_ordered(true, [], true) {
            Some(b) => b,
            None => {
                eprintln!("skipped: no Xvfb here");
                return;
            }
        };
        bed.settle();
        assert_eq!(bed.mutter.books().data_devices.len(), 1);
        assert!(bed.mutter.books().errors.is_empty());
    }

    #[test]
    fn a_drag_offer_over_a_shown_window_is_destroyed_once_at_leave() {
        // DND-0: no accept or set_actions; the enter's offer is destroyed
        // exactly once, at leave.
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        let offer = drag_offer(&bed, device);
        bed.mutter.enter(device, 11, surface, 4.0, 5.0, Some(offer));
        bed.mutter.motion(device, 12, 6.0, 7.0);
        bed.mutter.leave(device);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, vec![offer]);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    #[test]
    fn drop_before_leave_or_without_leave_destroys_the_offer_once() {
        // DND-0: drop accepts nothing; drop then leave, and drop alone, each
        // destroy the current drag offer exactly once.
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);

        let first = drag_offer(&bed, device);
        bed.mutter.enter(device, 21, surface, 4.0, 5.0, Some(first));
        bed.mutter.drop_offer(device);
        bed.mutter.leave(device);
        bed.settle();

        let second = drag_offer(&bed, device);
        bed.mutter
            .enter(device, 22, surface, 4.0, 5.0, Some(second));
        bed.mutter.drop_offer(device);
        bed.settle();

        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, vec![first, second]);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    #[test]
    fn selection_offers_are_destroyed_at_once() {
        // DND-0: the clipboard relay owns the selection; A, B and the null
        // after them leave no offer behind.
        let mut bed = bed!(true, []);
        bed.settle();
        let device = data_device(&bed);
        let a = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(a, "text/plain");
        bed.mutter.selection(device, Some(a));
        let b = bed.mutter.data_offer(device);
        bed.mutter.offer_source_actions(b, 3);
        bed.mutter.selection(device, Some(b));
        bed.mutter.selection(device, None);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, vec![a, b]);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    #[test]
    fn an_orphan_offer_is_destroyed_by_the_next_one() {
        // DND-0: an offer no enter or selection named is destroyed when the
        // next data_offer comes (not leaked).
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        let orphan = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(orphan, "text/plain");

        let used = drag_offer(&bed, device);
        bed.mutter.enter(device, 31, surface, 2.0, 3.0, Some(used));
        bed.mutter.leave(device);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, vec![orphan, used]);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    #[test]
    fn a_hundred_drags_leak_no_offer_and_no_protocol_error() {
        // DND-0: the one connection every shown window is on keeps no offer
        // and makes no request on a destroyed one.
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        for i in 0..100 {
            let offer = drag_offer(&bed, device);
            bed.mutter
                .enter(device, 100 + i, surface, 1.0, 2.0, Some(offer));
            bed.mutter.motion(device, 100 + i, 3.0, 4.0);
            bed.mutter.leave(device);
            bed.settle();
        }
        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys.len(), 100);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// A shown window whose client set `XdndAware` to `version`.
    fn aware_window(bed: &Bed, geom: (i16, i16, u16, u16), version: u32) -> Window {
        let w = bed.window(geom, false, &[]);
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"XdndAware"),
                AtomEnum::ATOM,
                &[version],
            )
            .unwrap();
        w
    }

    /// The ClientMessages the client received since the last call, after a
    /// round trip that flushes both connections.
    fn client_messages(bed: &Bed) -> Vec<ClientMessageEvent> {
        bed.client.sync().unwrap();
        let mut v = Vec::new();
        while let Ok(Some(ev)) = bed.client.poll_for_event() {
            if let x11rb::protocol::Event::ClientMessage(e) = ev {
                v.push(e);
            }
        }
        v
    }

    fn message_of<'a>(
        messages: &'a [ClientMessageEvent],
        bed: &Bed,
        name: &[u8],
    ) -> Vec<&'a ClientMessageEvent> {
        let t = bed.atom(name);
        messages.iter().filter(|m| m.type_ == t).collect()
    }

    /// The target answers `XdndStatus` with `accept` and `action`.
    fn x_status(bed: &Bed, target: Window, accept: bool, action: &[u8]) {
        let ev = ClientMessageEvent::new(
            32,
            bed.state.dnd_window,
            bed.atom(b"XdndStatus"),
            [target, u32::from(accept), 0, 0, bed.atom(action)],
        );
        bed.client
            .send_event(false, bed.state.dnd_window, EventMask::NO_EVENT, ev)
            .unwrap();
    }

    /// The target answers `XdndFinished`.
    fn x_finished(bed: &Bed, target: Window, accepted: bool, action: &[u8]) {
        let ev = ClientMessageEvent::new(
            32,
            bed.state.dnd_window,
            bed.atom(b"XdndFinished"),
            [target, u32::from(accepted), 0, 0, bed.atom(action)],
        );
        bed.client
            .send_event(false, bed.state.dnd_window, EventMask::NO_EVENT, ev)
            .unwrap();
    }

    /// The time of the target's `XdndDrop`, after a round trip.
    fn drop_time(bed: &Bed) -> u32 {
        let messages = client_messages(bed);
        let drops = message_of(&messages, bed, b"XdndDrop");
        assert_eq!(drops.len(), 1, "{messages:?}");
        drops[0].data.as_data32()[2]
    }

    /// Converts `XdndSelection` to `target` on `w`, reads the value (INCR
    /// included), and returns it with whether INCR was used.
    fn dnd_convert(
        bed: &mut Bed,
        w: Window,
        target: &[u8],
        property: &[u8],
        time: u32,
    ) -> (Vec<u8>, bool) {
        let selection = bed.atom(b"XdndSelection");
        let target = bed.atom(target);
        let property = bed.atom(property);
        bed.client
            .change_window_attributes(
                w,
                &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap();
        bed.client
            .convert_selection(w, selection, target, property, time)
            .unwrap();
        bed.client.flush().unwrap();
        let mut got = Vec::new();
        let mut saw_incr = false;
        let mut notified = false;
        let mut done = false;
        let start = Instant::now();
        while !done {
            bed.settle();
            bed.client.sync().unwrap();
            while let Ok(Some(ev)) = bed.client.poll_for_event() {
                match ev {
                    x11rb::protocol::Event::SelectionNotify(e)
                        if e.requestor == w && e.selection == selection && e.target == target =>
                    {
                        assert_ne!(e.property, x11rb::NONE, "the conversion was refused");
                        notified = true;
                        let words = (bed.client.maximum_request_bytes() / 4) as u32;
                        let p = bed
                            .client
                            .get_property(true, w, property, AtomEnum::ANY, 0, words)
                            .unwrap()
                            .reply()
                            .unwrap();
                        assert_eq!(p.bytes_after, 0);
                        if p.type_ == bed.atom(b"INCR") {
                            saw_incr = true;
                            // deleting asks the owner for the first chunk
                            bed.client.delete_property(w, property).unwrap();
                        } else {
                            got.extend_from_slice(&p.value);
                            done = true;
                        }
                    }
                    x11rb::protocol::Event::PropertyNotify(e)
                        if notified
                            && saw_incr
                            && e.window == w
                            && e.atom == property
                            && e.state == x11rb::protocol::xproto::Property::NEW_VALUE =>
                    {
                        let words = (bed.client.maximum_request_bytes() / 4) as u32;
                        let p = bed
                            .client
                            .get_property(true, w, property, AtomEnum::ANY, 0, words)
                            .unwrap()
                            .reply()
                            .unwrap();
                        assert_eq!(p.bytes_after, 0);
                        if p.value.is_empty() {
                            done = true;
                        } else {
                            got.extend_from_slice(&p.value);
                            // ask for the next chunk
                            bed.client.delete_property(w, property).unwrap();
                        }
                    }
                    _ => {}
                }
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(60),
                "conversion took too long"
            );
        }
        (got, saw_incr)
    }

    /// A full Wayland drag over the aware window `w`, dropped with copy.
    fn drop_on(bed: &mut Bed, w: Window, offer: u32, device: u32) -> u32 {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.mutter
            .enter(device, 500, surface, 4.0, 5.0, Some(offer));
        bed.settle();
        x_status(bed, w, true, b"XdndActionCopy");
        bed.settle();
        bed.mutter.drop_offer(device);
        bed.settle();
        drop_time(bed)
    }

    /// DND-1: a Wayland drop's data reaches the X target, which converts
    /// `XdndSelection` and then finishes the drop with copy.
    #[test]
    fn a_wayland_drop_s_uri_list_reaches_the_x_target() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let device = data_device(&bed);
        let payload = b"file:///tmp/a.txt\r\n".to_vec();
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, "text/uri-list");
        bed.mutter.offer_source_actions(offer, 3);
        bed.mutter.offer_action(offer, 1);
        bed.mutter
            .books()
            .receive_payloads
            .insert("text/uri-list".into(), payload.clone());
        let time = drop_on(&mut bed, w, offer, device);
        let (got, saw_incr) = dnd_convert(
            &mut bed,
            w,
            b"text/uri-list",
            b"_XWLBRIDGE_TEST_DND_A",
            time,
        );
        assert_eq!(got, payload);
        assert!(!saw_incr);
        x_finished(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(
            books.offer_receives,
            vec![(offer, "text/uri-list".to_owned())]
        );
        assert_eq!(books.offer_finishes, vec![offer]);
        assert_eq!(books.offer_destroys, vec![offer]);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: a 5 MiB text drop streams through INCR, byte for byte.
    #[test]
    fn a_large_wayland_drop_streams_through_incr() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let device = data_device(&bed);
        // this X server takes 16 MiB requests, so go past its limit (and
        // stay at least at 5 MiB) to make the engine stream through INCR
        let len = (5 << 20).max(bed.client.maximum_request_bytes() + crate::xvfb::xsel::CHUNK);
        let payload: Vec<u8> = (0..len)
            .map(|i: usize| (i.wrapping_mul(31).wrapping_add(7) % 251) as u8)
            .collect();
        let mime = "text/plain;charset=utf-8";
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, mime);
        bed.mutter.offer_source_actions(offer, 1);
        bed.mutter.offer_action(offer, 1);
        bed.mutter
            .books()
            .receive_payloads
            .insert(mime.into(), payload.clone());
        let time = drop_on(&mut bed, w, offer, device);
        let (got, saw_incr) =
            dnd_convert(&mut bed, w, b"UTF8_STRING", b"_XWLBRIDGE_TEST_DND_B", time);
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, payload);
        assert!(saw_incr, "5 MiB must use INCR");
        x_finished(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(
            books.offer_receives,
            vec![(offer, mime.to_owned())],
            "{:?}",
            books.errors
        );
        assert_eq!(books.offer_finishes, vec![offer]);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: TARGETS names the offer's types and their aliases.
    #[test]
    fn a_targets_conversion_lists_the_offer_s_types() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let device = data_device(&bed);
        let mimes = ["text/uri-list", "text/plain;charset=utf-8"];
        let offer = bed.mutter.data_offer(device);
        for m in mimes {
            bed.mutter.offer_mime(offer, m);
        }
        bed.mutter.offer_source_actions(offer, 1);
        bed.mutter.offer_action(offer, 1);
        let time = drop_on(&mut bed, w, offer, device);
        let (bytes, saw_incr) =
            dnd_convert(&mut bed, w, b"TARGETS", b"_XWLBRIDGE_TEST_DND_C", time);
        assert!(!saw_incr);
        let got: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
            .collect();
        let want: Vec<u32> = crate::xvfb::dnd::tables::targets(
            &mimes.iter().map(|m| (*m).to_owned()).collect::<Vec<_>>(),
        )
        .iter()
        .map(|n| bed.atom(n.as_bytes()))
        .collect();
        assert_eq!(got, want);
        x_finished(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert!(books.offer_receives.is_empty());
        assert_eq!(books.offer_finishes, vec![offer]);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: a target destroyed mid-transfer ends the conversion and the
    /// offer once; a following drag works.
    #[test]
    fn a_target_destroyed_mid_transfer_ends_and_a_following_drag_works() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let device = data_device(&bed);
        let mime = "text/plain;charset=utf-8";
        // past this X server's request limit (and at least 5 MiB), so the
        // target really is destroyed while the value is streaming
        let len = (5 << 20).max(bed.client.maximum_request_bytes() + crate::xvfb::xsel::CHUNK);
        let payload: Vec<u8> = (0..len)
            .map(|i: usize| (i.wrapping_mul(17).wrapping_add(3) % 251) as u8)
            .collect();
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, mime);
        bed.mutter.offer_source_actions(offer, 1);
        bed.mutter.offer_action(offer, 1);
        bed.mutter
            .books()
            .receive_payloads
            .insert(mime.into(), payload);
        let time = drop_on(&mut bed, w, offer, device);
        let selection = bed.atom(b"XdndSelection");
        let target = bed.atom(b"UTF8_STRING");
        let property = bed.atom(b"_XWLBRIDGE_TEST_DND_D");
        bed.client
            .convert_selection(w, selection, target, property, time)
            .unwrap();
        bed.client.flush().unwrap();
        // let the transfer start, then take the target away
        for _ in 0..4 {
            bed.settle();
        }
        assert!(
            !bed.mutter.books().offer_receives.is_empty(),
            "the transfer started"
        );
        bed.client.destroy_window(w).unwrap();
        bed.client.sync().unwrap();
        bed.settle();
        {
            let books = bed.mutter.books();
            assert_eq!(books.offer_destroys, vec![offer], "{:?}", books.errors);
            assert!(books.live_offers.is_empty());
            assert!(books.errors.is_empty(), "{:?}", books.errors);
        }
        assert_eq!(bed.state.xsel.buffered_bytes(), 0, "the transfer ended");
        assert!(
            bed.state.xsel.next_deadline().is_none(),
            "no transfer is left behind"
        );

        let next = aware_window(&bed, (40, 40, 300, 200), 5);
        bed.settle();
        let offer2 = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer2, "text/uri-list");
        bed.mutter.offer_source_actions(offer2, 1);
        bed.mutter.offer_action(offer2, 1);
        bed.mutter
            .books()
            .receive_payloads
            .insert("text/uri-list".into(), b"file:///tmp/b\r\n".to_vec());
        let time = drop_on(&mut bed, next, offer2, device);
        let (got, _) = dnd_convert(
            &mut bed,
            next,
            b"text/uri-list",
            b"_XWLBRIDGE_TEST_DND_D2",
            time,
        );
        assert_eq!(got, b"file:///tmp/b\r\n");
        x_finished(&bed, next, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.offer_finishes, vec![offer2]);
        assert_eq!(books.offer_destroys, vec![offer, offer2]);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: two conversions of the same drop are both served.
    #[test]
    fn two_conversions_of_one_drop_are_both_served() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let device = data_device(&bed);
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, "text/uri-list");
        bed.mutter.offer_mime(offer, "text/plain;charset=utf-8");
        bed.mutter.offer_source_actions(offer, 1);
        bed.mutter.offer_action(offer, 1);
        bed.mutter
            .books()
            .receive_payloads
            .insert("text/uri-list".into(), b"file:///tmp/c\r\n".to_vec());
        bed.mutter
            .books()
            .receive_payloads
            .insert("text/plain;charset=utf-8".into(), b"some text".to_vec());
        let time = drop_on(&mut bed, w, offer, device);
        let (uris, _) = dnd_convert(
            &mut bed,
            w,
            b"text/uri-list",
            b"_XWLBRIDGE_TEST_DND_E1",
            time,
        );
        let (text, _) = dnd_convert(&mut bed, w, b"UTF8_STRING", b"_XWLBRIDGE_TEST_DND_E2", time);
        assert_eq!(uris, b"file:///tmp/c\r\n");
        assert_eq!(text, b"some text");
        x_finished(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(
            books.offer_receives,
            vec![
                (offer, "text/uri-list".to_owned()),
                (offer, "text/plain;charset=utf-8".to_owned())
            ],
            "{:?}",
            books.errors
        );
        assert_eq!(books.offer_finishes, vec![offer]);
        assert_eq!(books.offer_destroys, vec![offer]);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: a Wayland drag over a shown X window speaks XDND to it, and
    /// the X target's accept reaches the offer.
    #[test]
    fn a_wayland_drag_over_a_shown_window_speaks_xdnd_to_it() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, "text/uri-list");
        bed.mutter.offer_mime(offer, "text/plain");
        bed.mutter.offer_source_actions(offer, 3);
        bed.mutter.offer_action(offer, 1);
        bed.mutter.enter(device, 11, surface, 4.0, 5.0, Some(offer));
        bed.settle();

        let messages = client_messages(&bed);
        let enters = message_of(&messages, &bed, b"XdndEnter");
        assert_eq!(enters.len(), 1, "{messages:?}");
        let e = enters[0].data.as_data32();
        assert_eq!(enters[0].window, w);
        assert_eq!(e[0], bed.state.dnd_window, "the source is D");
        assert_eq!(e[1] >> 24, 5, "version 5 with the target");
        assert_eq!(e[2], bed.atom(b"text/uri-list"));
        assert_eq!(e[3], bed.atom(b"text/plain"));

        let positions = message_of(&messages, &bed, b"XdndPosition");
        assert_eq!(positions.len(), 1, "{messages:?}");
        let p = positions[0].data.as_data32();
        assert_eq!(positions[0].window, w);
        assert_eq!(p[2] >> 16, 24, "root x");
        assert_eq!(p[2] & 0xffff, 25, "root y");
        assert_eq!(p[4], bed.atom(b"XdndActionCopy"));

        x_status(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert!(
            books
                .offer_accepts
                .contains(&(offer, 11, Some("text/uri-list".to_owned()))),
            "{:?}",
            books.offer_accepts
        );
        assert!(
            books.offer_actions.contains(&(offer, 3, 0)),
            "the source's actions, no preference at enter: {:?}",
            books.offer_actions
        );
        assert!(
            books.offer_actions.contains(&(offer, 3, 1)),
            "the target's copy preferred: {:?}",
            books.offer_actions
        );
        assert!(books.errors.is_empty(), "{:?}", books.errors);
        assert!(books.live_offers.contains(&offer), "the drag goes on");
    }

    /// DND-1: leaving the window sends XdndLeave, and the offer is destroyed
    /// exactly once.
    #[test]
    fn leaving_a_shown_window_sends_xdnd_leave_and_destroys_the_offer() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        let offer = drag_offer(&bed, device);
        bed.mutter.enter(device, 12, surface, 4.0, 5.0, Some(offer));
        bed.settle();
        bed.mutter.leave(device);
        bed.settle();

        let messages = client_messages(&bed);
        let leaves = message_of(&messages, &bed, b"XdndLeave");
        assert_eq!(leaves.len(), 1, "{messages:?}");
        assert_eq!(leaves[0].window, w);
        assert_eq!(leaves[0].data.as_data32()[0], bed.state.dnd_window);
        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, vec![offer]);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: the drop reaches the X target, its conversion of
    /// XdndSelection is served from the Wayland offer, and its
    /// XdndFinished(1, copy) ends the offer once, without a protocol error.
    #[test]
    fn a_drop_reaches_the_target_and_its_conversion_is_served() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        let payload = b"file:///tmp/a.txt\r\n".to_vec();
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, "text/uri-list");
        bed.mutter.offer_source_actions(offer, 3);
        bed.mutter.offer_action(offer, 1);
        bed.mutter
            .books()
            .receive_payloads
            .insert("text/uri-list".into(), payload.clone());
        bed.mutter.enter(device, 13, surface, 4.0, 5.0, Some(offer));
        bed.settle();
        x_status(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        bed.mutter.drop_offer(device);
        bed.settle();

        let messages = client_messages(&bed);
        let drops = message_of(&messages, &bed, b"XdndDrop");
        assert_eq!(drops.len(), 1, "{messages:?}");
        assert_eq!(drops[0].window, w);
        let drop_time = drops[0].data.as_data32()[2];

        let (got, saw_incr) = dnd_convert(
            &mut bed,
            w,
            b"text/uri-list",
            b"_XWLBRIDGE_TEST_DND",
            drop_time,
        );
        assert_eq!(got, payload);
        assert!(!saw_incr);
        x_finished(&bed, w, true, b"XdndActionCopy");
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, vec![offer]);
        assert_eq!(books.offer_finishes, vec![offer]);
        assert!(books.live_offers.is_empty());
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: a shown window destroyed under the drag is gone first: the
    /// offer is kept (the compositor's leave of the destroyed surface must
    /// not destroy it), and nothing is sent to the destroyed window.
    #[test]
    fn a_shown_window_destroyed_under_the_drag_keeps_the_offer() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let device = data_device(&bed);
        let offer = drag_offer(&bed, device);
        bed.mutter.enter(device, 14, surface, 4.0, 5.0, Some(offer));
        bed.settle();

        bed.client.destroy_window(w).unwrap();
        bed.settle();
        // the compositor's leave of the surface the bridge destroyed
        bed.mutter.leave(device);
        bed.settle();

        let books = bed.mutter.books();
        assert_eq!(books.offer_destroys, Vec::<u32>::new());
        assert!(books.live_offers.contains(&offer));
        assert_eq!(
            bed.state.dnd.parked_offers(),
            vec![crate::xvfb::dnd::OfferId(offer)]
        );
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-1: D is only the source window: never shown, adopted, listed or
    /// watched with DAMAGE.
    #[test]
    fn the_drag_source_window_is_never_shown_adopted_listed_or_damaged() {
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let d = bed.state.dnd_window;
        assert_ne!(d, 0);
        assert_ne!(d, w);
        assert_ne!(d, bed.root);
        let attrs = bed
            .client
            .get_window_attributes(d)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(attrs.class, WindowClass::INPUT_ONLY);
        assert_eq!(attrs.map_state, x11rb::protocol::xproto::MapState::UNMAPPED);
        assert!(attrs.override_redirect);
        assert!(!bed.state.windows.contains_key(&d));
        assert!(!bed.state.adopted_damage.contains_key(&d));
        bed.state.announce_wm().unwrap();
        assert!(!root_windows(&bed, b"_NET_CLIENT_LIST").contains(&d));
        assert!(!root_windows(&bed, b"_NET_CLIENT_LIST_STACKING").contains(&d));
    }

    /// [`arm_x_source`] with button 1 pressed in X by `State::button`.
    fn arm_x_source_pressed(bed: &mut Bed, w: Window, serial: u32) {
        let selection = bed.atom(b"XdndSelection");
        bed.client
            .set_selection_owner(x11rb::NONE, selection, x11rb::CURRENT_TIME)
            .unwrap();
        bed.client.flush().unwrap();
        bed.settle();
        bed.state.windows.get_mut(&w).unwrap().press_serial = serial;
        bed.state.press_serial = serial;
        bed.state.button(0x110, true);
        bed.state.held_on = Some(w);
        bed.client
            .set_selection_owner(w, selection, x11rb::CURRENT_TIME)
            .unwrap();
        bed.client.flush().unwrap();
        bed.settle();
    }

    /// Takes XdndSelection on `w` with button `serial` held on it (the
    /// pointer path's state), as the start of an X app's drag.
    fn arm_x_source(bed: &mut Bed, w: Window, serial: u32) {
        let selection = bed.atom(b"XdndSelection");
        bed.client
            .set_selection_owner(x11rb::NONE, selection, x11rb::CURRENT_TIME)
            .unwrap();
        bed.client.flush().unwrap();
        bed.settle();
        bed.state.windows.get_mut(&w).unwrap().press_serial = serial;
        bed.state.press_serial = serial;
        bed.state.buttons_down.push(1);
        bed.state.held_on = Some(w);
        bed.client
            .set_selection_owner(w, selection, x11rb::CURRENT_TIME)
            .unwrap();
        bed.client.flush().unwrap();
        bed.settle();
    }

    /// `XdndEnter` to `to` from the X source `source`, with up to three
    /// inline types.
    fn xdnd_enter(bed: &Bed, to: Window, source: Window, version: u8, types: &[&[u8]]) {
        let atom = |name: &[u8]| {
            types
                .iter()
                .position(|t| *t == name)
                .map(|_| bed.atom(name))
        };
        let _ = atom;
        let mut data = [source, u32::from(version) << 24, 0, 0, 0];
        for (i, name) in types.iter().take(3).enumerate() {
            data[2 + i] = bed.atom(name);
        }
        let ev = ClientMessageEvent::new(32, to, bed.atom(b"XdndEnter"), data);
        bed.client
            .send_event(false, to, EventMask::NO_EVENT, ev)
            .unwrap();
        bed.client.flush().unwrap();
    }

    /// `XdndPosition` to `to` from the X source `source`, action copy.
    fn xdnd_position(bed: &Bed, to: Window, source: Window) {
        let data = [
            source,
            0,
            (20u32 << 16) | 20,
            1234,
            bed.atom(b"XdndActionCopy"),
        ];
        let ev = ClientMessageEvent::new(32, to, bed.atom(b"XdndPosition"), data);
        bed.client
            .send_event(false, to, EventMask::NO_EVENT, ev)
            .unwrap();
        bed.client.flush().unwrap();
    }

    /// `XdndLeave` to `to` from the X source `source`.
    fn xdnd_leave(bed: &Bed, to: Window, source: Window) {
        let ev = ClientMessageEvent::new(32, to, bed.atom(b"XdndLeave"), [source, 0, 0, 0, 0]);
        bed.client
            .send_event(false, to, EventMask::NO_EVENT, ev)
            .unwrap();
        bed.client.flush().unwrap();
    }

    fn proxy_mapped(bed: &Bed) -> bool {
        bed.client
            .get_window_attributes(bed.state.dnd_proxy)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
            == x11rb::protocol::xproto::MapState::VIEWABLE
    }

    /// An X source's drag is armed and has left its window: P is mapped and
    /// its `XdndEnter` started the Wayland source. Returns the window and
    /// source.
    fn started_x_drag(bed: &mut Bed) -> (Window, u32) {
        started_x_drag_with(bed, false)
    }

    /// [`started_x_drag`]; `pressed`: the button is pressed in X too, through
    /// the bridge's own path (`State::button`, XTest on the reverse pointer),
    /// so a test can read the X button state.
    fn started_x_drag_with(bed: &mut Bed, pressed: bool) -> (Window, u32) {
        let w = aware_window(bed, (20, 20, 300, 200), 5);
        bed.settle();
        if pressed {
            arm_x_source_pressed(bed, w, 77);
        } else {
            arm_x_source(bed, w, 77);
        }
        assert!(bed.state.dnd.armed());
        bed.state.dnd_origin_left();
        bed.settle();
        assert!(proxy_mapped(bed));
        xdnd_enter(
            bed,
            bed.state.dnd_proxy,
            w,
            5,
            &[b"text/uri-list", b"UTF8_STRING"],
        );
        bed.settle();
        let source = bed.mutter.books().start_drags.last().unwrap().0;
        (w, source)
    }

    /// DND-2: an X app's drag leaving its shown window becomes a Wayland
    /// drag from the origin's surface, with the types the X source offers.
    #[test]
    fn an_x_drag_leaving_its_window_starts_a_wayland_source() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let origin = bed.state.windows[&w].surface.id().protocol_id();
        arm_x_source(&mut bed, w, 77);
        assert!(bed.state.dnd.armed());
        assert!(!proxy_mapped(&bed), "nothing before the pointer leaves");
        bed.state.dnd_origin_left();
        bed.settle();
        assert!(proxy_mapped(&bed));
        let attrs = bed
            .client
            .get_window_attributes(bed.state.dnd_proxy)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(attrs.class, WindowClass::INPUT_ONLY);
        assert!(attrs.override_redirect);
        let aware = bed
            .client
            .get_property(
                false,
                bed.state.dnd_proxy,
                bed.atom(b"XdndAware"),
                AtomEnum::ATOM,
                0,
                1,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(aware.value32().unwrap().next(), Some(5));

        xdnd_enter(
            &bed,
            bed.state.dnd_proxy,
            w,
            5,
            &[b"text/uri-list", b"UTF8_STRING"],
        );
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.data_sources.len(), 1, "{:?}", books.errors);
        let source = books.data_sources[0];
        assert_eq!(
            books.start_drags,
            vec![(source, origin, None, 77)],
            "{:?}",
            books.errors
        );
        assert_eq!(
            books.source_offers,
            vec![
                (source, "text/uri-list".to_owned()),
                (source, "text/plain;charset=utf-8".to_owned()),
                (source, "UTF8_STRING".to_owned()),
            ]
        );
        assert_eq!(
            books.source_action_sets,
            vec![(source, crate::xvfb::dnd::ALL)]
        );
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// Delivers one `wl_keyboard` event to the bridge and works the
    /// dispatch's end, as the loop does.
    fn deliver_keyboard(bed: &mut Bed, ev: wayland_client::protocol::wl_keyboard::Event) {
        let keyboard = bed
            .state
            .keyboard
            .clone()
            .expect("the bridge has a keyboard");
        wayland_client::Dispatch::<wayland_client::protocol::wl_keyboard::WlKeyboard, ()>::event(
            &mut bed.state,
            &keyboard,
            ev,
            &(),
            &bed.wl,
            &bed.qh,
        );
        bed.state.after_dispatch(&bed.qh);
        bed.state.dnd_tick();
    }

    /// Delivers one `wl_keyboard` event without ending the dispatch, so a
    /// test can put several in one batch.
    fn feed_keyboard(bed: &mut Bed, ev: wayland_client::protocol::wl_keyboard::Event) {
        let keyboard = bed
            .state
            .keyboard
            .clone()
            .expect("the bridge has a keyboard");
        wayland_client::Dispatch::<wayland_client::protocol::wl_keyboard::WlKeyboard, ()>::event(
            &mut bed.state,
            &keyboard,
            ev,
            &(),
            &bed.wl,
            &bed.qh,
        );
    }

    fn keyboard_leave(bed: &mut Bed, w: Window, serial: u32) {
        let surface = bed.state.windows[&w].surface.clone();
        deliver_keyboard(
            bed,
            wayland_client::protocol::wl_keyboard::Event::Leave { serial, surface },
        );
    }

    fn keyboard_enter(bed: &mut Bed, serial: u32, w: Window, keys: &[u32]) {
        let surface = bed.state.windows[&w].surface.clone();
        let keys = keys.iter().flat_map(|k| k.to_ne_bytes()).collect();
        deliver_keyboard(
            bed,
            wayland_client::protocol::wl_keyboard::Event::Enter {
                serial,
                surface,
                keys,
            },
        );
    }

    /// X key `kc` is down: core QueryKeymap on the bridge's own connection,
    /// whose ClientPointer is the reverse master, reads the reverse keyboard.
    fn x_key_down(bed: &Bed, kc: u8) -> bool {
        let keys = bed.state.x.query_keymap().unwrap().reply().unwrap().keys;
        keys[usize::from(kc / 8)] & (1 << (kc % 8)) != 0
    }

    /// The reverse pointer's button mask (core QueryPointer on the bridge's
    /// connection; Button1Mask is 0x100).
    fn x_buttons(bed: &Bed) -> u16 {
        u16::from(
            bed.state
                .x
                .query_pointer(bed.root)
                .unwrap()
                .reply()
                .unwrap()
                .mask,
        )
    }

    /// Selects core and XI2 (every master) FocusOut on `w` for the client,
    /// and drops what the client received so far.
    fn select_focus_out(bed: &Bed, w: Window) {
        use x11rb::protocol::xinput;
        bed.client
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::FOCUS_CHANGE),
            )
            .unwrap();
        bed.client
            .xinput_xi_select_events(
                w,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![xinput::XIEventMask::FOCUS_OUT],
                }],
            )
            .unwrap();
        bed.client.sync().unwrap();
        while let Ok(Some(_)) = bed.client.poll_for_event() {}
    }

    /// The FocusOut events (core or XI2) `w` got since the last call.
    fn focus_outs(bed: &Bed, w: Window) -> usize {
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut n = 0;
        while let Ok(Some(ev)) = bed.client.poll_for_event() {
            match ev {
                x11rb::protocol::Event::FocusOut(e) if e.event == w => n += 1,
                x11rb::protocol::Event::XinputFocusOut(e) if e.event == w => n += 1,
                _ => {}
            }
        }
        n
    }

    /// mutter's drag of the bridge's source `source` enters the shown
    /// window `w2` (one that speaks XDND) with the bridge's own offer: the
    /// first target event, then the offer, its type and every action.
    fn own_offer_over(bed: &mut Bed, source: u32, w2: Window) -> u32 {
        bed.mutter.source_target(source, None);
        let device = data_device(bed);
        let offer = bed.mutter.data_offer(device);
        bed.mutter.offer_mime(offer, "text/uri-list");
        bed.mutter.offer_source_actions(offer, 7);
        let surface = bed.state.windows[&w2].surface.id().protocol_id();
        bed.mutter
            .enter(device, 90, surface, 10.0, 10.0, Some(offer));
        bed.settle();
        assert!(
            bed.mutter.books().offer_actions.contains(&(offer, 7, 1)),
            "the own offer over an XDND window takes a copy: {:?}",
            bed.mutter.books().errors
        );
        offer
    }

    /// Selects XI2 raw key presses and releases on the root for the client
    /// (every master), and drops what it received so far.
    fn select_raw_keys(bed: &Bed) {
        use x11rb::protocol::xinput;
        bed.client
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        bed.client
            .xinput_xi_select_events(
                bed.root,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![
                        xinput::XIEventMask::RAW_KEY_PRESS | xinput::XIEventMask::RAW_KEY_RELEASE,
                    ],
                }],
            )
            .unwrap();
        bed.client.sync().unwrap();
        while let Ok(Some(_)) = bed.client.poll_for_event() {}
    }

    /// The raw key events since the last call, in the X server's order.
    fn raw_keys(bed: &Bed) -> Vec<String> {
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut order = Vec::new();
        while let Ok(Some(ev)) = bed.client.poll_for_event() {
            match ev {
                x11rb::protocol::Event::XinputRawKeyPress(e) => {
                    order.push(format!("press {}", e.detail))
                }
                x11rb::protocol::Event::XinputRawKeyRelease(e) => {
                    order.push(format!("release {}", e.detail))
                }
                _ => {}
            }
        }
        order
    }

    /// The drag's end in one dispatch, as mutter sends it: `cancelled`, then
    /// the drag-ending keyboard enter on `w` with `keys`, then the
    /// dispatch's end.
    fn cancel_with_enter(bed: &mut Bed, source: u32, w: Window, keys: &[u32]) {
        bed.mutter.source_cancelled(source);
        bed.queue.roundtrip(&mut bed.state).unwrap();
        let surface = bed.state.windows[&w].surface.clone();
        feed_keyboard(
            bed,
            wayland_client::protocol::wl_keyboard::Event::Enter {
                serial: 702,
                surface,
                keys: keys.iter().flat_map(|k| k.to_ne_bytes()).collect(),
            },
        );
        bed.state.after_dispatch(&bed.qh);
        bed.state.x.flush().unwrap();
    }

    /// K: the keyboard leave at the start of the bridge's own drag is
    /// deferred. Between it and the drag-ending enter, the desktop keyboard
    /// stays on the origin, the X focus stays (no FocusOut), and the key held
    /// for the drag stays down in X.
    #[test]
    fn a_drag_starting_keyboard_leave_keeps_the_keys_and_the_x_focus() {
        let mut bed = bed!(true, []);
        let (w, _source) = started_x_drag(&mut bed);
        focus_keyboard(&mut bed, w, 700);
        bed.state.focus_x(w);
        // Shift_L held for the drag: X key 50, through XTest
        bed.state.key(42, true);
        select_focus_out(&bed, w);
        let x_focus = bed.state.x_focus;
        assert_eq!(x_focus, Some(w));
        assert!(x_key_down(&bed, 50));
        keyboard_leave(&mut bed, w, 701);
        bed.settle();
        // between the leave and the enter
        assert!(bed.state.dnd.holds_buttons());
        assert_eq!(bed.state.keyboard_on, Some(w), "no keyboard_left");
        assert_eq!(bed.state.x_focus, x_focus, "the X focus stays");
        assert_eq!(focus_outs(&bed, w), 0, "no FocusOut mid-drag");
        assert!(x_key_down(&bed, 50), "the key held for the drag stays down");
        keyboard_enter(&mut bed, 702, w, &[42]);
        assert!(x_key_down(&bed, 50), "still held at the enter");
        assert_eq!(focus_outs(&bed, w), 0);
    }

    /// K: the drag ends (`cancelled`) and the drag-ending enter, in that
    /// dispatch, no longer holds the key: it goes up in X.
    #[test]
    fn a_drag_ending_keyboard_enter_releases_the_keys_let_go() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        focus_keyboard(&mut bed, w, 700);
        bed.state.key(42, true);
        keyboard_leave(&mut bed, w, 701);
        assert!(x_key_down(&bed, 50), "deferred: still down");
        cancel_with_enter(&mut bed, source, w, &[]);
        assert!(!bed.state.dnd.holds_buttons(), "the drag ended there");
        assert!(!x_key_down(&bed, 50), "the key let go is up in X");
        assert!(!bed.state.keys_held.contains(50));
        assert_eq!(bed.state.keyboard_on, Some(w));
    }

    /// K detail: the drag's deferred leave and its enter on the same window
    /// write no `_NET_ACTIVE_WINDOW` (GNOME's Xwayland keeps the key focus
    /// on the origin, drag_xgrab_get_focus_surface :854).
    #[test]
    fn a_drag_ending_enter_on_the_origin_writes_no_active_window() {
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let (w, source) = started_x_drag(&mut bed);
        focus_keyboard(&mut bed, w, 700);
        let active = bed.atom(b"_NET_ACTIVE_WINDOW");
        // set_active writes in this bed (the count below means something)
        bed.state.set_active(Some(w));
        bed.state.x.sync().unwrap();
        assert_eq!(root_windows(&bed, b"_NET_ACTIVE_WINDOW"), vec![w]);
        bed.client
            .change_window_attributes(
                bed.root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap();
        bed.client.sync().unwrap();
        while let Ok(Some(_)) = bed.client.poll_for_event() {}
        keyboard_leave(&mut bed, w, 701);
        cancel_with_enter(&mut bed, source, w, &[]);
        bed.settle();
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut writes = 0;
        while let Ok(Some(ev)) = bed.client.poll_for_event() {
            if let x11rb::protocol::Event::PropertyNotify(e) = ev
                && e.window == bed.root
                && e.atom == active
            {
                writes += 1;
            }
        }
        assert!(!bed.state.dnd.holds_buttons());
        assert_eq!(bed.state.keyboard_on, Some(w));
        assert_eq!(writes, 0, "_NET_ACTIVE_WINDOW rewritten");
    }

    /// E: `cancelled` and the KEY_ESC enter in one dispatch: the X source
    /// gets the Escape press before the release of its button (XI2 raw
    /// events on the root, in the order the X server made them), as on
    /// GNOME's Xwayland where it sees the key first; the user's release of
    /// Escape follows.
    #[test]
    fn an_escape_cancel_presses_escape_in_x_before_the_release() {
        use x11rb::protocol::xinput;
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag_with(&mut bed, true);
        assert_ne!(x_buttons(&bed) & 0x100, 0, "button 1 is down in X");
        focus_keyboard(&mut bed, w, 700);
        keyboard_leave(&mut bed, w, 701);
        bed.client
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        bed.client
            .xinput_xi_select_events(
                bed.root,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![
                        xinput::XIEventMask::RAW_KEY_PRESS
                            | xinput::XIEventMask::RAW_KEY_RELEASE
                            | xinput::XIEventMask::RAW_BUTTON_RELEASE,
                    ],
                }],
            )
            .unwrap();
        bed.client.sync().unwrap();
        while let Ok(Some(_)) = bed.client.poll_for_event() {}
        cancel_with_enter(&mut bed, source, w, &[1]);
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut order = Vec::new();
        while let Ok(Some(ev)) = bed.client.poll_for_event() {
            match ev {
                x11rb::protocol::Event::XinputRawKeyPress(e) => {
                    order.push(format!("press {}", e.detail))
                }
                x11rb::protocol::Event::XinputRawKeyRelease(e) => {
                    order.push(format!("release {}", e.detail))
                }
                x11rb::protocol::Event::XinputRawButtonRelease(e) => {
                    order.push(format!("button-release {}", e.detail))
                }
                _ => {}
            }
        }
        let escape = order.iter().position(|e| e == "press 9");
        let release = order.iter().position(|e| e == "button-release 1");
        assert!(
            escape.is_some() && release.is_some() && escape < release,
            "{order:?}"
        );
        assert_eq!(x_buttons(&bed) & 0x100, 0, "button 1 is up");
        assert!(x_key_down(&bed, 9), "the X source got the press");
        assert!(!order.contains(&"release 9".to_owned()), "{order:?}");
        // the user's own release of Escape reaches X
        feed_keyboard(
            &mut bed,
            wayland_client::protocol::wl_keyboard::Event::Key {
                serial: 703,
                time: 2,
                key: 1,
                state: wayland_client::WEnum::Value(
                    wayland_client::protocol::wl_keyboard::KeyState::Released,
                ),
            },
        );
        bed.state.after_dispatch(&bed.qh);
        assert!(!x_key_down(&bed, 9), "Escape is up again");
    }

    /// E decision: the KEY_ESC enter comes a dispatch after `cancelled`.
    /// The first dispatch ends the X drag through XDND as before (the
    /// refusing status, the release, at its end), and the later enter is a
    /// plain one: no Escape is pressed in X.
    #[test]
    fn an_escape_enter_a_dispatch_after_the_cancel_presses_no_escape() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag_with(&mut bed, true);
        focus_keyboard(&mut bed, w, 700);
        keyboard_leave(&mut bed, w, 701);
        client_messages(&bed);
        bed.mutter.source_cancelled(source);
        bed.queue.roundtrip(&mut bed.state).unwrap();
        bed.state.after_dispatch(&bed.qh);
        bed.state.x.flush().unwrap();
        assert!(!bed.state.dnd.holds_buttons());
        assert!(bed.state.buttons_down.is_empty());
        assert_eq!(
            x_buttons(&bed) & 0x100,
            0,
            "released at the first dispatch's end"
        );
        let messages = client_messages(&bed);
        let statuses = message_of(&messages, &bed, b"XdndStatus");
        let last = statuses.last().expect("the refusal");
        assert_eq!(last.data.as_data32()[1] & 1, 0);
        assert!(bed.state.dnd_deferred_leave.is_none(), "the leave applied");
        keyboard_enter(&mut bed, 702, w, &[1]);
        assert!(!x_key_down(&bed, 9), "no Escape pressed in X");
        assert!(!bed.state.keys_held.contains(9));
    }

    /// B7: a Shift held before the press is the user's own: the sync at the
    /// arm tells the machine (mutter's drag starts from the modifiers held
    /// then, :816), so GNOME's move over a shown X window is explained
    /// already and nothing is injected.
    #[test]
    fn a_shift_held_before_the_drag_is_not_injected_again() {
        let mut bed = bed!(true, []);
        let w2 = aware_window(&bed, (360, 20, 300, 200), 5);
        bed.settle();
        // Shift_L (X 50) while the machine is idle
        bed.state.key(42, true);
        let (_w, source) = started_x_drag(&mut bed);
        let offer = own_offer_over(&mut bed, source, w2);
        bed.mutter.offer_action(offer, 2);
        bed.settle();
        assert!(
            bed.state.injected_keys.is_empty(),
            "{:?}",
            bed.state.injected_keys
        );
        assert_eq!(bed.state.dnd.injected(), 0);
        assert!(x_key_down(&bed, 50), "the user's Shift stays down in X");
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// B7: a middle-button drag is GNOME's ask (BUTTON2_MASK, :426): the
    /// sync at the arm tells the machine, so no Alt is injected for it.
    #[test]
    fn a_middle_button_drag_injects_no_alt() {
        let mut bed = bed!(true, []);
        let w2 = aware_window(&bed, (360, 20, 300, 200), 5);
        bed.settle();
        // BTN_MIDDLE: X button 2 while the machine is idle
        bed.state.button(0x112, true);
        assert_ne!(x_buttons(&bed) & 0x200, 0, "button 2 is down in X");
        let (_w, source) = started_x_drag(&mut bed);
        let offer = own_offer_over(&mut bed, source, w2);
        bed.mutter.offer_action(offer, 4);
        bed.settle();
        assert!(
            bed.state.injected_keys.is_empty(),
            "{:?}",
            bed.state.injected_keys
        );
        assert_eq!(bed.state.dnd.injected(), 0);
        assert!(!x_key_down(&bed, 64), "no Alt in X");
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// N4: the injected Alt goes on the modifier map's first Mod1 key, here
    /// not 64 (the map puts Mod1 on keycode 133 only, as altwin:swap_alt_win
    /// puts it on the Super key), and the drag-ending enter is compared with
    /// that key: the user holding it (evdev 125) keeps it down.
    #[test]
    fn an_injected_alt_on_another_key_stays_down_when_the_enter_holds_it() {
        let mut bed = bed!(true, []);
        let map = bed.state.x.get_modifier_mapping().unwrap().reply().unwrap();
        let per = usize::from(map.keycodes_per_modifier());
        let mut codes = map.keycodes.clone();
        for c in codes.iter_mut() {
            if *c == 133 {
                *c = 0;
            }
        }
        for (i, c) in codes[3 * per..4 * per].iter_mut().enumerate() {
            *c = if i == 0 { 133 } else { 0 };
        }
        let status = bed
            .state
            .x
            .set_modifier_mapping(&codes)
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(status, x11rb::protocol::xproto::MappingStatus::SUCCESS);
        bed.state.refresh_modmap();
        assert_eq!(
            crate::xvfb::reverse::kbdstate::modifier_keycode_in(&bed.state.modmap, 8),
            Some(133)
        );
        let w2 = aware_window(&bed, (360, 20, 300, 200), 5);
        bed.settle();
        let (w, source) = started_x_drag(&mut bed);
        focus_keyboard(&mut bed, w, 700);
        keyboard_leave(&mut bed, w, 701);
        let offer = own_offer_over(&mut bed, source, w2);
        // GNOME asks (the user's Alt, which is the Super key here)
        bed.mutter.offer_action(offer, 4);
        bed.settle();
        assert_eq!(
            bed.state.injected_keys,
            vec![(crate::xvfb::dnd::Modifier::Alt, 133)]
        );
        assert!(x_key_down(&bed, 133));
        cancel_with_enter(&mut bed, source, w, &[125]);
        assert!(bed.state.injected_keys.is_empty());
        assert!(x_key_down(&bed, 133), "nothing released: the user holds it");
        assert!(bed.state.keys_held.contains(133));
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// K: a drag that ends without a keyboard enter applies the deferred
    /// leave as before.
    #[test]
    fn a_drag_ending_without_an_enter_applies_the_deferred_leave() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        bed.state.focus_x(w);
        focus_keyboard(&mut bed, w, 700);
        bed.state
            .keys_held
            .press(50, super::super::coreroute::Device::Reverse);
        keyboard_leave(&mut bed, w, 701);
        assert!(bed.state.dnd.holds_buttons());
        // the compositor cancels the bridge's source, and no keyboard enter
        // comes in that dispatch
        let id = bed
            .state
            .dnd_sources
            .iter()
            .find(|(_, o)| o.id().protocol_id() == source)
            .map(|(&id, _)| id)
            .expect("the drag's source");
        let cmds = bed.state.dnd.source_cancelled(id, 0);
        bed.state.dnd_apply(cmds);
        bed.state.after_dispatch(&bed.qh);
        bed.state.dnd_tick();
        assert!(!bed.state.dnd.holds_buttons());
        assert_eq!(bed.state.keyboard_on, None);
        assert!(bed.state.keyboard_away);
        assert!(bed.state.keys_held.is_empty());
    }

    /// B5: key and button events with no drag cost no XKB round trip (the
    /// modifier map is cached).
    #[test]
    fn a_hundred_keys_with_no_drag_ask_the_x_server_no_modifier_map() {
        let mut bed = bed!(true, []);
        let before = crate::xvfb::reverse::kbdstate::modmap_queries();
        for i in 0..100u32 {
            bed.state.key(30 + (i % 10), true);
            bed.state.key(30 + (i % 10), false);
        }
        bed.state.button(0x110, true);
        bed.state.button(0x110, false);
        let after = crate::xvfb::reverse::kbdstate::modmap_queries();
        assert_eq!(after, before, "each event asked the X server for the map");
    }

    /// N1: the drag-ending enter carries Escape and its release comes in the
    /// same dispatch: the bridge's KeyEscape must press and release at once,
    /// or Escape stays down and autorepeats.
    #[test]
    fn an_escape_released_in_the_same_dispatch_does_not_stay_down() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        focus_keyboard(&mut bed, w, 700);
        // start_drag's keyboard leave (deferred): the enter below ends the drag
        keyboard_leave(&mut bed, w, 699);
        select_raw_keys(&bed);
        let id = bed
            .state
            .dnd_sources
            .iter()
            .find(|(_, o)| o.id().protocol_id() == source)
            .map(|(&id, _)| id)
            .expect("the drag's source");
        let cmds = bed.state.dnd.source_cancelled(id, 0);
        bed.state.dnd_apply(cmds);
        // the enter with Escape, then its release, in one dispatch
        let surface = bed.state.windows[&w].surface.clone();
        feed_keyboard(
            &mut bed,
            wayland_client::protocol::wl_keyboard::Event::Enter {
                serial: 701,
                surface: surface.clone(),
                keys: 1u32.to_ne_bytes().to_vec(),
            },
        );
        feed_keyboard(
            &mut bed,
            wayland_client::protocol::wl_keyboard::Event::Key {
                serial: 702,
                time: 1,
                key: 1,
                state: wayland_client::WEnum::Value(
                    wayland_client::protocol::wl_keyboard::KeyState::Released,
                ),
            },
        );
        bed.state.after_dispatch(&bed.qh);
        bed.state.x.flush().unwrap();
        // the raw key events the X server made: Escape pressed for the X
        // source, then released
        let order = raw_keys(&bed);
        let press = order.iter().position(|e| e == "press 9");
        let release = order.iter().rposition(|e| e == "release 9");
        assert!(
            press.is_some() && release.is_some() && press < release,
            "{order:?}"
        );
        assert!(
            !bed.state.keys_held.contains(9),
            "Escape was left recorded when it was already released"
        );
        assert!(!bed.state.dnd_escape_release);
        // and it is up in X, not only in the bridge's bookkeeping
        let map = bed.state.x.query_keymap().unwrap().reply().unwrap().keys;
        assert_eq!(map[1] & 0x02, 0, "X key 9 (Escape) is still down");
    }

    /// B3: the origin window going away outside a Wayland dispatch releases
    /// the X buttons at once (the poll can sleep a second before the next
    /// after_dispatch).
    #[test]
    fn an_origin_going_away_releases_the_buttons_without_a_dispatch() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag_with(&mut bed, true);
        bed.state.keys_held.take();
        assert!(bed.state.dnd.holds_buttons());
        assert_ne!(x_buttons(&bed) & 0x100, 0, "button 1 is down in X");
        bed.client.unmap_window(w).unwrap();
        bed.client.flush().unwrap();
        // wait for the X server to read it, still without a Wayland dispatch
        bed.state.x.sync().unwrap();
        // one X pass only: no Wayland dispatch, no after_dispatch
        while let Some((ev, seq)) = bed.state.x.poll_for_event_with_sequence().unwrap() {
            bed.state.x_event(ev, seq, &bed.qh);
        }
        bed.state.x.flush().unwrap();
        assert!(
            !bed.state.dnd.holds_buttons(),
            "the drag was cancelled on the X event"
        );
        assert!(bed.state.buttons_down.is_empty(), "the X buttons went up");
        assert_eq!(
            x_buttons(&bed) & 0x100,
            0,
            "button 1 is up in X (QueryPointer on the reverse pointer)"
        );
        assert!(
            !proxy_mapped(&bed) || bed.state.dnd.outbound_deadline().is_some(),
            "P is unmapped or has a deadline to be"
        );
        // the source was destroyed on the same pass
        let _ = source;
    }

    /// Delivers one `wl_pointer` event to the bridge (no dispatch end).
    fn feed_pointer(bed: &mut Bed, ev: wayland_client::protocol::wl_pointer::Event) {
        let pointer = bed.state.pointer.clone().expect("the bridge has a pointer");
        wayland_client::Dispatch::<wayland_client::protocol::wl_pointer::WlPointer, ()>::event(
            &mut bed.state,
            &pointer,
            ev,
            &(),
            &bed.wl,
            &bed.qh,
        );
    }

    /// DND-2 under mutter's implicit grab: while the button is held the
    /// pointer's focus stays on the surface it went down on
    /// (default_get_focus_surface, meta-wayland-seat.c:202), so an X drag
    /// leaving its window is motion outside that surface, never a
    /// `wl_pointer.leave`: that motion maps P (the probe starts).
    #[test]
    fn an_armed_x_drag_probes_when_the_motion_leaves_its_window() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        let surface = bed.state.windows[&w].surface.clone();
        feed_pointer(
            &mut bed,
            wayland_client::protocol::wl_pointer::Event::Enter {
                serial: 60,
                surface,
                surface_x: 100.0,
                surface_y: 100.0,
            },
        );
        bed.settle();
        arm_x_source(&mut bed, w, 77);
        assert!(bed.state.dnd.armed());
        // inside the window: still armed
        feed_pointer(
            &mut bed,
            wayland_client::protocol::wl_pointer::Event::Motion {
                time: 1,
                surface_x: 290.0,
                surface_y: 100.0,
            },
        );
        bed.settle();
        assert!(bed.state.dnd.armed());
        assert!(!proxy_mapped(&bed));
        // out of it, still on the origin's surface (the implicit grab)
        feed_pointer(
            &mut bed,
            wayland_client::protocol::wl_pointer::Event::Motion {
                time: 2,
                surface_x: 420.0,
                surface_y: 100.0,
            },
        );
        bed.settle();
        assert!(!bed.state.dnd.armed(), "the probe started");
        assert!(proxy_mapped(&bed), "P is mapped for the X source");
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// `XdndDrop` to `to` from the X source `source`.
    fn xdnd_drop(bed: &Bed, to: Window, source: Window) {
        let ev = ClientMessageEvent::new(32, to, bed.atom(b"XdndDrop"), [source, 0, 0, 0, 0]);
        bed.client
            .send_event(false, to, EventMask::NO_EVENT, ev)
            .unwrap();
        bed.client.flush().unwrap();
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
            0,
            "a pipe"
        );
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    /// The X source of an outbound drag: it owns `XdndSelection` on `owner`
    /// and answers conversions, whole or through INCR. Its log records each
    /// target it was asked for and each `XdndFinished` it received, in order.
    struct XSelServe {
        owner: Window,
        value: Vec<u8>,
        incr: bool,
        selection: u32,
        delete: u32,
        incr_atom: u32,
        finished: u32,
        pending: HashMap<(Window, u32), (String, usize)>,
        log: Vec<String>,
        completed: Vec<(String, Vec<u8>)>,
        messages: Vec<ClientMessageEvent>,
    }

    impl XSelServe {
        fn new(bed: &Bed, owner: Window, value: &[u8], incr: bool) -> XSelServe {
            XSelServe {
                owner,
                value: value.to_vec(),
                incr,
                selection: bed.atom(b"XdndSelection"),
                delete: bed.atom(b"DELETE"),
                incr_atom: bed.atom(b"INCR"),
                finished: bed.atom(b"XdndFinished"),
                pending: HashMap::new(),
                log: Vec::new(),
                completed: Vec::new(),
                messages: Vec::new(),
            }
        }

        fn notify(
            &self,
            c: &RustConnection,
            e: &x11rb::protocol::xproto::SelectionRequestEvent,
            property: u32,
        ) {
            let ev = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: e.time,
                requestor: e.requestor,
                selection: e.selection,
                target: e.target,
                property,
            };
            c.send_event(false, e.requestor, EventMask::NO_EVENT, ev)
                .unwrap();
        }

        /// Answers the source's requests and notes what it heard. Returns the
        /// number of requests answered.
        fn serve(&mut self, c: &RustConnection) -> usize {
            let mut n = 0;
            while let Ok(Some(ev)) = c.poll_for_event() {
                match ev {
                    x11rb::protocol::Event::SelectionRequest(e)
                        if e.selection == self.selection && e.owner == self.owner =>
                    {
                        let name = c.get_atom_name(e.target).unwrap().reply().unwrap().name;
                        let name = String::from_utf8_lossy(&name).into_owned();
                        self.log.push(name.clone());
                        n += 1;
                        let property = if e.property == x11rb::NONE {
                            e.target
                        } else {
                            e.property
                        };
                        if e.target == self.delete {
                            self.notify(c, &e, property);
                        } else if self.incr {
                            c.change_property32(
                                PropMode::REPLACE,
                                e.requestor,
                                property,
                                self.incr_atom,
                                &[self.value.len() as u32],
                            )
                            .unwrap();
                            c.change_window_attributes(
                                e.requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )
                            .unwrap();
                            self.pending.insert((e.requestor, property), (name, 0));
                            self.notify(c, &e, property);
                        } else {
                            c.change_property8(
                                PropMode::REPLACE,
                                e.requestor,
                                property,
                                e.target,
                                &self.value,
                            )
                            .unwrap();
                            self.completed.push((name, self.value.clone()));
                            self.notify(c, &e, property);
                        }
                    }
                    x11rb::protocol::Event::PropertyNotify(e)
                        if e.state == x11rb::protocol::xproto::Property::DELETE =>
                    {
                        let Some((_, offset)) = self.pending.get_mut(&(e.window, e.atom)) else {
                            continue;
                        };
                        let start = *offset;
                        let end = (start + 32 * 1024).min(self.value.len());
                        c.change_property8(
                            PropMode::REPLACE,
                            e.window,
                            e.atom,
                            self.selection,
                            &self.value[start..end],
                        )
                        .unwrap();
                        *offset = end;
                        if start >= self.value.len() {
                            let (name, _) = self.pending.remove(&(e.window, e.atom)).unwrap();
                            self.completed.push((name, self.value.clone()));
                        }
                    }
                    x11rb::protocol::Event::ClientMessage(e) if e.type_ == self.finished => {
                        self.log.push("XdndFinished".to_owned());
                        self.messages.push(e);
                    }
                    _ => {}
                }
            }
            c.flush().unwrap();
            n
        }
    }

    /// Settles while the X source answers conversions.
    fn settle_serving(bed: &mut Bed, serve: &mut XSelServe) {
        for _ in 0..12 {
            bed.turn();
            serve.serve(&bed.client);
            bed.queue.roundtrip(&mut bed.state).unwrap();
            serve.serve(&bed.client);
        }
    }

    /// Reads the target's end of a conversion's pipe until the bridge closes
    /// it, settling as it goes.
    fn read_transfer(bed: &mut Bed, serve: &mut XSelServe, fd: OwnedFd) -> Vec<u8> {
        let raw = fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        assert!(flags >= 0);
        assert!(unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0);
        let mut file = std::fs::File::from(fd);
        let mut out = Vec::new();
        let mut buf = [0u8; 64 * 1024];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match file.read(&mut buf) {
                Ok(0) => return out,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the conversion did not finish"
                    );
                    settle_serving(bed, serve);
                }
                Err(e) => panic!("reading a conversion: {e}"),
            }
        }
    }

    /// DND-2: P answers the X source's positions with what the Wayland
    /// target says, and a target/action change is sent unsolicited.
    #[test]
    fn the_proxy_mirrors_the_wayland_targets_status() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        xdnd_position(&bed, proxy, w);
        bed.settle();
        let messages = client_messages(&bed);
        let statuses = message_of(&messages, &bed, b"XdndStatus");
        assert_eq!(statuses.len(), 1, "{messages:?}");
        assert_eq!(statuses[0].data.as_data32()[0], proxy);
        assert_eq!(statuses[0].data.as_data32()[1] & 1, 0, "no target yet");

        bed.mutter.source_target(source, Some("text/uri-list"));
        bed.mutter.source_action(source, 1);
        bed.settle();
        let messages = client_messages(&bed);
        let statuses = message_of(&messages, &bed, b"XdndStatus");
        let last = statuses.last().expect("an unsolicited status");
        assert_eq!(last.data.as_data32()[0], proxy);
        assert_eq!(last.data.as_data32()[1] & 1, 1, "it accepts now");
        assert_eq!(last.data.as_data32()[1] & 2, 2, "positions wanted");
        assert_eq!(last.data.as_data32()[4], bed.atom(b"XdndActionCopy"));

        xdnd_position(&bed, proxy, w);
        bed.settle();
        let messages = client_messages(&bed);
        let statuses = message_of(&messages, &bed, b"XdndStatus");
        let last = statuses.last().expect("the position's answer");
        assert_eq!(last.data.as_data32()[1] & 1, 1);
        assert_eq!(last.data.as_data32()[4], bed.atom(b"XdndActionCopy"));
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// DND-2: a cancel destroys the source, releases the X buttons and ends
    /// the X source's drag through its own XdndLeave; P goes with it.
    #[test]
    fn a_cancelled_x_to_wayland_drag_ends_cleanly() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        bed.mutter.source_cancelled(source);
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.source_destroys, vec![source]);
        assert!(books.live_sources.is_empty());
        assert!(
            bed.state.buttons_down.is_empty(),
            "the X button is released"
        );
        assert!(!bed.state.dnd.holds_buttons());
        drop(books);
        let messages = client_messages(&bed);
        let statuses = message_of(&messages, &bed, b"XdndStatus");
        let last = statuses.last().expect("the refusal");
        assert_eq!(last.data.as_data32()[1] & 1, 0);

        xdnd_leave(&bed, proxy, w);
        bed.settle();
        assert!(!proxy_mapped(&bed), "P is unmapped");
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// DND-2: after one drag ends, the same X window's next drag starts a
    /// fresh source (never a request on the destroyed one).
    #[test]
    fn a_second_x_drag_after_the_first_ends_starts_a_fresh_source() {
        let mut bed = bed!(true, []);
        let (w, first) = started_x_drag(&mut bed);
        bed.mutter.source_cancelled(first);
        bed.settle();
        xdnd_leave(&bed, bed.state.dnd_proxy, w);
        bed.settle();
        assert!(!proxy_mapped(&bed));

        arm_x_source(&mut bed, w, 78);
        bed.state.dnd_origin_left();
        bed.settle();
        assert!(proxy_mapped(&bed));
        xdnd_enter(
            &bed,
            bed.state.dnd_proxy,
            w,
            5,
            &[b"text/uri-list", b"UTF8_STRING"],
        );
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.data_sources.len(), 2);
        assert_eq!(books.start_drags.len(), 2);
        let second = books.data_sources[1];
        // a fresh source: the first was destroyed (the compositor may give
        // the next object the same protocol id, so the destroy, not the id,
        // shows the difference), the second is live and drags
        assert_eq!(books.source_destroys, vec![first]);
        assert!(books.live_sources.contains(&second), "{:?}", books.errors);
        assert_eq!(books.start_drags[1].0, second);
        assert_eq!(books.start_drags[1].3, 78);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// DND-2: a drag that never leaves its shown window starts nothing; X
    /// keeps it inside the implicit grab.
    #[test]
    fn an_x_drag_inside_its_window_starts_nothing() {
        let mut bed = bed!(true, []);
        let w = aware_window(&bed, (20, 20, 300, 200), 5);
        bed.settle();
        arm_x_source(&mut bed, w, 79);
        bed.settle();
        assert!(bed.state.dnd.armed());
        let books = bed.mutter.books();
        assert!(books.data_sources.is_empty());
        assert!(books.start_drags.is_empty());
        assert!(!proxy_mapped(&bed));
        assert!(books.errors.is_empty());
    }

    /// D8: an X app's drop on a Wayland target delivers its data (the
    /// target's `send` streams XdndSelection), then XdndFinished(1, copy)
    /// ends it and the X source goes once.
    #[test]
    fn an_x_drags_data_reaches_a_wayland_target() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        let payload = b"file:///tmp/a.txt\r\n".to_vec();
        let mut serve = XSelServe::new(&bed, w, &payload, false);
        bed.mutter.source_target(source, Some("text/uri-list"));
        bed.mutter.source_action(source, 1);
        bed.mutter.source_drop_performed(source);
        settle_serving(&mut bed, &mut serve);
        xdnd_drop(&bed, proxy, w);
        settle_serving(&mut bed, &mut serve);

        let (r, wr) = pipe();
        bed.mutter
            .source_send(source, "text/uri-list", wr.as_raw_fd());
        drop(wr);
        assert_eq!(read_transfer(&mut bed, &mut serve, r), payload);

        bed.mutter.source_finished(source);
        settle_serving(&mut bed, &mut serve);
        let finished: Vec<_> = serve
            .messages
            .iter()
            .filter(|m| m.type_ == bed.atom(b"XdndFinished"))
            .collect();
        assert_eq!(finished.len(), 1, "{:?}", serve.log);
        let d = finished[0].data.as_data32();
        assert_eq!(d[0], proxy, "the window the drop was on");
        assert_eq!(d[1], 1);
        assert_eq!(d[2], bed.atom(b"XdndActionCopy"));
        let books = bed.mutter.books();
        assert_eq!(books.source_destroys, vec![source]);
        assert!(books.live_sources.is_empty(), "{:?}", books.errors);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
        drop(books);
        assert!(
            bed.state.buttons_down.is_empty(),
            "the X button is released"
        );
        assert!(!bed.state.dnd.holds_buttons());
    }

    /// D8: a 5 MiB value an X source serves through INCR arrives whole.
    #[test]
    fn an_x_drags_large_value_streams_through_incr() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        let value: Vec<u8> = (0..5 * 1024 * 1024)
            .map(|i| b'a' + (i % 26) as u8)
            .collect();
        let mut serve = XSelServe::new(&bed, w, &value, true);
        bed.mutter
            .source_target(source, Some("text/plain;charset=utf-8"));
        bed.mutter.source_action(source, 1);
        bed.mutter.source_drop_performed(source);
        settle_serving(&mut bed, &mut serve);
        xdnd_drop(&bed, proxy, w);
        settle_serving(&mut bed, &mut serve);

        let (r, wr) = pipe();
        bed.mutter
            .source_send(source, "text/plain;charset=utf-8", wr.as_raw_fd());
        drop(wr);
        let got = read_transfer(&mut bed, &mut serve, r);
        assert_eq!(got.len(), value.len());
        assert!(got == value, "the 5 MiB value must arrive byte for byte");
        assert!(
            serve.log.iter().any(|t| t == "UTF8_STRING"),
            "{:?}",
            serve.log
        );

        bed.mutter.source_finished(source);
        settle_serving(&mut bed, &mut serve);
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// D8: a move deletes the X source's data (a DELETE conversion) before
    /// XdndFinished(1, move).
    #[test]
    fn an_x_move_deletes_the_sources_data_before_finished() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        let payload = b"file:///tmp/a.txt\r\n".to_vec();
        let mut serve = XSelServe::new(&bed, w, &payload, false);
        bed.mutter.source_target(source, Some("text/uri-list"));
        bed.mutter.source_action(source, 2);
        bed.mutter.source_drop_performed(source);
        settle_serving(&mut bed, &mut serve);
        xdnd_drop(&bed, proxy, w);
        settle_serving(&mut bed, &mut serve);

        bed.mutter.source_finished(source);
        settle_serving(&mut bed, &mut serve);
        let delete = serve
            .log
            .iter()
            .position(|t| t == "DELETE")
            .unwrap_or_else(|| panic!("no DELETE: {:?}", serve.log));
        let finished = serve
            .log
            .iter()
            .position(|t| t == "XdndFinished")
            .unwrap_or_else(|| panic!("no XdndFinished: {:?}", serve.log));
        assert!(delete < finished, "DELETE must go first: {:?}", serve.log);
        let m = serve
            .messages
            .iter()
            .find(|m| m.type_ == bed.atom(b"XdndFinished"))
            .expect("XdndFinished");
        let d = m.data.as_data32();
        assert_eq!((d[0], d[1]), (proxy, 1));
        assert_eq!(d[2], bed.atom(b"XdndActionMove"));
        assert!(bed.mutter.books().errors.is_empty());
    }

    /// D8: a cancel after a send started ends its transfer (the fd closes),
    /// answers XdndFinished(0), releases the X button and leaves the way for
    /// the next drag.
    #[test]
    fn an_x_drag_cancelled_after_a_send_ends_cleanly() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        let payload = b"file:///tmp/a.txt\r\n".to_vec();
        let mut serve = XSelServe::new(&bed, w, &payload, false);
        bed.mutter.source_target(source, Some("text/uri-list"));
        bed.mutter.source_action(source, 1);
        bed.mutter.source_drop_performed(source);
        settle_serving(&mut bed, &mut serve);
        xdnd_drop(&bed, proxy, w);
        settle_serving(&mut bed, &mut serve);

        let (r, wr) = pipe();
        bed.mutter
            .source_send(source, "text/uri-list", wr.as_raw_fd());
        drop(wr);
        bed.settle();
        assert!(
            !bed.state.dnd_send_reads.is_empty(),
            "the conversion started"
        );
        bed.mutter.source_cancelled(source);
        assert_eq!(read_transfer(&mut bed, &mut serve, r), payload);
        settle_serving(&mut bed, &mut serve);

        let m = serve
            .messages
            .iter()
            .find(|m| m.type_ == bed.atom(b"XdndFinished"))
            .unwrap_or_else(|| panic!("no XdndFinished: {:?}", serve.log));
        assert_eq!(m.data.as_data32()[1], 0, "refused");
        assert!(bed.state.buttons_down.is_empty());
        assert!(!bed.state.dnd.holds_buttons());
        let books = bed.mutter.books();
        assert_eq!(books.source_destroys, vec![source]);
        assert!(books.errors.is_empty(), "{:?}", books.errors);
        drop(books);

        xdnd_leave(&bed, proxy, w);
        bed.settle();
        arm_x_source(&mut bed, w, 78);
        bed.state.dnd_origin_left();
        bed.settle();
        xdnd_enter(
            &bed,
            bed.state.dnd_proxy,
            w,
            5,
            &[b"text/uri-list", b"UTF8_STRING"],
        );
        bed.settle();
        let books = bed.mutter.books();
        assert_eq!(books.data_sources.len(), 2);
        assert_eq!(books.start_drags.len(), 2);
        assert!(books.live_sources.contains(&books.data_sources[1]));
        assert!(books.errors.is_empty(), "{:?}", books.errors);
    }

    /// The descriptors in `/proc/self/fd` that point at `pipe`.
    fn pipe_fds(pipe: &std::path::Path) -> Vec<u32> {
        let mut v = Vec::new();
        for e in std::fs::read_dir("/proc/self/fd").unwrap() {
            let e = e.unwrap();
            if std::fs::read_link(e.path()).ok().as_deref() == Some(pipe) {
                v.push(e.file_name().to_string_lossy().parse().unwrap());
            }
        }
        v
    }

    /// D8: a drag's conversions leave none of its descriptors behind.
    #[test]
    fn an_x_to_wayland_drag_leaks_no_fd() {
        let mut bed = bed!(true, []);
        let (w, source) = started_x_drag(&mut bed);
        let proxy = bed.state.dnd_proxy;
        let payload = b"file:///tmp/a.txt\r\n".to_vec();
        let mut serve = XSelServe::new(&bed, w, &payload, false);
        bed.mutter.source_target(source, Some("text/uri-list"));
        bed.mutter.source_action(source, 1);
        bed.mutter.source_drop_performed(source);
        settle_serving(&mut bed, &mut serve);
        xdnd_drop(&bed, proxy, w);
        settle_serving(&mut bed, &mut serve);
        let (r, wr) = pipe();
        let name = std::fs::read_link(format!("/proc/self/fd/{}", r.as_raw_fd())).unwrap();
        let mut fds = pipe_fds(&name);
        fds.sort_unstable();
        let mut want = vec![r.as_raw_fd() as u32, wr.as_raw_fd() as u32];
        want.sort_unstable();
        assert_eq!(fds, want);
        // Keep one descriptor on this pipe until after the check: otherwise
        // the kernel could reuse the pipe's inode for another test's pipe and
        // /proc/self/fd would attribute that test's descriptors to this drag.
        let keeper = r.try_clone().unwrap();
        let keeper_fd = keeper.as_raw_fd() as u32;
        bed.mutter
            .source_send(source, "text/uri-list", wr.as_raw_fd());
        drop(wr);
        assert_eq!(read_transfer(&mut bed, &mut serve, r), payload);
        bed.mutter.source_finished(source);
        settle_serving(&mut bed, &mut serve);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let mut left = pipe_fds(&name);
            left.retain(|fd| *fd != keeper_fd);
            if left.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the drag's fds {left:?} are still open"
            );
            // The close can be queued behind more X or Wayland work.
            settle_serving(&mut bed, &mut serve);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        drop(serve);
        drop(keeper);
    }

    #[test]
    fn wl_pointer_side_buttons_reach_the_x_client() {
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let pointer = bed
            .state
            .pointer
            .as_ref()
            .expect("the bridge has a pointer")
            .id()
            .protocol_id();
        let mut enter = 900u32.to_ne_bytes().to_vec();
        enter.extend_from_slice(&surface.to_ne_bytes());
        enter.extend_from_slice(&(100i32 << 8).to_ne_bytes());
        enter.extend_from_slice(&(75i32 << 8).to_ne_bytes());
        bed.mutter.send_event(pointer, 0, &enter);
        bed.settle();
        assert_eq!(bed.state.pointer_on, Some(w));

        // 8-10 are XTest's on the stock pointer; 11 and 12 take the core
        // event fallback (the pointer reports 10, as Xwayland's own does;
        // there 11 and 12 are real events).
        for (code, detail) in [
            (0x113u32, 8u8),
            (0x114, 9),
            (0x115, 10),
            (0x116, 11),
            (0x117, 12),
        ] {
            let mut press = 1000u32.to_ne_bytes().to_vec();
            press.extend_from_slice(&0u32.to_ne_bytes());
            press.extend_from_slice(&code.to_ne_bytes());
            press.extend_from_slice(&1u32.to_ne_bytes()); // wl_pointer.button_state.pressed
            bed.mutter.send_event(pointer, 3, &press);
            bed.settle();
            let ev = wait_for_event(
                &bed.client,
                1000,
                |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == detail),
            )
            .unwrap_or_else(|| panic!("button {code:#x} was not delivered as X button {detail}"));
            assert!(
                matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.event == w && e.detail == detail),
                "{ev:?}"
            );
            let mut release = 1001u32.to_ne_bytes().to_vec();
            release.extend_from_slice(&0u32.to_ne_bytes());
            release.extend_from_slice(&code.to_ne_bytes());
            release.extend_from_slice(&0u32.to_ne_bytes());
            bed.mutter.send_event(pointer, 3, &release);
            bed.settle();
        }
    }

    #[test]
    fn a_button_above_the_pointer_count_reaches_the_x_client() {
        // Xvfb's XTest pointer has 10 buttons and refuses button 11; the
        // bridge delivers BTN_BACK to the client under the pointer as a core
        // event, so a >10 button reaches a core client, as Xwayland's own
        // pointer delivers it there (as a real event).
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let pointer = bed
            .state
            .pointer
            .as_ref()
            .expect("the bridge has a pointer")
            .id()
            .protocol_id();
        let mut enter = 900u32.to_ne_bytes().to_vec();
        enter.extend_from_slice(&surface.to_ne_bytes());
        enter.extend_from_slice(&(100i32 << 8).to_ne_bytes());
        enter.extend_from_slice(&(75i32 << 8).to_ne_bytes());
        bed.mutter.send_event(pointer, 0, &enter);
        bed.settle();
        assert_eq!(bed.state.pointer_on, Some(w));
        assert_eq!(bed.state.devs.buttons, 10);

        let mut press = 1000u32.to_ne_bytes().to_vec();
        press.extend_from_slice(&0u32.to_ne_bytes());
        press.extend_from_slice(&0x116u32.to_ne_bytes()); // BTN_BACK
        press.extend_from_slice(&1u32.to_ne_bytes()); // pressed
        bed.mutter.send_event(pointer, 3, &press);
        bed.settle();
        let ev = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 11),
        )
        .expect("BTN_BACK was not delivered as X button 11");
        assert!(
            matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.event == w && e.detail == 11),
            "{ev:?}"
        );

        let mut release = 1001u32.to_ne_bytes().to_vec();
        release.extend_from_slice(&0u32.to_ne_bytes());
        release.extend_from_slice(&0x116u32.to_ne_bytes());
        release.extend_from_slice(&0u32.to_ne_bytes());
        bed.mutter.send_event(pointer, 3, &release);
        bed.settle();
        assert!(bed.state.buttons_down.is_empty());
    }

    #[test]
    fn a_synthetic_button_propagates_like_xwayland() {
        // R delivers a >10 button to a core client through X's propagation:
        // the mask-less child under the pointer does not get it, the parent
        // that selected ButtonPress does, with child=<the child> and
        // parent-relative coordinates. The bridge's synthetic fallback must
        // do the same for a core client; it goes through SendEvent
        // (send_event=1, where R's is a real event).
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                80,
                60,
                100,
                80,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let pointer = bed
            .state
            .pointer
            .as_ref()
            .expect("the bridge has a pointer")
            .id()
            .protocol_id();
        let mut enter = 900u32.to_ne_bytes().to_vec();
        enter.extend_from_slice(&surface.to_ne_bytes());
        enter.extend_from_slice(&(100i32 << 8).to_ne_bytes());
        enter.extend_from_slice(&(75i32 << 8).to_ne_bytes());
        bed.mutter.send_event(pointer, 0, &enter);
        bed.settle();
        assert_eq!(bed.state.pointer_on, Some(w));

        let mut press = 1000u32.to_ne_bytes().to_vec();
        press.extend_from_slice(&0u32.to_ne_bytes());
        press.extend_from_slice(&0x116u32.to_ne_bytes()); // BTN_BACK
        press.extend_from_slice(&1u32.to_ne_bytes()); // pressed
        bed.mutter.send_event(pointer, 3, &press);
        bed.settle();
        let ev = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 11),
        )
        .expect("BTN_BACK was not delivered as X button 11");
        assert!(
            matches!(ev, x11rb::protocol::Event::ButtonPress(e)
                if e.event == w
                    && e.child == child
                    && e.detail == 11
                    && e.event_x == 100
                    && e.event_y == 75
                    && e.root_x == 110
                    && e.root_y == 85
                    && e.response_type & 0x80 != 0),
            "{ev:?}"
        );

        let mut release = 1001u32.to_ne_bytes().to_vec();
        release.extend_from_slice(&0u32.to_ne_bytes());
        release.extend_from_slice(&0x116u32.to_ne_bytes());
        release.extend_from_slice(&0u32.to_ne_bytes());
        bed.mutter.send_event(pointer, 3, &release);
        bed.settle();
    }
    #[test]
    fn a_synthetic_button_pins_its_release_to_the_press_window() {
        // X's implicit grab: button 11's press goes to the child that selects
        // ButtonPress; after the pointer moves to another child that selects
        // it too, the release still goes back to the first one, translated
        // there, as Xwayland's own pointer does for a core client. Without
        // the pinning it would follow normal propagation to the second child.
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        let child = |x: i16, y: i16| {
            let c = bed.client.generate_id().unwrap();
            bed.client
                .create_window(
                    0,
                    c,
                    w,
                    x,
                    y,
                    60,
                    40,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new(),
                )
                .unwrap();
            bed.client
                .change_window_attributes(
                    c,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
                )
                .unwrap();
            bed.client.map_window(c).unwrap();
            c
        };
        let a = child(10, 10);
        let _b = child(80, 60);
        bed.settle();

        // root (40, 35): inside a at (20, 20) .. (80, 60)
        bed.state.motion(w, 30.0, 25.0, None);
        bed.settle();
        bed.state.button(0x116, true);
        let press = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 11),
        )
        .expect("BTN_BACK was not delivered");
        assert!(
            matches!(press, x11rb::protocol::Event::ButtonPress(e)
                if e.event == a && e.child == x11rb::NONE
                    && e.event_x == 20 && e.event_y == 15),
            "{press:?}"
        );

        // root (110, 85): inside b at (90, 70) .. (150, 110)
        bed.state.motion(w, 100.0, 75.0, None);
        bed.settle();
        bed.state.button(0x116, false);
        let release = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonRelease(e) if e.detail == 11),
        )
        .expect("the release was not delivered");
        assert!(
            matches!(release, x11rb::protocol::Event::ButtonRelease(e)
                if e.event == a && e.child == x11rb::NONE
                    && e.event_x == 90 && e.event_y == 65),
            "{release:?}"
        );
        assert!(bed.state.synthetic_press.is_empty());
    }

    #[test]
    fn a_do_not_propagate_mask_stops_a_synthetic_button() {
        // X stops a press at a window whose do_not_propagate_mask selects it,
        // even when an ancestor selects ButtonPress: no window gets it. The
        // synthetic fallback must stop there too.
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                10,
                10,
                60,
                40,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client
            .change_window_attributes(
                child,
                &ChangeWindowAttributesAux::new().do_not_propogate_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        // root (40, 35): inside the child at (20, 15)
        bed.state.motion(w, 30.0, 25.0, None);
        bed.settle();
        bed.state.button(0x116, true); // BTN_BACK -> 11, synthetic
        bed.settle();
        assert!(
            wait_for_event(&bed.client, 300, |ev| matches!(
                ev,
                x11rb::protocol::Event::ButtonPress(_)
            ))
            .is_none(),
            "do_not_propagate should have stopped the press"
        );
        assert!(bed.state.synthetic_press.is_empty());
    }

    #[test]
    fn a_synthetic_button_matches_the_servers_own_delivery() {
        // BTN_FORWARD (X 10) goes through XTest; BTN_BACK (X 11) takes the
        // synthetic fallback. At the same point over a mask-less child whose
        // parent selects ButtonPress both must reach the parent with the same
        // child and coordinates; only detail and the send_event bit differ.
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
            )
            .unwrap();
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                10,
                10,
                60,
                40,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        // root (40, 35): inside the child at (20, 15)
        bed.state.motion(w, 30.0, 25.0, None);
        bed.settle();
        bed.state.button(0x115, true); // BTN_FORWARD -> 10, real XTest
        let real = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 10),
        )
        .expect("BTN_FORWARD was not delivered");
        bed.state.button(0x115, false);
        bed.settle();
        bed.state.button(0x116, true); // BTN_BACK -> 11, synthetic
        let synthetic = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 11),
        )
        .expect("BTN_BACK was not delivered");
        let common = |ev: &x11rb::protocol::Event| match ev {
            x11rb::protocol::Event::ButtonPress(e) => (
                e.event, e.child, e.event_x, e.event_y, e.root_x, e.root_y, e.state,
            ),
            _ => panic!("not a ButtonPress"),
        };
        let send_event = |ev: &x11rb::protocol::Event| match ev {
            x11rb::protocol::Event::ButtonPress(e) => e.response_type & 0x80,
            _ => panic!("not a ButtonPress"),
        };
        assert_eq!(
            common(&real),
            common(&synthetic),
            "real {real:?} synthetic {synthetic:?}"
        );
        assert_ne!(
            send_event(&real),
            send_event(&synthetic),
            "send_event differs"
        );
    }

    #[test]
    fn releasing_a_held_synthetic_button_sends_no_bad_value() {
        // A held 11+ was never pressed through XTest; a release request for it
        // would only produce BadValue. release_buttons must skip it and still
        // clear the synthetic pin.
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.state.motion(w, 100.0, 75.0, None);
        bed.settle();
        bed.state.button(0x116, true); // BTN_BACK -> 11, synthetic
        bed.settle();
        assert!(bed.state.synthetic_press.contains_key(&11));
        bed.state.release_buttons();
        bed.settle();
        assert!(bed.state.synthetic_press.is_empty());
        assert!(bed.state.x_errors.is_empty(), "{:?}", bed.state.x_errors);
    }

    #[test]
    fn a_synthetic_release_without_a_pin_propagates() {
        // Nothing selected the press (only ButtonRelease on the parent), so
        // there is no pin; the release must still follow X's propagation and
        // reach the parent, as a real release without an implicit grab does.
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_RELEASE),
            )
            .unwrap();
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                10,
                10,
                60,
                40,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        // root (40, 35): inside the child at (20, 15)
        bed.state.motion(w, 30.0, 25.0, None);
        bed.settle();
        bed.state.button(0x116, true); // BTN_BACK -> 11; nothing selects press
        bed.settle();
        assert!(bed.state.synthetic_press.is_empty());
        bed.state.button(0x116, false);
        let release = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonRelease(e) if e.detail == 11),
        )
        .expect("the release without a pin was not delivered");
        assert!(
            matches!(release, x11rb::protocol::Event::ButtonRelease(e)
                if e.event == w && e.child == child
                    && e.event_x == 30 && e.event_y == 25),
            "{release:?}"
        );
    }

    #[test]
    fn a_synthetic_button_uses_the_servers_clock() {
        // XTest's own event carries the server's time; the synthetic fallback
        // must carry a time from the same clock, never 0 (CURRENT_TIME).
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
            )
            .unwrap();
        bed.state.motion(w, 100.0, 75.0, None);
        bed.settle();
        bed.state.button(0x115, true); // BTN_FORWARD -> 10, real XTest
        let real = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 10),
        )
        .expect("BTN_FORWARD was not delivered");
        let t10 = match real {
            x11rb::protocol::Event::ButtonPress(e) => e.time,
            _ => unreachable!(),
        };
        bed.state.button(0x115, false);
        bed.settle();
        bed.state.button(0x116, true); // BTN_BACK -> 11, synthetic
        let synthetic = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 11),
        )
        .expect("BTN_BACK was not delivered");
        let t11 = match synthetic {
            x11rb::protocol::Event::ButtonPress(e) => e.time,
            _ => unreachable!(),
        };
        assert_ne!(t10, 0, "the server's own event time is 0");
        assert!(
            t10 <= t11 && t11 <= t10.wrapping_add(1000),
            "real {t10} synthetic {t11}"
        );
    }

    #[test]
    fn a_synthetic_stamp_lies_between_two_server_times() {
        // The engine's own times, two PropertyNotify stamps, bracket the
        // stamp the bridge reads for a synthetic button on its clock. With
        // the wrong clock (COARSE where the server reads CLOCK_MONOTONIC, or
        // the other way round) the stamp is off by up to a jiffy: certain to
        // show here only on a kernel with HZ < 1000 (on an HZ=1000 host,
        // CLOCK_MONOTONIC on Xvfb failed this in 19 of 20 runs);
        // the_event_clock_is_the_servers_choice is the check that always
        // fails.
        let bed = bed!(true, []);
        let w = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                w,
                bed.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap();
        let stamp = |value: &[u8]| -> u32 {
            bed.client
                .change_property8(
                    PropMode::REPLACE,
                    w,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    value,
                )
                .unwrap();
            bed.client.flush().unwrap();
            match wait_for_event(
                &bed.client,
                1000,
                |ev| matches!(ev, x11rb::protocol::Event::PropertyNotify(e) if e.window == w),
            ) {
                Some(x11rb::protocol::Event::PropertyNotify(e)) => e.time,
                ev => panic!("no PropertyNotify: {ev:?}"),
            }
        };
        let t_a = stamp(b"a");
        let s = crate::xvfb::reverse::server_time_ms(bed.state.event_clock);
        let t_b = stamp(b"b");
        assert!(
            s.wrapping_sub(t_a) <= 1000 && t_b.wrapping_sub(s) <= 1000,
            "server {t_a} .. {t_b}, bridge {s}"
        );
    }

    #[test]
    fn a_pinned_release_on_an_unmapped_window_propagates() {
        // X ends the implicit grab when its window is unmapped, and the
        // release then propagates from the pointer's window: here to the
        // toplevel that selects ButtonRelease, not to the gone child.
        let mut bed = bed!(true, []);
        let w = bed.window((10, 10, 200, 150), false, &[]);
        bed.settle();
        bed.client
            .change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_RELEASE),
            )
            .unwrap();
        let a = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                a,
                w,
                10,
                10,
                60,
                40,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
            )
            .unwrap();
        bed.client.map_window(a).unwrap();
        bed.settle();
        // root (40, 35): inside a at (20, 20) .. (80, 60)
        bed.state.motion(w, 30.0, 25.0, None);
        bed.settle();
        bed.state.button(0x116, true); // BTN_BACK -> 11, synthetic
        let press = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonPress(e) if e.detail == 11),
        )
        .expect("BTN_BACK was not delivered");
        assert!(
            matches!(press, x11rb::protocol::Event::ButtonPress(e) if e.event == a),
            "{press:?}"
        );
        bed.client.unmap_window(a).unwrap();
        bed.client.get_input_focus().unwrap().reply().unwrap();
        bed.state.button(0x116, false);
        let release = wait_for_event(
            &bed.client,
            1000,
            |ev| matches!(ev, x11rb::protocol::Event::ButtonRelease(e) if e.detail == 11),
        )
        .expect("the release was not delivered");
        assert!(
            matches!(release, x11rb::protocol::Event::ButtonRelease(e)
                if e.event == w && e.child == x11rb::NONE
                    && e.event_x == 30 && e.event_y == 25),
            "{release:?}"
        );
        assert!(bed.state.synthetic_press.is_empty());
    }

    #[test]
    fn an_unknown_button_code_is_logged_once() {
        // A code with no X button number (below BTN_LEFT, or past 255) is
        // no mouse button: one line per code, however often it arrives.
        let mut bed = bed!(true, []);
        let ((), lines) = crate::logcap::capture(|| {
            bed.state.button(0x100, true);
            bed.state.button(0x100, true);
            bed.state.button(0x20b, true);
        });
        let unknown = |code: &str| {
            lines
                .iter()
                .filter(|(_, l)| l.contains("has no X button") && l.contains(code))
                .count()
        };
        assert_eq!(unknown("0x100"), 1);
        assert_eq!(unknown("0x20b"), 1);
    }

    // ---- P2: mutter's check-alive ping and the shell's "not responding" dialog ----

    #[cfg(feature = "gnome")]
    fn set_protocols(bed: &Bed, w: Window, ping: bool) {
        let mut p = vec![bed.atom(b"WM_DELETE_WINDOW")];
        if ping {
            p.push(bed.atom(b"_NET_WM_PING"));
        }
        bed.client
            .change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"WM_PROTOCOLS"),
                AtomEnum::ATOM,
                &p,
            )
            .unwrap();
        bed.client.sync().unwrap();
    }

    /// The next ClientMessage `bed.client`'s windows got (the pings and
    /// deletes the bridge sends), within `ms`.
    #[cfg(feature = "gnome")]
    fn next_client_message(bed: &Bed, ms: i32) -> Option<ClientMessageEvent> {
        next_client_message_on(&bed.client, bed, ms)
    }

    #[cfg(feature = "gnome")]
    fn next_client_message_on(
        c: &RustConnection,
        bed: &Bed,
        ms: i32,
    ) -> Option<ClientMessageEvent> {
        bed.state.x.flush().unwrap();
        wait_for_event(c, ms, |ev| {
            matches!(ev, x11rb::protocol::Event::ClientMessage(_))
        })
        .map(|ev| match ev {
            x11rb::protocol::Event::ClientMessage(e) => e,
            _ => unreachable!(),
        })
    }

    /// The extension with `not-responding`, the fake clock, and `ms` as
    /// `check-alive-timeout`.
    #[cfg(feature = "gnome")]
    fn ping_bed(bed: &mut Bed, ms: u32) {
        set_sync_scale(bed, 1);
        sync_features(bed, &["move-resize", "not-responding"]);
        use_fake_clock(bed);
        bed.state.check_alive_ms = ms;
    }

    /// A shown toplevel whose WM_PROTOCOLS lists `_NET_WM_PING`.
    #[cfg(feature = "gnome")]
    fn pinged_window(bed: &mut Bed) -> Window {
        let w = bed.window((10, 10, 100, 80), false, &[]);
        bed.settle();
        set_protocols(bed, w, true);
        bed.settle();
        w
    }

    /// The client's pong, as GTK sends it: on the root, WM_PROTOCOLS,
    /// `[_NET_WM_PING, serial, ...]`.
    #[cfg(feature = "gnome")]
    fn pong(bed: &mut Bed, serial: u32) {
        let ping = bed.atom(b"_NET_WM_PING");
        send_client_message(bed, bed.root, b"WM_PROTOCOLS", [ping, serial, 0, 0, 0]);
        bed.settle();
    }

    #[cfg(feature = "gnome")]
    fn fixed(v: f64) -> [u8; 4] {
        ((v * 256.0).round() as i32).to_ne_bytes()
    }

    #[cfg(feature = "gnome")]
    fn wl_pointer_id(bed: &Bed) -> u32 {
        bed.state
            .pointer
            .as_ref()
            .expect("the bridge has a wl_pointer")
            .id()
            .protocol_id()
    }

    /// mutter's `wl_pointer.enter` on `w`'s content surface at `(sx, sy)`.
    #[cfg(feature = "gnome")]
    fn wl_enter(bed: &mut Bed, w: Window, serial: u32, (sx, sy): (f64, f64)) {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let mut a = serial.to_ne_bytes().to_vec();
        a.extend_from_slice(&surface.to_ne_bytes());
        a.extend_from_slice(&fixed(sx));
        a.extend_from_slice(&fixed(sy));
        bed.mutter.send_event(wl_pointer_id(bed), 0, &a);
        bed.settle();
    }

    #[cfg(feature = "gnome")]
    fn wl_leave(bed: &mut Bed, w: Window, serial: u32) {
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let mut a = serial.to_ne_bytes().to_vec();
        a.extend_from_slice(&surface.to_ne_bytes());
        bed.mutter.send_event(wl_pointer_id(bed), 1, &a);
        bed.settle();
    }

    /// `wl_pointer.motion`s in one write (a write per event would fill the
    /// socket's buffer with their overhead before the bridge reads any), then
    /// worked.
    #[cfg(feature = "gnome")]
    fn wl_motions(bed: &mut Bed, motions: impl IntoIterator<Item = (u32, (f64, f64))>) {
        let p = wl_pointer_id(bed);
        let mut out = Vec::new();
        for (time, (sx, sy)) in motions {
            let mut a = time.to_ne_bytes().to_vec();
            a.extend_from_slice(&fixed(sx));
            a.extend_from_slice(&fixed(sy));
            out.extend(message(p, 2, &a));
        }
        bed.mutter.send(&out);
        bed.settle();
    }

    #[cfg(feature = "gnome")]
    fn wl_motion(bed: &mut Bed, time: u32, at: (f64, f64)) {
        wl_motions(bed, [(time, at)]);
    }

    /// `wl_pointer.button` BTN_LEFT.
    #[cfg(feature = "gnome")]
    fn wl_button(bed: &mut Bed, serial: u32, time: u32, pressed: bool) {
        let mut a = serial.to_ne_bytes().to_vec();
        a.extend_from_slice(&time.to_ne_bytes());
        a.extend_from_slice(&0x110u32.to_ne_bytes());
        a.extend_from_slice(&u32::from(pressed).to_ne_bytes());
        bed.mutter.send_event(wl_pointer_id(bed), 3, &a);
        bed.settle();
    }

    /// One wheel notch down (`wl_pointer.axis_source` wheel,
    /// `axis_discrete`, `axis`, `frame`).
    #[cfg(feature = "gnome")]
    fn wl_wheel(bed: &mut Bed, time: u32) {
        let p = wl_pointer_id(bed);
        bed.mutter.send_event(p, 6, &0u32.to_ne_bytes());
        let mut d = 0u32.to_ne_bytes().to_vec();
        d.extend_from_slice(&1i32.to_ne_bytes());
        bed.mutter.send_event(p, 8, &d);
        let mut a = time.to_ne_bytes().to_vec();
        a.extend_from_slice(&0u32.to_ne_bytes());
        a.extend_from_slice(&fixed(10.0));
        bed.mutter.send_event(p, 4, &a);
        bed.mutter.send_event(p, 5, &[]);
        bed.settle();
    }

    /// `wl_touch.down` (point 0) on `w`'s content surface, then its `up`.
    #[cfg(feature = "gnome")]
    fn wl_touch_tap(bed: &mut Bed, w: Window, serial: u32, time: u32, (x, y): (f64, f64)) {
        let touch = bed
            .state
            .touch
            .as_ref()
            .expect("the bridge has a wl_touch")
            .id()
            .protocol_id();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let mut a = serial.to_ne_bytes().to_vec();
        a.extend_from_slice(&time.to_ne_bytes());
        a.extend_from_slice(&surface.to_ne_bytes());
        a.extend_from_slice(&0i32.to_ne_bytes());
        a.extend_from_slice(&fixed(x));
        a.extend_from_slice(&fixed(y));
        bed.mutter.send_event(touch, 0, &a);
        let mut u = (serial + 1).to_ne_bytes().to_vec();
        u.extend_from_slice(&(time + 30).to_ne_bytes());
        u.extend_from_slice(&0i32.to_ne_bytes());
        bed.mutter.send_event(touch, 1, &u);
        bed.settle();
    }

    /// `wl_keyboard.key` (evdev `key`).
    #[cfg(feature = "gnome")]
    fn wl_key(bed: &mut Bed, serial: u32, time: u32, key: u32, pressed: bool) {
        let keyboard = bed
            .state
            .keyboard
            .as_ref()
            .expect("the bridge has a keyboard")
            .id()
            .protocol_id();
        let mut a = serial.to_ne_bytes().to_vec();
        a.extend_from_slice(&time.to_ne_bytes());
        a.extend_from_slice(&key.to_ne_bytes());
        a.extend_from_slice(&u32::from(pressed).to_ne_bytes());
        bed.mutter.send_event(keyboard, 3, &a);
        bed.settle();
    }

    /// A second X connection watching `w` for the input the bridge injects
    /// (the window's own client selects nothing, so ButtonPress is free).
    #[cfg(feature = "gnome")]
    fn input_watch(bed: &Bed, w: Window) -> RustConnection {
        let c = bed._xvfb.connect();
        c.change_window_attributes(
            w,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(
                EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS | EventMask::KEY_PRESS,
            ),
        )
        .unwrap();
        c.sync().unwrap();
        c
    }

    /// The input `watch` got (motion, press, key), until none comes for `ms`.
    #[cfg(feature = "gnome")]
    fn input_seen(bed: &Bed, watch: &RustConnection, ms: i32) -> Vec<&'static str> {
        use x11rb::protocol::Event as X;
        bed.state.x.flush().unwrap();
        let mut seen = Vec::new();
        while let Some(ev) = wait_for_event(watch, ms, |ev| {
            matches!(ev, X::MotionNotify(_) | X::ButtonPress(_) | X::KeyPress(_))
        }) {
            seen.push(match ev {
                X::MotionNotify(_) => "motion",
                X::ButtonPress(_) => "press",
                _ => "key",
            });
        }
        seen
    }

    /// A window of a new X client whose resource base is far above the bases
    /// other tests publish process-wide (the reverse, agent and tray
    /// connections' bases are statics, and every test's server numbers its
    /// clients from the same slots): fillers hold the lower slots.
    #[cfg(feature = "gnome")]
    fn far_window(
        bed: &Bed,
        rect: (i16, i16, u16, u16),
    ) -> (Vec<RustConnection>, RustConnection, Window) {
        let fillers: Vec<RustConnection> = (0..8).map(|_| bed._xvfb.connect()).collect();
        let (c, w) = other_window(bed, rect);
        assert!(
            c.setup().resource_id_base >= 0x100_0000,
            "{:#x}",
            c.setup().resource_id_base
        );
        (fillers, c, w)
    }

    /// Whether the X server closed `c` (XKillClient).
    #[cfg(feature = "gnome")]
    fn disconnected(c: &RustConnection) -> bool {
        match c.get_input_focus() {
            Err(_) => true,
            Ok(cookie) => cookie.reply().is_err(),
        }
    }

    /// The SetAlive requests the bridge told the extension, in order.
    #[cfg(feature = "gnome")]
    fn set_alive_sent(bed: &Bed) -> Vec<(Window, bool)> {
        use crate::xvfb::winsync::Request;
        bed.state
            .sync
            .as_ref()
            .unwrap()
            .sent
            .iter()
            .filter_map(|r| match r {
                Request::SetAlive { xid, alive } => Some((*xid, *alive)),
                _ => None,
            })
            .collect()
    }

    /// The pointer on `w` (enter, then a motion that pings it) and the
    /// timeout: not alive, the dialog shown.
    #[cfg(feature = "gnome")]
    fn hung_with_dialog(bed: &mut Bed, w: Window, timeout: u64) {
        wl_enter(bed, w, 900, (20.0, 20.0));
        wl_motion(bed, 1000, (21.0, 20.0));
        assert_eq!(bed.state.windows[&w].ping.pending, Some(1000));
        advance(timeout);
        bed.state.ping_tick();
        let p = &bed.state.windows[&w].ping;
        assert!(!p.alive && p.dialog, "the timeout shows the dialog");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn motion_through_wl_pointer_pings_only_a_window_that_lists_net_wm_ping_with_mutters_bytes() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let plain = bed.window((10, 10, 100, 80), false, &[]);
        bed.settle();
        set_protocols(&bed, plain, false);
        let pinged = bed.window((200, 10, 100, 80), false, &[]);
        bed.settle();
        set_protocols(&bed, pinged, true);
        bed.settle();
        wl_enter(&mut bed, plain, 900, (20.0, 20.0));
        wl_motion(&mut bed, 111, (21.0, 20.0));
        assert!(
            next_client_message(&bed, 100).is_none(),
            "no _NET_WM_PING: not pinged"
        );
        assert!(bed.state.windows[&plain].ping.pending.is_none());
        wl_leave(&mut bed, plain, 901);

        wl_enter(&mut bed, pinged, 902, (20.0, 20.0));
        wl_motion(&mut bed, 222, (21.0, 20.0));
        let ev = next_client_message(&bed, 1000).expect("the ping reaches the window");
        let a = &bed.state.atoms;
        assert_eq!(ev.window, pinged, "a ClientMessage to the window itself");
        assert_eq!(ev.type_, a.wm_protocols);
        assert_eq!(ev.format, 32);
        assert_eq!(
            ev.data.as_data32(),
            [a.net_wm_ping, 222, 0, 0, 0],
            "mutter's bytes, the serial the motion's time"
        );
        // one pending ping at most: a second motion sends nothing, and counts
        wl_motion(&mut bed, 223, (22.0, 20.0));
        assert!(next_client_message(&bed, 100).is_none());
        let p = &bed.state.windows[&pinged].ping;
        assert_eq!((p.pending, p.motions), (Some(222), 2));
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pong_is_matched_by_serial_and_a_late_one_is_ignored() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 500, (21.0, 20.0));
        assert_eq!(bed.state.windows[&w].ping.pending, Some(500));
        pong(&mut bed, 499);
        assert_eq!(
            bed.state.windows[&w].ping.pending,
            Some(500),
            "another serial does not answer it"
        );
        pong(&mut bed, 500);
        assert!(bed.state.windows[&w].ping.pending.is_none());
        assert!(bed.state.windows[&w].ping.alive);
        // a late pong after the timeout changes nothing
        wl_motion(&mut bed, 501, (22.0, 20.0));
        advance(1500);
        bed.state.ping_tick();
        assert!(!bed.state.windows[&w].ping.alive);
        assert!(bed.state.windows[&w].ping.dialog);
        pong(&mut bed, 501);
        assert!(!bed.state.windows[&w].ping.alive, "a late pong is ignored");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_timeout_shows_the_dialog_which_pings_from_its_show_and_a_wait_reshows_it_after_the_timeout()
     {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 600, (21.0, 20.0));
        let _ = next_client_message(&bed, 1000).expect("the motion's ping");
        advance(1499);
        bed.state.ping_tick();
        assert!(!bed.state.windows[&w].ping.dialog);
        advance(1);
        bed.state.ping_tick();
        let p = &bed.state.windows[&w].ping;
        assert!(!p.alive && p.dialog);
        assert_eq!(set_alive_sent(&bed), [(w, false)]);
        // the dialog pings 5000 ms after it appeared (no X round trip: the
        // serial is the server's clock)
        advance(4999);
        bed.state.ping_tick();
        assert!(next_client_message(&bed, 100).is_none());
        advance(1);
        bed.state.ping_tick();
        let again = next_client_message(&bed, 1000).expect("the dialog's ping");
        assert_eq!(again.data.as_data32()[0], bed.atom(b"_NET_WM_PING"));
        assert_ne!(again.data.as_data32()[1], 0);
        assert_eq!(bed.state.time_connections, 0);
        // WAIT: hidden now, shown again after check-alive-timeout
        bed.state.ping_response(w, 0);
        assert!(!bed.state.windows[&w].ping.dialog);
        // (the dialog's ping is still pending: it times out at its own
        // deadline, 1500 ms after it was sent, which is the re-show here)
        advance(1499);
        bed.state.ping_tick();
        assert!(!bed.state.windows[&w].ping.dialog);
        advance(1);
        bed.state.ping_tick();
        assert!(bed.state.windows[&w].ping.dialog);
        assert_eq!(set_alive_sent(&bed), [(w, false), (w, false)]);
        // the re-shown dialog's ping, answered: alive, hidden
        advance(5000);
        bed.state.ping_tick();
        let _ = next_client_message(&bed, 1000).expect("the re-shown dialog's ping");
        let serial = bed.state.windows[&w].ping.pending.expect("pending");
        pong(&mut bed, serial);
        let p = &bed.state.windows[&w].ping;
        assert!(p.alive && !p.dialog && p.reshow.is_none());
        assert_eq!(set_alive_sent(&bed).last(), Some(&(w, true)));
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_wait_with_no_ping_pending_reshows_after_the_timeout_and_keeps_an_armed_reshow() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        hung_with_dialog(&mut bed, w, 1500);
        advance(300);
        bed.state.ping_response(w, 0);
        assert_eq!(bed.state.windows[&w].ping.pending, None);
        advance(1499);
        bed.state.ping_tick();
        assert!(!bed.state.windows[&w].ping.dialog, "not before the timeout");
        advance(1);
        bed.state.ping_tick();
        assert!(bed.state.windows[&w].ping.dialog, "shown again");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn after_wait_motion_over_the_not_alive_window_pings_it_and_its_pong_enters_it_again() {
        // review item 1: mutter pings a window under the pointer whatever its
        // pointer focus, so a recovered app is alive again at the next motion
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        let watch = input_watch(&bed, w);
        hung_with_dialog(&mut bed, w, 1500);
        let _ = next_client_message(&bed, 1000).expect("the first motion's ping");
        // the shell's dialog covers the window (a leave); WAIT hides it and
        // mutter enters the bridge's surface again
        wl_leave(&mut bed, w, 903);
        bed.state.ping_response(w, 0);
        wl_enter(&mut bed, w, 904, (22.0, 20.0));
        assert!(
            bed.state.pointer_on.is_none(),
            "not alive: no pointer focus"
        );
        let _ = input_seen(&bed, &watch, 100);
        wl_motion(&mut bed, 1700, (23.0, 20.0));
        let ping = next_client_message(&bed, 1000).expect("motion pings the not-alive window");
        assert_eq!(
            ping.data.as_data32(),
            [bed.state.atoms.net_wm_ping, 1700, 0, 0, 0]
        );
        assert_eq!(
            input_seen(&bed, &watch, 150),
            Vec::<&str>::new(),
            "nothing reached it"
        );
        pong(&mut bed, 1700);
        let p = &bed.state.windows[&w].ping;
        assert!(
            p.alive && p.reshow.is_none(),
            "alive, the re-show cancelled"
        );
        assert_eq!(bed.state.pointer_on, Some(w), "entered again at the pong");
        let _ = input_seen(&bed, &watch, 100);
        wl_motion(&mut bed, 1800, (40.0, 30.0));
        assert_eq!(
            input_seen(&bed, &watch, 300),
            ["motion"],
            "the next motion is forwarded"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_press_without_motion_pings_with_its_time_and_is_not_counted_with_the_motions() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 1000, (21.0, 20.0));
        let _ = next_client_message(&bed, 1000).expect("the motion's ping");
        pong(&mut bed, 1000);
        wl_button(&mut bed, 905, 1500, true);
        let ping = next_client_message(&bed, 1000).expect("the press pings");
        assert_eq!(ping.data.as_data32()[1], 1500, "with the press's time");
        assert_eq!(bed.state.windows[&w].ping.motions, 0, "not a motion");
        wl_button(&mut bed, 906, 1530, false);
        assert!(
            next_client_message(&bed, 100).is_none(),
            "a release does not ping"
        );
        // and the press reached the X window (the ping did not take it)
        assert!(bed.state.buttons_down.is_empty());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_touch_begin_pings_with_its_time_as_a_press_does() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        wl_touch_tap(&mut bed, w, 960, 2500, (20.0, 20.0));
        let ping = next_client_message(&bed, 1000).expect("the touch begin pings");
        assert_eq!(
            ping.data.as_data32(),
            [bed.state.atoms.net_wm_ping, 2500, 0, 0, 0]
        );
        assert_eq!(bed.state.windows[&w].ping.motions, 0, "not a motion");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn net_active_window_pings_with_its_time_a_fresh_one_for_0_and_none_for_one_before_the_last_input()
     {
        // R measured: T pings with T, 0 with a roundtrip time
        // (meta_window_activate_full), T older than last_user_time not at all
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        bed.activate(w, 1, 4000);
        bed.settle();
        let ping = next_client_message(&bed, 1000).expect("the activation's ping");
        assert_eq!(ping.data.as_data32()[1], 4000);
        pong(&mut bed, 4000);
        bed.activate(w, 1, 0);
        bed.settle();
        let fresh = next_client_message(&bed, 1000).expect("0: a fresh time");
        let serial = fresh.data.as_data32()[1];
        assert_ne!(serial, 0);
        assert_eq!(
            bed.state.time_connections, 0,
            "the server's clock, no X round trip"
        );
        pong(&mut bed, serial);
        bed.state.last_input = Some(crate::xvfb::activation::Input {
            app: 0,
            c_ms: 5000,
            x_ms: 5000,
        });
        bed.activate(w, 1, 4999);
        bed.settle();
        assert!(
            next_client_message(&bed, 100).is_none(),
            "older than the last input: refused before the ping"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_override_redirect_toplevel_that_lists_net_wm_ping_is_never_pinged() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        // (the extension carries an override-redirect toplevel with these)
        sync_features(
            &mut bed,
            &["move-resize", "initial-position", "not-responding"],
        );
        let w = bed.window((10, 10, 100, 80), true, &[]);
        bed.settle();
        set_protocols(&bed, w, true);
        bed.settle();
        assert!(
            bed.state.windows[&w].or_toplevel,
            "shown as an override-redirect toplevel"
        );
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 1000, (21.0, 20.0));
        wl_button(&mut bed, 905, 1100, true);
        wl_button(&mut bed, 906, 1130, false);
        bed.activate(w, 1, 1200);
        bed.settle();
        assert!(next_client_message(&bed, 150).is_none(), "never pinged");
        assert!(bed.state.windows[&w].ping.pending.is_none());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_401st_motion_counting_the_pinging_one_drops_the_pointer_and_the_dialog_waits_for_the_timeout()
     {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 5000);
        let w = pinged_window(&mut bed);
        let watch = input_watch(&bed, w);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motions(
            &mut bed,
            (0..400u32).map(|i| (1000 + i, (10.0 + f64::from(i % 50), 20.0))),
        );
        let p = &bed.state.windows[&w].ping;
        assert_eq!((p.pending, p.motions), (Some(1000), 400));
        assert!(p.alive, "1 + 399 motions: alive");
        assert!(input_seen(&bed, &watch, 150).contains(&"motion"));
        wl_motion(&mut bed, 1400, (70.0, 30.0));
        let p = &bed.state.windows[&w].ping;
        assert!(!p.alive && !p.dialog, "1 + 400: not alive, no dialog yet");
        assert!(bed.state.pointer_on.is_none(), "the pointer focus left it");
        assert_eq!(
            input_seen(&bed, &watch, 150),
            Vec::<&str>::new(),
            "the 401st did not reach it"
        );
        assert!(
            set_alive_sent(&bed).is_empty(),
            "no dialog before the timeout"
        );
        advance(5000);
        bed.state.ping_tick();
        assert_eq!(
            set_alive_sent(&bed),
            [(w, false)],
            "the dialog at the timeout"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn without_the_feature_a_not_alive_window_gets_its_input_back_and_the_dialog_returns_with_the_extension()
     {
        use crate::xvfb::winsync::Event as E;
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        let watch = input_watch(&bed, w);
        focus_keyboard(&mut bed, w, 700);
        bed.state.focus_x(w);
        hung_with_dialog(&mut bed, w, 1500);
        let _ = input_seen(&bed, &watch, 100);
        wl_motion(&mut bed, 2600, (30.0, 25.0));
        wl_key(&mut bed, 950, 2610, 30, true);
        wl_key(&mut bed, 951, 2640, 30, false);
        assert_eq!(
            input_seen(&bed, &watch, 150),
            Vec::<&str>::new(),
            "dropped while the dialog shows"
        );
        // the user turns the extension off: nothing pings or drops now
        bed.state.sync_event(E::Unavailable);
        assert_eq!(
            bed.state.pointer_on,
            Some(w),
            "entered again without the feature"
        );
        let _ = input_seen(&bed, &watch, 100);
        wl_motion(&mut bed, 2700, (40.0, 25.0));
        wl_key(&mut bed, 952, 2710, 30, true);
        wl_key(&mut bed, 953, 2740, 30, false);
        assert_eq!(
            input_seen(&bed, &watch, 300),
            ["motion", "key"],
            "forwarded again"
        );
        assert!(
            !bed.state.windows[&w].ping.alive,
            "the state is kept for its return"
        );
        // it comes back (after a lock): the dialog again, the input dropped
        bed.state.sync_event(E::Available {
            version: 1,
            features: vec!["move-resize".into(), "not-responding".into()],
        });
        assert_eq!(
            set_alive_sent(&bed).last(),
            Some(&(w, false)),
            "shown again"
        );
        assert!(bed.state.pointer_on.is_none(), "dropped again");
        wl_motion(&mut bed, 2800, (41.0, 25.0));
        assert_eq!(input_seen(&bed, &watch, 150), Vec::<&str>::new());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_cursor_is_the_default_while_not_alive_and_the_x_cursor_again_after_the_pong() {
        use super::super::CursorImage;
        let Some(mut bed) = Bed::with_cursor_shape() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        assert!(
            bed.state.cursor_shape.is_some(),
            "the fake announces cursor-shape"
        );
        // the client's own cursor on its window (a 1-bit pixmap cursor)
        let c = &bed.client;
        let pix = c.generate_id().unwrap();
        c.create_pixmap(1, pix, bed.root, 8, 8).unwrap();
        let gc = c.generate_id().unwrap();
        c.create_gc(
            gc,
            pix,
            &x11rb::protocol::xproto::CreateGCAux::new().foreground(1),
        )
        .unwrap();
        c.poly_fill_rectangle(
            pix,
            gc,
            &[x11rb::protocol::xproto::Rectangle {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            }],
        )
        .unwrap();
        let cursor = c.generate_id().unwrap();
        c.create_cursor(cursor, pix, pix, 0, 0, 0, 0xffff, 0xffff, 0xffff, 2, 3)
            .unwrap();
        c.change_window_attributes(
            w,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().cursor(cursor),
        )
        .unwrap();
        c.sync().unwrap();
        let compositor = bed.state.compositor.clone().expect("a compositor");
        let surface = bed.state.surfaces.create(&compositor, &bed.qh, 0);
        let cursor_surface = surface.id().protocol_id();
        bed.state.cursor = Some(CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 0,
            blank: false,
        });
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        bed.settle();
        assert_eq!(
            bed.mutter.books().set_cursors.last(),
            Some(&(900, cursor_surface)),
            "the X cursor over the alive window"
        );
        wl_motion(&mut bed, 1000, (21.0, 20.0));
        advance(1500);
        bed.state.ping_tick();
        bed.settle();
        assert_eq!(
            bed.mutter.books().cursor_shapes.last(),
            Some(&(900, 1)),
            "not alive: the Default shape"
        );
        let sets = bed.mutter.books().set_cursors.len();
        let shapes = bed.mutter.books().cursor_shapes.len();
        // motion while dropped sets nothing more (the shape is set once)
        wl_motion(&mut bed, 1600, (22.0, 20.0));
        assert_eq!(bed.mutter.books().cursor_shapes.len(), shapes);
        assert_eq!(bed.mutter.books().set_cursors.len(), sets);
        // the dialog's ping is answered: the X cursor again, as the enter
        // Xwayland gets sets it
        advance(5000);
        bed.state.ping_tick();
        let serial = bed.state.windows[&w]
            .ping
            .pending
            .expect("the dialog's ping");
        pong(&mut bed, serial);
        assert_eq!(
            bed.mutter.books().set_cursors.last(),
            Some(&(900, cursor_surface)),
            "alive again: wl_pointer.set_cursor with the X cursor"
        );
        assert!(bed.mutter.books().set_cursors.len() > sets);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn an_enter_while_not_alive_is_completed_at_the_pong_raising_the_window_in_x_and_forwarding_motion()
     {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        // another client's window over it on the X screen
        let (_other, above) = other_window(&bed, (10, 10, 100, 80));
        bed.settle();
        let watch = input_watch(&bed, w);
        let order = |bed: &Bed| -> Vec<Window> {
            bed.client
                .query_tree(bed.root)
                .unwrap()
                .reply()
                .unwrap()
                .children
                .into_iter()
                .filter(|c| *c == w || *c == above)
                .collect()
        };
        hung_with_dialog(&mut bed, w, 1500);
        wl_leave(&mut bed, w, 903);
        // (the bridge's own request: a client's would be redirected to it)
        bed.state
            .x
            .configure_window(
                above,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .unwrap();
        bed.settle();
        assert_eq!(order(&bed), [w, above]);
        bed.state.ping_response(w, 0);
        wl_enter(&mut bed, w, 904, (22.0, 20.0));
        assert_eq!(order(&bed), [w, above], "no raise while it is not alive");
        assert!(bed.state.pointer_on.is_none());
        let _ = input_seen(&bed, &watch, 100);
        wl_motion(&mut bed, 1700, (23.0, 20.0));
        pong(&mut bed, 1700);
        assert_eq!(order(&bed), [above, w], "the pong's enter raises it in X");
        let _ = input_seen(&bed, &watch, 100);
        wl_motion(&mut bed, 1800, (30.0, 20.0));
        assert_eq!(
            input_seen(&bed, &watch, 300),
            ["motion"],
            "and the motion reaches it"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_dialogs_pings_open_no_x_connection_and_a_motion_without_a_time_does_nothing() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 0, (21.0, 20.0));
        assert!(next_client_message(&bed, 100).is_none(), "time 0: no ping");
        wl_motion(&mut bed, 1000, (22.0, 20.0));
        let _ = next_client_message(&bed, 1000).expect("the motion's ping");
        wl_motion(&mut bed, 0, (23.0, 20.0));
        assert_eq!(bed.state.windows[&w].ping.motions, 1, "time 0: not counted");
        advance(1500);
        bed.state.ping_tick();
        for _ in 0..3 {
            advance(5000);
            bed.state.ping_tick();
            let _ = next_client_message(&bed, 1000).expect("the dialog's ping");
        }
        assert_eq!(
            bed.state.time_connections, 0,
            "three dialog pings, no X connection"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_force_close_for_no_dialog_of_the_bridges_kills_nothing() {
        use std::sync::{Arc, Mutex};
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let (victim, w) = other_window(&bed, (10, 10, 100, 80));
        bed.settle();
        set_protocols(&bed, w, true);
        bed.settle();
        let killed = Arc::new(Mutex::new(Vec::new()));
        let record = killed.clone();
        bed.state.killer = Box::new(move |pid| {
            record.lock().unwrap().push(pid);
            true
        });
        // a stale response: no dialog (a pong came first, the extension
        // restarted, or a new client took the XID)
        let (_, lines) = crate::logcap::capture(|| bed.state.ping_response(w, 1));
        bed.settle();
        assert!(killed.lock().unwrap().is_empty(), "no kill");
        assert!(
            victim.get_input_focus().unwrap().reply().is_ok(),
            "and no XKillClient"
        );
        assert!(
            lines.iter().any(|(_, l)| l.contains("ignored")),
            "{lines:?}"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn force_quit_kills_the_pid_first_and_falls_back_to_xkillclient_of_exactly_the_victim() {
        use std::sync::{Arc, Mutex};
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let (_fillers, victim, w) = far_window(&bed, (10, 10, 100, 80));
        let (second, _w2) = other_window(&bed, (200, 10, 100, 80));
        bed.settle();
        set_protocols(&bed, w, true);
        bed.settle();
        let killed = Arc::new(Mutex::new(Vec::new()));
        let ok = Arc::new(Mutex::new(true));
        let (record, answer) = (killed.clone(), ok.clone());
        bed.state.killer = Box::new(move |pid| {
            record.lock().unwrap().push(pid);
            *answer.lock().unwrap()
        });
        // the kill succeeds: no XKillClient
        bed.state.force_quit_with(w, Some(777));
        bed.settle();
        assert_eq!(*killed.lock().unwrap(), [777]);
        assert!(
            victim.get_input_focus().unwrap().reply().is_ok(),
            "still connected"
        );
        // the kill fails: XKillClient of the victim's connection alone
        *ok.lock().unwrap() = false;
        bed.state.force_quit_with(w, Some(778));
        bed.settle();
        assert_eq!(*killed.lock().unwrap(), [777, 778]);
        assert!(disconnected(&victim), "the victim's connection is gone");
        assert!(
            second.get_input_focus().unwrap().reply().is_ok(),
            "another client lives"
        );
        assert!(bed.client.get_input_focus().unwrap().reply().is_ok());
        assert!(
            bed.state.x.get_input_focus().unwrap().reply().is_ok(),
            "and the bridge"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn force_quit_through_the_dialog_with_no_pid_disconnects_the_victim() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let (_fillers, victim, w) = far_window(&bed, (10, 10, 100, 80));
        bed.settle();
        set_protocols(&bed, w, true);
        bed.settle();
        bed.state.killer = Box::new(|_| panic!("no pid: no kill"));
        hung_with_dialog(&mut bed, w, 1500);
        // (XRes gives this process's pid for the victim's connection here:
        // the guard refuses it, and the fallback is the same as no pid)
        bed.state.ping_response(w, 1);
        bed.settle();
        assert!(!bed.state.windows.get(&w).is_some_and(|s| s.ping.dialog));
        assert!(disconnected(&victim), "XKillClient of the victim");
        assert!(bed.client.get_input_focus().unwrap().reply().is_ok());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn force_quit_never_kills_pid_1_the_bridge_or_the_engine_nor_disconnects_the_bridges_or_the_agents()
     {
        use std::sync::{Arc, Mutex};
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let (victim, w) = other_window(&bed, (10, 10, 100, 80));
        bed.settle();
        let killed = Arc::new(Mutex::new(Vec::new()));
        let record = killed.clone();
        bed.state.killer = Box::new(move |pid| {
            record.lock().unwrap().push(pid);
            true
        });
        bed.state.engine_pid = || 4242;
        for pid in [0, 1, std::process::id(), 4242, 0x8000_0000] {
            bed.state.force_quit_with(w, Some(pid));
        }
        assert!(
            killed.lock().unwrap().is_empty(),
            "the guard refused them all"
        );
        drop(victim);
        // the bridge's own connection's window: neither killed nor
        // disconnected
        let own = bed.state.x.generate_id().unwrap();
        bed.state
            .x
            .create_window(
                0,
                own,
                bed.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        bed.state.force_quit_with(own, None);
        assert!(
            bed.state.x.get_input_focus().unwrap().reply().is_ok(),
            "the bridge lives"
        );
        // the agent's connection: the same
        let _turn = crate::xvfb::AGENT_BASE_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let agent = bed._xvfb.connect();
        let aw = agent.generate_id().unwrap();
        agent
            .create_window(
                0,
                aw,
                bed.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
        agent.sync().unwrap();
        let mut published = crate::xvfb::AgentBase::publish(agent.setup().resource_id_base);
        bed.state.force_quit_with(aw, None);
        bed.settle();
        assert!(
            agent.get_input_focus().unwrap().reply().is_ok(),
            "the agent lives"
        );
        published.retire();
        assert!(killed.lock().unwrap().is_empty());
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_not_alive_window_gets_no_motion_button_or_wheel_through_the_real_handlers() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 5000);
        let w = pinged_window(&mut bed);
        let watch = input_watch(&bed, w);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motions(
            &mut bed,
            (0..401u32).map(|i| (1000 + i, (10.0 + f64::from(i % 50), 20.0))),
        );
        assert!(!bed.state.windows[&w].ping.alive);
        let _ = input_seen(&bed, &watch, 150);
        wl_motion(&mut bed, 1500, (60.0, 40.0));
        wl_button(&mut bed, 907, 1510, true);
        wl_button(&mut bed, 908, 1540, false);
        wl_wheel(&mut bed, 1550);
        assert_eq!(
            input_seen(&bed, &watch, 200),
            Vec::<&str>::new(),
            "nothing reached it"
        );
        assert!(bed.state.buttons_down.is_empty());
        let serial = bed.state.windows[&w].ping.pending.expect("pending");
        pong(&mut bed, serial);
        let _ = input_seen(&bed, &watch, 100);
        wl_button(&mut bed, 909, 1600, true);
        wl_button(&mut bed, 910, 1630, false);
        assert_eq!(
            input_seen(&bed, &watch, 300),
            ["press"],
            "alive: the press reaches it"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn keys_are_dropped_only_while_the_dialog_is_shown() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 5000);
        let w = pinged_window(&mut bed);
        let watch = input_watch(&bed, w);
        focus_keyboard(&mut bed, w, 700);
        bed.state.focus_x(w);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motions(
            &mut bed,
            (0..401u32).map(|i| (1000 + i, (10.0 + f64::from(i % 50), 20.0))),
        );
        assert!(!bed.state.windows[&w].ping.alive && !bed.state.windows[&w].ping.dialog);
        let _ = input_seen(&bed, &watch, 100);
        wl_key(&mut bed, 950, 1500, 30, true);
        wl_key(&mut bed, 951, 1530, 30, false);
        assert_eq!(
            input_seen(&bed, &watch, 300),
            ["key"],
            "not alive, no dialog: keys reach it"
        );
        advance(5000);
        bed.state.ping_tick();
        assert!(bed.state.windows[&w].ping.dialog);
        wl_key(&mut bed, 952, 6500, 30, true);
        wl_key(&mut bed, 953, 6530, 30, false);
        assert_eq!(
            input_seen(&bed, &watch, 200),
            Vec::<&str>::new(),
            "the dialog takes them"
        );
        bed.state.ping_response(w, 0);
        wl_key(&mut bed, 954, 6600, 30, true);
        wl_key(&mut bed, 955, 6630, 30, false);
        assert_eq!(
            input_seen(&bed, &watch, 300),
            ["key"],
            "after WAIT: keys again"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn net_close_window_0_gives_a_delete_with_time_0_and_no_ping_and_t_both_with_t() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        send_client_message(&bed, w, b"_NET_CLOSE_WINDOW", [0, 2, 0, 0, 0]);
        bed.settle();
        let ev = next_client_message(&bed, 1000).expect("the delete");
        assert_eq!(ev.type_, bed.state.atoms.wm_protocols);
        assert_eq!(
            ev.data.as_data32(),
            [bed.state.atoms.wm_delete_window, 0, 0, 0, 0],
            "0 stays 0 (R)"
        );
        assert!(next_client_message(&bed, 100).is_none(), "time 0: no ping");
        send_client_message(&bed, w, b"_NET_CLOSE_WINDOW", [5555, 2, 0, 0, 0]);
        bed.settle();
        let del = next_client_message(&bed, 1000).expect("the delete");
        assert_eq!(
            del.data.as_data32(),
            [bed.state.atoms.wm_delete_window, 5555, 0, 0, 0]
        );
        let ping = next_client_message(&bed, 1000).expect("the ping with that time");
        assert_eq!(
            ping.data.as_data32(),
            [bed.state.atoms.net_wm_ping, 5555, 0, 0, 0]
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn xdg_toplevel_close_sends_the_inputs_x_time_in_the_delete_and_the_ping() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = pinged_window(&mut bed);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_button(&mut bed, 905, 5000, true);
        wl_button(&mut bed, 906, 5030, false);
        let press = next_client_message(&bed, 1000).expect("the press's ping");
        pong(&mut bed, press.data.as_data32()[1]);
        let want = bed.state.close_time();
        assert_ne!(want, 0);
        let toplevel = match &bed.state.windows[&w].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };
        // the shell's close (the overview's button, Alt+F4, a dock)
        bed.mutter.send_event(toplevel, 1, &[]);
        bed.settle();
        let del = next_client_message(&bed, 1000).expect("the delete");
        assert_eq!(
            del.data.as_data32(),
            [bed.state.atoms.wm_delete_window, want, 0, 0, 0],
            "the input's X time, never 0"
        );
        let ping = next_client_message(&bed, 1000).expect("the ping with that time");
        assert_eq!(
            ping.data.as_data32(),
            [bed.state.atoms.net_wm_ping, want, 0, 0, 0]
        );
        assert_eq!(bed.state.time_connections, 0);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_close_with_no_input_at_all_takes_a_fresh_server_time() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let _w = pinged_window(&mut bed);
        bed.state.input_time = 0;
        bed.state.last_input = None;
        let t = bed.state.close_time();
        assert_ne!(t, 0);
        assert_eq!(bed.state.time_connections, 1, "the last fallback only");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_headers_close_button_sends_the_frames_clients_delete_with_time_0_and_no_ping() {
        // R measured: mutter's frames client sends WM_DELETE_WINDOW itself
        // with time 0 (frames/meta-frame.c), so no close ping
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        ping_bed(&mut bed, 1500);
        let w = shown_framed(&mut bed);
        set_protocols(&bed, w, true);
        bed.settle();
        let s = &bed.state.windows[&w];
        let c = s.chrome.as_ref().unwrap();
        let m = bed.state.decor_metrics();
        let layout = c.state.layout.clone();
        let content_w = f64::from(s.width);
        let close_x = (0..usize::from(s.width))
            .map(|x| x as f64)
            .find(|&x| {
                crate::xvfb::decor::hit_button(&m, content_w, &layout, (x, 23.0))
                    == Some(crate::xvfb::decor::Button::Close)
            })
            .expect("the close button is on the header");
        assert!(bed.state.header_press(w, 1, 8, (close_x, -23.0)));
        bed.settle();
        let del = next_client_message(&bed, 1000).expect("the delete");
        assert_eq!(
            del.data.as_data32(),
            [bed.state.atoms.wm_delete_window, 0, 0, 0, 0]
        );
        assert!(next_client_message(&bed, 100).is_none(), "no close ping");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_wm_protocols_change_is_read_again_for_the_next_ping() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 1500);
        let w = bed.window((10, 10, 100, 80), false, &[]);
        bed.settle();
        set_protocols(&bed, w, false);
        bed.settle();
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 1000, (21.0, 20.0));
        assert!(next_client_message(&bed, 100).is_none());
        assert_eq!(bed.state.windows[&w].ping.supported, Some(false));
        set_protocols(&bed, w, true);
        bed.settle();
        wl_motion(&mut bed, 1100, (22.0, 20.0));
        let ping = next_client_message(&bed, 1000).expect("pinged now");
        assert_eq!(ping.data.as_data32()[1], 1100);
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn check_alive_timeout_0_sends_no_pings_and_a_live_change_is_for_the_next_ping() {
        let mut bed = bed!(false, []);
        ping_bed(&mut bed, 0);
        let w = pinged_window(&mut bed);
        wl_enter(&mut bed, w, 900, (20.0, 20.0));
        wl_motion(&mut bed, 800, (21.0, 20.0));
        assert!(bed.state.windows[&w].ping.pending.is_none());
        assert!(next_client_message(&bed, 100).is_none());
        let (tx, rx) = std::sync::mpsc::channel();
        bed.state.check_alive_rx = Some(rx);
        tx.send(1500).unwrap();
        bed.settle();
        assert_eq!(bed.state.check_alive_ms, 1500, "read live");
        wl_motion(&mut bed, 801, (22.0, 20.0));
        assert_eq!(bed.state.windows[&w].ping.pending, Some(801));
        assert!(next_client_message(&bed, 1000).is_some());
        // turned off while the ping is pending: as in mutter, that ping keeps
        // its timeout, and no new one goes out
        tx.send(0).unwrap();
        bed.settle();
        advance(1500);
        bed.state.ping_tick();
        assert!(
            bed.state.windows[&w].ping.dialog,
            "the pending ping timed out"
        );
        advance(5000);
        bed.state.ping_tick();
        assert!(
            next_client_message(&bed, 100).is_none(),
            "the dialog's ping is off too"
        );
    }

    // ---- v_firstframe: the window manager's state at the map (step 1) ----

    /// A window of the client at `rect`, not mapped: `_NET_WM_STATE` `state`
    /// before the map when not empty, override-redirect when `or`, and the
    /// client selecting `mask` on it (after its own pre-map writes).
    fn ff_window(
        bed: &Bed,
        (x, y, width, height): (i16, i16, u16, u16),
        or: bool,
        state: &[u32],
        mask: EventMask,
    ) -> Window {
        let c = &bed.client;
        let w = c.generate_id().unwrap();
        c.create_window(
            0,
            w,
            bed.root,
            x,
            y,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(u32::from(or)),
        )
        .unwrap();
        if !state.is_empty() {
            c.change_property32(
                PropMode::REPLACE,
                w,
                bed.atom(b"_NET_WM_STATE"),
                AtomEnum::ATOM,
                state,
            )
            .unwrap();
        }
        c.change_window_attributes(w, &ChangeWindowAttributesAux::new().event_mask(mask))
            .unwrap();
        c.sync().unwrap();
        w
    }

    /// What the client saw on `w`, in order (this section's tests).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FfEv {
        Map,
        Unmap,
        /// A PropertyNotify of the atom (written or deleted).
        Prop(u32),
        Configure,
    }

    /// Every event the client has (after a sync), by window, in order.
    fn ff_all_events(bed: &Bed) -> Vec<(Window, FfEv)> {
        bed.state.x.sync().unwrap();
        bed.client.sync().unwrap();
        let mut out = Vec::new();
        while let Some(ev) = bed.client.poll_for_event().unwrap() {
            use x11rb::protocol::Event as E;
            match ev {
                E::MapNotify(e) => out.push((e.window, FfEv::Map)),
                E::UnmapNotify(e) => out.push((e.window, FfEv::Unmap)),
                E::PropertyNotify(e) => out.push((e.window, FfEv::Prop(e.atom))),
                E::ConfigureNotify(e) => out.push((e.window, FfEv::Configure)),
                _ => {}
            }
        }
        out
    }

    /// The client's events on `w` (the others are dropped).
    fn ff_events(bed: &Bed, w: Window) -> Vec<FfEv> {
        of_window(&ff_all_events(bed), w)
    }

    fn of_window(all: &[(Window, FfEv)], w: Window) -> Vec<FfEv> {
        all.iter()
            .filter(|(x, _)| *x == w)
            .map(|(_, e)| *e)
            .collect()
    }

    /// `w`'s property `atom` as 32-bit values; None when it has none.
    fn ff_prop(bed: &Bed, w: Window, atom: u32) -> Option<Vec<u32>> {
        let r = bed
            .client
            .get_property(false, w, atom, AtomEnum::ANY, 0, 64)
            .unwrap()
            .reply()
            .unwrap();
        (r.type_ != 0).then(|| r.value32().map(|v| v.collect()).unwrap_or_default())
    }

    #[test]
    fn wm_state_and_net_wm_state_come_before_the_bridges_first_configure() {
        // v_firstframe step 1: mutter writes WM_STATE, then _NET_WM_STATE at
        // manage, before the client's MapNotify (core/window.c:1447-1448). The
        // bridge's first requests at the map are the same two writes, before
        // the show's own requests (a framed window's gravity move here, which
        // configures the X window)
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let mask = EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
        let w = ff_window(&bed, (20, 20, 220, 140), false, &[], mask);
        bed.client.map_window(w).unwrap();
        bed.settle();
        let ev = ff_events(&bed, w);
        let (wm_state, net) = (bed.atom(b"WM_STATE"), bed.atom(b"_NET_WM_STATE"));
        let map = ev.iter().position(|e| *e == FfEv::Map).expect("MapNotify");
        let after = &ev[map + 1..];
        let at = |want: FfEv| after.iter().position(|e| *e == want);
        let configure = at(FfEv::Configure).unwrap_or_else(|| panic!("no move: {ev:?}"));
        let ws = at(FfEv::Prop(wm_state)).unwrap_or_else(|| panic!("no WM_STATE: {ev:?}"));
        let ns = at(FfEv::Prop(net)).unwrap_or_else(|| panic!("no _NET_WM_STATE: {ev:?}"));
        assert!(
            ws < ns && ns < configure,
            "WM_STATE, then _NET_WM_STATE, then the first ConfigureNotify: {ev:?}"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn the_managed_state_is_written_before_the_map_is_considered() {
        // the early state races GTK 3's first layout: it must be the map's
        // first step, before consider()'s and watch()'s reads (0.1-0.6 ms
        // measured, review C9), not at the top of show()
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.settle();
        let steps: Vec<&str> = bed
            .state
            .map_steps
            .iter()
            .filter(|(x, _)| *x == w)
            .map(|(_, s)| *s)
            .collect();
        assert!(
            steps.starts_with(&["managed", "consider", "watch"]),
            "{steps:?}"
        );
        assert!(bed.state.windows.contains_key(&w));
        assert!(bed.state.managed_at_map.is_empty(), "the record went");
    }

    /// One case of [`the_managed_state_is_written_once_at_map`]: the client's
    /// pre-map `_NET_WM_STATE` atoms, `_NET_WM_WINDOW_TYPE` and WM_HINTS
    /// flags, the extension's features (None: no extension), and the value
    /// p6/int63 (a0dcfbf) writes for it, by atom names.
    #[cfg(feature = "gnome")]
    struct FfCase {
        name: &'static str,
        pre_map: &'static [&'static [u8]],
        window_type: Option<&'static [u8]>,
        wm_hints_flags: u32,
        features: Option<&'static [&'static str]>,
        written: &'static [&'static [u8]],
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn the_managed_state_is_written_once_at_map() {
        // the early write is the value the end-of-show publish writes (the
        // values below are what p6/int63 writes for each case, run there), so
        // the client sees one _NET_WM_STATE and one WM_STATE, and the end of
        // show() writes nothing again
        const URGENT: u32 = 1 << 8;
        let cases = [
            FfCase {
                name: "plain",
                pre_map: &[],
                window_type: None,
                wm_hints_flags: 0,
                features: None,
                written: &[],
            },
            FfCase {
                name: "above, initial-state",
                pre_map: &[b"_NET_WM_STATE_ABOVE"],
                window_type: None,
                wm_hints_flags: 0,
                features: Some(&["above", "initial-state"]),
                written: &[b"_NET_WM_STATE_ABOVE"],
            },
            FfCase {
                name: "above, sync_flags",
                pre_map: &[b"_NET_WM_STATE_ABOVE"],
                window_type: None,
                wm_hints_flags: 0,
                features: Some(&["above"]),
                written: &[b"_NET_WM_STATE_ABOVE"],
            },
            FfCase {
                name: "one axis",
                pre_map: &[b"_NET_WM_STATE_MAXIMIZED_VERT"],
                window_type: None,
                wm_hints_flags: 0,
                features: Some(&["initial-state", "maximize-axes"]),
                written: &[b"_NET_WM_STATE_MAXIMIZED_VERT"],
            },
            FfCase {
                name: "skip-taskbar utility",
                pre_map: &[b"_NET_WM_STATE_SKIP_TASKBAR"],
                window_type: Some(b"_NET_WM_WINDOW_TYPE_UTILITY"),
                wm_hints_flags: 0,
                features: Some(&["skip-taskbar"]),
                written: &[b"_NET_WM_STATE_SKIP_PAGER", b"_NET_WM_STATE_SKIP_TASKBAR"],
            },
            FfCase {
                name: "urgent, xdg_activation",
                pre_map: &[],
                window_type: None,
                wm_hints_flags: URGENT,
                features: None,
                written: &[],
            },
            FfCase {
                name: "demands attention, xdg_activation",
                pre_map: &[b"_NET_WM_STATE_DEMANDS_ATTENTION"],
                window_type: None,
                wm_hints_flags: 0,
                features: None,
                written: &[b"_NET_WM_STATE_DEMANDS_ATTENTION"],
            },
        ];
        for case in cases {
            let mut bed = bed!(true, []);
            if let Some(features) = case.features {
                set_sync_scale(&mut bed, 1);
                sync_features(&mut bed, features);
            }
            bed.state.announce_wm().unwrap();
            let pre_map: Vec<u32> = case.pre_map.iter().map(|n| bed.atom(n)).collect();
            let w = ff_window(
                &bed,
                (20, 20, 200, 150),
                false,
                &pre_map,
                EventMask::PROPERTY_CHANGE,
            );
            if let Some(t) = case.window_type {
                let t = bed.atom(t);
                bed.client
                    .change_property32(
                        PropMode::REPLACE,
                        w,
                        bed.atom(b"_NET_WM_WINDOW_TYPE"),
                        AtomEnum::ATOM,
                        &[t],
                    )
                    .unwrap();
            }
            if case.wm_hints_flags != 0 {
                bed.client
                    .change_property32(
                        PropMode::REPLACE,
                        w,
                        AtomEnum::WM_HINTS,
                        AtomEnum::WM_HINTS,
                        &[case.wm_hints_flags, 0, 0, 0, 0, 0, 0, 0, 0],
                    )
                    .unwrap();
            }
            // the client's own pre-map writes are not the bridge's
            ff_events(&bed, w);
            bed.client.map_window(w).unwrap();
            bed.settle();
            let written: Vec<u32> = case.written.iter().map(|n| bed.atom(n)).collect();
            assert_eq!(writes(&bed, w), vec![written.clone()], "{}", case.name);
            assert_eq!(
                ff_prop(&bed, w, bed.atom(b"_NET_WM_STATE")),
                Some(written),
                "{}",
                case.name
            );
            let ev = ff_events(&bed, w);
            let count = |a: &[u8]| {
                let a = bed.atom(a);
                ev.iter().filter(|e| **e == FfEv::Prop(a)).count()
            };
            assert_eq!(
                (count(b"_NET_WM_STATE"), count(b"WM_STATE")),
                (1, 1),
                "{}: one write of each: {ev:?}",
                case.name
            );
        }
    }

    #[test]
    fn an_override_redirect_or_unviewable_map_gets_no_managed_state() {
        // the early state is for the windows show() shows: an
        // override-redirect window is never managed, and a window unmapped
        // again before the bridge read its MapNotify is not viewable (as
        // consider() skips both)
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        let mask = EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
        let or = ff_window(&bed, (20, 20, 200, 150), true, &[], mask);
        bed.client.map_window(or).unwrap();
        let quick = ff_window(&bed, (40, 40, 200, 150), false, &[], mask);
        bed.client.map_window(quick).unwrap();
        bed.client.unmap_window(quick).unwrap();
        bed.settle();
        let (wm_state, net) = (bed.atom(b"WM_STATE"), bed.atom(b"_NET_WM_STATE"));
        let all = ff_all_events(&bed);
        for (what, w) in [("override-redirect", or), ("unmapped again", quick)] {
            let ev = of_window(&all, w);
            assert!(ev.contains(&FfEv::Map), "{what}: mapped: {ev:?}");
            assert!(
                !ev.contains(&FfEv::Prop(wm_state)) && !ev.contains(&FfEv::Prop(net)),
                "{what}: the bridge wrote its state: {ev:?}"
            );
            assert_eq!(ff_prop(&bed, w, wm_state), None, "{what}");
            assert_eq!(ff_prop(&bed, w, net), None, "{what}");
        }
        assert!(bed.state.managed_at_map.is_empty());
    }

    #[test]
    fn a_window_the_bridge_does_not_show_gets_its_own_state_back_and_no_wm_state() {
        // step 1d: the early state was written, then show() failed (a test
        // hook makes it fail right after it took the map's state): the
        // client's pre-map _NET_WM_STATE comes back (none when it had none)
        // and WM_STATE goes, as mutter writes nothing on a window it does not
        // manage and as the UnmapNotify arm never withdraws an unshown window
        // (ICCCM 4.1.4: a client waiting for the withdraw would not see it)
        let mut bed = bed!(true, []);
        bed.state.announce_wm().unwrap();
        bed.state.show_fails = true;
        let (wm_state, net) = (bed.atom(b"WM_STATE"), bed.atom(b"_NET_WM_STATE"));
        let (above, modal) = (
            bed.atom(b"_NET_WM_STATE_ABOVE"),
            bed.atom(b"_NET_WM_STATE_MODAL"),
        );
        let mask = EventMask::PROPERTY_CHANGE;
        let with = ff_window(&bed, (20, 20, 200, 150), false, &[above, modal], mask);
        let without = ff_window(&bed, (40, 40, 200, 150), false, &[], mask);
        bed.client.map_window(with).unwrap();
        bed.client.map_window(without).unwrap();
        bed.settle();
        let all = ff_all_events(&bed);
        for (what, w, own) in [
            ("ABOVE MODAL", with, Some(vec![above, modal])),
            ("none", without, None),
        ] {
            assert!(!bed.state.windows.contains_key(&w), "{what}: not shown");
            let ev = of_window(&all, w);
            assert!(
                ev.contains(&FfEv::Prop(wm_state)),
                "{what}: the early state was written: {ev:?}"
            );
            assert_eq!(ff_prop(&bed, w, wm_state), None, "{what}: no WM_STATE");
            assert_eq!(ff_prop(&bed, w, net), own, "{what}: the client's own back");
        }
        assert!(bed.state.managed_at_map.is_empty());
    }

    // ---- v_firstframe: the first commit, the generated entry, the chrome (steps 2-5) ----

    /// The commits the fake has seen on `surface`, waited for up to 1 s until `done` says so (the fake reads on
    /// its own thread: what the bridge flushed arrives without a dispatch); whether it did.
    fn ff_books_until(bed: &Bed, done: impl Fn(&Books) -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            if done(&bed.mutter.books()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn a_mapped_windows_initial_commit_is_flushed_once_the_maps_x_events_are_worked() {
        // step 2: the initial commit goes to the compositor once the X events read with the map are worked (the
        // loop's `flush_initial_commits` after its first X-event loop), not at the end of the loop's turn (mutter
        // answers it with the first configure, which the first buffer waits for), and not from show() itself: a
        // state the client asks for in the same flush as its map (a maximise, Java, Wine) must go with it. No
        // decorations, so no chrome is painted.
        let mut bed = bed!(true, []);
        let w = bed.window((20, 20, 200, 150), false, &[]);
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        let initial = |b: &Books| {
            b.commits
                .iter()
                .any(|c| c.surface == surface && !c.attached)
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !initial(&bed.mutter.books()),
            "the initial commit went before the map's X events were all worked"
        );
        bed.state.flush_initial_commits();
        assert!(
            ff_books_until(&bed, initial),
            "the initial commit did not reach the compositor: {:?}",
            bed.mutter.books().commits
        );
    }

    /// A bed whose generated entries go to a fresh applications directory (the index's only one), as the
    /// generated-entry tests make it; returns (root, applications directory).
    fn ff_entries(bed: &mut Bed, tag: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "xwlbridge-reverse-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let apps = root.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        bed.state.desktop_files = true;
        bed.state.desktop_files_dir = Some(apps.clone());
        bed.state.desktop_index = Some(crate::xvfb::identity::DesktopIndex::new(
            vec![apps.clone()],
            vec!["GNOME".to_owned()],
            Vec::new(),
        ));
        bed.state.desktop_index_checked = Some(Instant::now());
        (root, apps)
    }

    /// A window of the client with `WM_CLASS` `class` (`instance\0Class\0`), not mapped.
    fn ff_classed(bed: &Bed, class: &[u8]) -> Window {
        let w = ff_window(bed, (20, 20, 220, 140), false, &[], EventMask::NO_EVENT);
        bed.client
            .change_property8(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                class,
            )
            .unwrap();
        w
    }

    /// The client draws `w` (one filled rectangle): a DamageNotify for the bridge.
    fn ff_draw(bed: &Bed, w: Window) {
        use x11rb::protocol::xproto::{CreateGCAux, Rectangle};
        let gc = bed.client.generate_id().unwrap();
        bed.client
            .create_gc(gc, w, &CreateGCAux::new().foreground(0x3366cc))
            .unwrap();
        let r = Rectangle {
            x: 0,
            y: 0,
            width: 220,
            height: 140,
        };
        bed.client.poly_fill_rectangle(w, gc, &[r]).unwrap();
        bed.client.free_gc(gc).unwrap();
    }

    #[test]
    fn the_generated_entry_is_written_after_the_first_frame() {
        // step 3: an unmatched app's entry (two synced files, 2-3 ms) is written once the window's first frame is
        // committed, not in show() before the initial commit
        let mut bed = bed!(true, []);
        let (root, apps) = ff_entries(&mut bed, "ff-after-frame");
        let w = ff_classed(&bed, b"ffapp\0FfApp\0");
        bed.client.map_window(w).unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        assert!(bed.state.windows.contains_key(&w), "shown");
        let path = apps.join("xwlbridge-FfApp.desktop");
        assert!(!path.exists(), "no entry before the first frame");
        redirect(&bed, w);
        ff_draw(&bed, w);
        bed.settle();
        assert!(bed.state.windows[&w].frames >= 1, "the first frame");
        assert!(path.exists(), "the entry after the first frame");
        assert_eq!(bed.state.generated_writes, 1);
        assert!(
            matches!(bed.state.entry_written_at_frames.as_slice(), [f] if *f >= 1),
            "written once, at the window's first frame or later: {:?}",
            bed.state.entry_written_at_frames
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_window_gone_before_its_first_frame_writes_no_entry() {
        // step 3b (review C12): the write reads the live window (its client's argv0, its icon); a window destroyed
        // before its first frame was never on the screen, so its entry is dropped, and the app's next unmatched map
        // writes the whole entry
        let mut bed = bed!(true, []);
        let (root, apps) = ff_entries(&mut bed, "ff-gone");
        bed.state.pending_entry_bound = Duration::from_secs(10);
        let w = ff_classed(&bed, b"ffgone\0FfGone\0");
        bed.client.map_window(w).unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        assert!(bed.state.windows.contains_key(&w), "shown");
        bed.client.destroy_window(w).unwrap();
        bed.settle();
        let path = apps.join("xwlbridge-FfGone.desktop");
        assert!(
            !path.exists(),
            "no entry for a window gone before its first frame"
        );
        assert_eq!(bed.state.generated_writes, 0);
        assert!(bed.state.pending_entries.is_empty(), "dropped");
        // the app's next window (it never draws: the entry is due at once)
        bed.state.pending_entry_bound = Duration::ZERO;
        let again = ff_classed(&bed, b"ffgone\0FfGone\0");
        bed.client.map_window(again).unwrap();
        bed.settle();
        let entry = std::fs::read_to_string(&path).expect("the entry of the app's next map");
        assert_eq!(bed.state.generated_writes, 1);
        let argv0 = std::env::args().next().unwrap();
        let name = std::path::Path::new(&argv0)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            !entry.contains("X-Xwlbridge-NoExec")
                && entry.contains(" run ")
                && entry.contains(&name),
            "the Exec line runs the client's argv0 {argv0}: {entry}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_entry_is_written_only_after_the_flush_of_a_late_first_commit() {
        // step 3c (review C11): a client that draws after the first configure gets its first buffer commit from the
        // DamageNotify in the turn's first X-event loop; the entry must not be written between that commit and the
        // turn's flush, so the loop drains the entries first, before that loop
        let mut bed = bed!(true, []);
        use_fake_clock(&mut bed);
        let (root, apps) = ff_entries(&mut bed, "ff-late");
        bed.state.pending_entry_bound = Duration::from_secs(10);
        let w = ff_classed(&bed, b"fflate\0FfLate\0");
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        // The map's exposure is a DamageNotify, worked now; a client that draws late is one whose content the
        // configure waits for (the hold armed again, as a configure that resizes X arms it: `commit_hold.hold`),
        // so its own draw after the configure is what commits.
        {
            let s = bed.state.windows.get_mut(&w).unwrap();
            let size = (s.width, s.height);
            s.commit_hold.hold(size, fake_clock(), true);
        }
        bed.settle();
        assert!(bed.state.windows[&w].configured, "configured");
        assert_eq!(
            bed.state.windows[&w].frames, 0,
            "the first-frame hold waits"
        );
        ff_draw(&bed, w);
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        assert_eq!(
            bed.state.windows[&w].frames, 1,
            "the first buffer commit came in this turn"
        );
        let path = apps.join("xwlbridge-FfLate.desktop");
        assert!(!path.exists(), "the entry waited for the turn's flush");
        bed.turn();
        assert!(path.exists(), "the next turn wrote it");
        assert_eq!(bed.state.generated_writes, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_framed_windows_chrome_is_staged_before_its_first_configure() {
        // step 4: the header and shadow are painted once the window's initial commit went to the compositor
        // (`flush_initial_commits`), so the paint (1-2 ms, more at S=2) overlaps mutter's round trip to the first
        // configure instead of coming before the request for it; they are staged in their synchronized subsurfaces
        // before that configure is worked, and the parent is not committed with a buffer for them
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let books = bed.mutter.books_handle();
        let seen: Arc<Mutex<Vec<(Window, bool)>>> = Arc::default();
        let record = seen.clone();
        bed.state.on_chrome_paint = Some(Box::new(move |w, surface| {
            // what the compositor had as the header was about to be painted: the window's initial commit
            // (waited for: the fake reads on its own thread)
            let start = Instant::now();
            let initial = loop {
                if books
                    .lock()
                    .unwrap()
                    .commits
                    .iter()
                    .any(|c| c.surface == surface && !c.attached)
                {
                    break true;
                }
                if start.elapsed() > Duration::from_millis(300) {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            record.lock().unwrap().push((w, initial));
        }));
        let w = ff_window(&bed, (20, 20, 220, 140), false, &[], EventMask::NO_EVENT);
        let ((), lines) = crate::logcap::capture(|| {
            bed.client.map_window(w).unwrap();
            bed.client.sync().unwrap();
            bed.state.x.sync().unwrap();
            bed.x_events_only();
            assert_eq!(
                *seen.lock().unwrap(),
                Vec::new(),
                "the chrome was painted in the map's X events, before its initial commit went"
            );
            bed.state.flush_initial_commits();
        });
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(w, true)],
            "the initial commit reached the compositor before the header was painted"
        );
        assert!(
            !bed.state.windows[&w].configured,
            "painted before the first configure was worked"
        );
        let at = |what: String| {
            lines
                .iter()
                .position(|(_, l)| l.contains(&what))
                .unwrap_or_else(|| panic!("no {what:?} in {lines:?}"))
        };
        let (flushed, header, shadow) = (
            at(format!("{w:#x}'s initial commit flushed")),
            at(format!("{w:#x} header painted")),
            at(format!("{w:#x} shadow painted")),
        );
        assert!(
            flushed < header && header < shadow,
            "flushed, then the header, then the shadow: {lines:?}"
        );
        let s = &bed.state.windows[&w];
        let parent = s.surface.id().protocol_id();
        let c = s.chrome.as_ref().expect("framed");
        let (header, shadow) = (
            c.surface.id().protocol_id(),
            c.shadow_surface.id().protocol_id(),
        );
        assert!(
            ff_books_until(&bed, |b| [header, shadow].iter().all(|x| b
                .staged
                .iter()
                .any(|c| c.surface == *x && c.buffer_id.is_some()))),
            "the header and shadow were not staged: {:?}",
            bed.mutter.books().staged
        );
        assert!(
            !bed.mutter
                .books()
                .commits
                .iter()
                .any(|c| c.surface == parent && c.attached),
            "no content commit before the first configure"
        );
    }

    #[test]
    fn a_staged_header_is_not_in_a_maximised_first_frame() {
        // step 4: a first configure that says maximised (the compositor's choice; the window asked for nothing)
        // detaches the pre-painted header as any maximise does (`update_header`'s shown branch), so the first
        // frame is the maximised one without a header or shadow
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        bed.mutter.books().first_configure_maximized = true;
        let w = ff_window(&bed, (20, 20, 220, 140), false, &[], EventMask::NO_EVENT);
        bed.client.map_window(w).unwrap();
        redirect(&bed, w);
        bed.settle();
        assert!(
            bed.state.windows[&w].maximized,
            "the first configure maximised it"
        );
        bed.painted(w);
        bed.settle();
        let s = &bed.state.windows[&w];
        let parent = s.surface.id().protocol_id();
        let c = s.chrome.as_ref().unwrap();
        let (header, shadow) = (
            c.surface.id().protocol_id(),
            c.shadow_surface.id().protocol_id(),
        );
        let books = bed.mutter.books();
        let first = books
            .commits
            .iter()
            .find(|c| c.surface == parent && c.attached && c.buffer_id.is_some())
            .expect("the first content commit");
        for (what, surface) in [("header", header), ("shadow", shadow)] {
            if let Some(i) = commit_at(&books, surface, first.batch) {
                assert_eq!(
                    books.commits[i].buffer_id, None,
                    "the {what} has a buffer in the maximised first frame"
                );
            }
        }
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn no_header_is_pre_painted_for_a_pre_map_maximised_window() {
        // step 4: a show that asks for a maximise (or fullscreen) has no header, so none is painted for it
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let (vert, horz) = (
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
            bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
        );
        let w = ff_window(
            &bed,
            (20, 20, 220, 140),
            false,
            &[vert, horz],
            EventMask::NO_EVENT,
        );
        let before = bed.state.decor.as_ref().unwrap().paints();
        bed.client.map_window(w).unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        assert!(bed.state.windows.contains_key(&w), "shown");
        // (where the initial commit goes, and the chrome is painted for a show that asks no maximise)
        bed.state.flush_initial_commits();
        assert!(
            !bed.state.windows[&w].configured,
            "before the first configure"
        );
        assert_eq!(
            bed.state.decor.as_ref().unwrap().paints(),
            before,
            "a header painted for a window that opens maximised"
        );
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_new_title_font_is_warmed_when_it_arrives() {
        // step 5b (review C13): the headers use GNOME's titlebar font, which arrives from the settings thread
        // after start; its face is loaded by one scratch header when it arrives, not at the first map
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let settings = crate::xvfb::decor_settings::Settings {
            titlebar_uses_system_font: false,
            titlebar_font: Some("Sans 13".into()),
            ..Default::default()
        };
        let paints = |bed: &Bed| bed.state.decor.as_ref().unwrap().paints();
        let before = paints(&bed);
        bed.state.apply_settings(&settings);
        assert_eq!(paints(&bed), before + 1, "the new font is warmed");
        bed.state.apply_settings(&settings);
        assert_eq!(paints(&bed), before + 1, "the same font again: nothing");
    }

    #[cfg(feature = "gnome")]
    #[test]
    fn a_pre_map_hidden_the_managed_state_drops_is_still_minimised_after_the_first_frame() {
        // T7b: show() takes the client's pre-map state from the map's read, not from the property, which holds the
        // bridge's managed value from the map on: without the extension's `hidden` feature that value has no HIDDEN,
        // and the window must still be minimised after its first frame, as a pre-map HIDDEN asks
        let mut bed = bed!(false, []);
        bed.state.announce_wm().unwrap();
        let hidden = bed.atom(b"_NET_WM_STATE_HIDDEN");
        let w = ff_window(
            &bed,
            (20, 20, 200, 150),
            false,
            &[hidden],
            EventMask::NO_EVENT,
        );
        bed.client.map_window(w).unwrap();
        bed.settle();
        assert_eq!(
            writes(&bed, w),
            vec![Vec::<u32>::new()],
            "the managed value has no HIDDEN"
        );
        redirect(&bed, w);
        {
            let s = bed.state.windows.get_mut(&w).unwrap();
            s.frames = 0;
            s.first_size = false;
            s.commit_hold.clear();
            s.dirty = true;
        }
        bed.settle();
        bed.state.paint(w);
        bed.settle();
        let toplevel = match &bed.state.windows[&w].role {
            Role::Toplevel(t) => t.id().protocol_id(),
            _ => panic!("not a toplevel"),
        };
        assert_eq!(
            bed.mutter.books().minimizes,
            [toplevel],
            "minimised after its first frame"
        );
    }

    // ---- v_firstframe round 2: the warm-up at S, one entry per app, v_firsthold (F3) ----

    #[cfg(feature = "gnome")]
    #[test]
    fn a_new_scale_is_warmed_when_it_comes() {
        // verifier item 2: the load-time warm-up paints at scale 1, so at S=2 a run's first header still loaded the
        // title's glyphs at the map (3.6 ms against 0.8 ms for the next one): the painter is warmed again at the
        // startup scale and at a scale change (`decor_scale`), once per change
        let Some(mut bed) = framed_bed(true) else {
            return;
        };
        let paints = |bed: &Bed| bed.state.decor.as_ref().unwrap().paints();
        let before = paints(&bed);
        assert!(!bed.state.decor_scale(1), "S=1 is the load's scale");
        assert_eq!(paints(&bed), before, "no change: nothing painted");
        assert!(bed.state.decor_scale(2), "S=2 changes it");
        assert_eq!(paints(&bed), before + 1, "the new scale is warmed");
        assert_eq!(bed.state.decor.as_ref().unwrap().scale(), 2.0);
        assert!(!bed.state.decor_scale(2));
        assert_eq!(paints(&bed), before + 1, "the same scale again: nothing");
    }

    #[test]
    fn two_windows_of_one_unmatched_app_write_its_entry_once() {
        // verifier item 3: a second window of an app shown before the first one's entry was written (the write
        // waits for the first frame now) matched the entry written at the first show before; it adds no write
        // of its own, which for two clients of one class would rewrite the entry (the stale app) and arm resends
        let mut bed = bed!(true, []);
        let (root, apps) = ff_entries(&mut bed, "ff-twice");
        bed.state.pending_entry_bound = Duration::from_secs(10);
        let first = ff_classed(&bed, b"fftwice\0FfTwice\0");
        let second = ff_classed(&bed, b"fftwice\0FfTwice\0");
        bed.client.map_window(first).unwrap();
        bed.client.map_window(second).unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        assert!(
            bed.state.windows.contains_key(&first) && bed.state.windows.contains_key(&second),
            "both shown"
        );
        assert_eq!(
            bed.state.pending_entries.len(),
            1,
            "one pending entry for the app: {:?}",
            bed.state.pending_entries
        );
        for w in [first, second] {
            redirect(&bed, w);
            ff_draw(&bed, w);
        }
        bed.settle();
        assert!(apps.join("xwlbridge-FfTwice.desktop").exists(), "the entry");
        assert_eq!(
            bed.state.entry_written_at_frames.len(),
            1,
            "one write for the app: {:?}",
            bed.state.entry_written_at_frames
        );
        assert_eq!(bed.state.generated_writes, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_gone_windows_pending_entry_goes_to_another_window_of_its_app() {
        // the guard's other side: the app's one pending entry belongs to its first window; when that window is
        // gone before its first frame, the entry is written for the app's next shown window (which show() gave
        // none), not dropped with it, so the app keeps its entry, the client's argv0 in its Exec line
        let mut bed = bed!(true, []);
        let (root, apps) = ff_entries(&mut bed, "ff-handoff");
        bed.state.pending_entry_bound = Duration::from_secs(10);
        let first = ff_classed(&bed, b"ffhand\0FfHand\0");
        let second = ff_classed(&bed, b"ffhand\0FfHand\0");
        bed.client.map_window(first).unwrap();
        bed.client.map_window(second).unwrap();
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.x_events_only();
        assert_eq!(bed.state.pending_entries.len(), 1, "one pending entry");
        bed.client.destroy_window(first).unwrap();
        bed.settle();
        let path = apps.join("xwlbridge-FfHand.desktop");
        assert!(!path.exists(), "not before the second window's first frame");
        redirect(&bed, second);
        ff_draw(&bed, second);
        bed.settle();
        assert!(
            bed.state.windows[&second].frames >= 1,
            "the second window's first frame"
        );
        let entry = std::fs::read_to_string(&path).expect("the app's entry, for its second window");
        assert_eq!(bed.state.generated_writes, 1);
        let argv0 = std::env::args().next().unwrap();
        let name = std::path::Path::new(&argv0)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            entry.contains(" run ") && entry.contains(&name),
            "the Exec line runs the client's argv0 {argv0}: {entry}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v_firsthold (F3, the first-frame twin of v_retile; the completeness critic's probe made a test): a window
    /// maximised or fullscreen before its map at the size X already has (an Xt or Motif client, Wine's
    /// SW_SHOWMAXIMIZED at the work area, a kiosk at the monitor's size), drawn once right after its map, before the
    /// compositor's first configure is worked, and never again, shows that draw with the configure: the configure
    /// keeps X's size, so the client is asked for nothing and draws nothing more. The configure's state change
    /// restarted the first-frame hold with a fresh damage mark, which discarded the draw, so the first frame waited
    /// for FIRST_HOLD (250 ms; measured B 268.7 / 272.1 ms against GNOME's own Xwayland's 10.0 / 17.2). Plain and
    /// framed, against the same window opening normal; no time passes on the fake clock.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_window_opening_maximised_or_fullscreen_at_its_own_size_shows_its_first_draw_at_once() {
        for framed in [false, true] {
            for (name, rect, state) in [
                ("normal", (100i16, 100i16, 640u16, 400u16), ""),
                ("maximised", (0, 32, 1280, 688), "max"),
                ("fullscreen", (0, 0, 1280, 720), "full"),
            ] {
                let mut bed = if framed {
                    let Some(bed) = framed_bed(true) else {
                        return;
                    };
                    bed
                } else {
                    bed!(true, [])
                };
                use_fake_clock(&mut bed);
                set_sync_scale(&mut bed, 1);
                sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
                bed.state.announce_wm().unwrap();
                let atoms: Vec<u32> = match state {
                    "max" => vec![
                        bed.atom(b"_NET_WM_STATE_MAXIMIZED_VERT"),
                        bed.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
                    ],
                    "full" => vec![bed.atom(b"_NET_WM_STATE_FULLSCREEN")],
                    _ => vec![],
                };
                let case = format!("{} {name}", if framed { "framed" } else { "plain" });
                let w = bed.window(rect, false, &atoms);
                redirect(&bed, w);
                bed.client.sync().unwrap();
                bed.state.x.sync().unwrap();
                // shown, its initial commit flushed; the client draws at once, before the first configure is worked
                bed.turn();
                ff_draw(&bed, w);
                bed.settle();
                let s = &bed.state.windows[&w];
                assert_eq!(
                    (s.maximized, s.fullscreen),
                    (state == "max", state == "full"),
                    "{case}: the first configure's state"
                );
                assert_eq!(s.x_size(), (rect.2, rect.3), "{case}: X keeps its size");
                let buffers = buffer_commits(&bed, w);
                assert_eq!(
                    buffers.len(),
                    1,
                    "{case}: the first frame goes with the configure, no time passed: {buffers:?}"
                );
                if !state.is_empty() {
                    let size = (i32::from(rect.2), i32::from(rect.3));
                    assert_eq!(buffers[0], size, "{case}: the buffer is X's size");
                }
                assert!(!s.commit_hold.holding(), "{case}: no hold left");
                assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
            }
        }
    }

    /// v_firsthold's other side (v_retile's M3 guard): a configure before the first frame in a state the client
    /// did not ask for, at the size X keeps, still waits for a draw after it. Here the desktop maximises a window
    /// that asked for nothing and has the work area's size already: the client drew before it was told it is
    /// maximised (the bridge writes the state after that configure), so that draw is not committed in the new
    /// state; its redraw is the first frame.
    #[cfg(feature = "gnome")]
    #[test]
    fn a_state_the_client_did_not_ask_for_waits_for_a_draw_before_the_first_frame() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        use_fake_clock(&mut bed);
        set_sync_scale(&mut bed, 1);
        sync_features(&mut bed, &["initial-state", "state", "maximize-axes"]);
        bed.state.announce_wm().unwrap();
        bed.mutter.books().first_configure_maximized = true;
        let w = bed.window((0, 32, 1280, 688), false, &[]);
        redirect(&bed, w);
        bed.client.sync().unwrap();
        bed.state.x.sync().unwrap();
        bed.turn();
        ff_draw(&bed, w);
        bed.settle();
        let s = &bed.state.windows[&w];
        assert!(s.maximized, "the desktop's configure maximised it");
        assert_eq!(s.x_size(), (1280, 688), "X keeps its size");
        assert_eq!(
            buffer_commits(&bed, w),
            Vec::<(i32, i32)>::new(),
            "the draw made before the window was maximised is not its first frame"
        );
        ff_draw(&bed, w);
        bed.settle();
        assert_eq!(
            buffer_commits(&bed, w),
            vec![(1280, 688)],
            "the client's draw since is"
        );
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }
}
