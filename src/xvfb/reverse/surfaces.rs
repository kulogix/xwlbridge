//! The shown windows' `wl_surface`s, and the rules of mutter's that a
//! surface of ours must never break, because each one ends the one Wayland
//! connection every shown window is on.
//!
//! 1. **No surface number GNOME's own Xwayland is about to use**
//!    ([`Surfaces`]). mutter matches an X window of its own Xwayland
//!    with that window's `wl_surface` by the number in the window's
//!    `WL_SURFACE_ID` message. When that X message is handled before
//!    Xwayland's `wl_compositor.create_surface` is, the window waits in a
//!    table keyed by the bare number, and `meta_wayland_surface_create` hands
//!    the next `wl_surface` created with that number to it, whichever client
//!    created it (`meta_wayland_compositor_notify_surface_id`, mutter 50.1;
//!    there is no check that the surface is Xwayland's). A surface of ours
//!    taken that way has the Xwayland role, so the role we give it next is
//!    refused with "wl_surface@N already has a different role" (on
//!    `xdg_wm_base` for a window or a menu, on `wl_subcompositor` for a
//!    header or a shadow), which closes the connection, and GNOME's X window
//!    is left with our surface instead of its own. Every libwayland client
//!    numbers its objects from 1, reusing the last number it freed, so
//!    Xwayland's numbers stay below the most objects it ever had at once.
//!    Ours are kept above [`SURFACE_ID_FLOOR`] on mutter: the free numbers
//!    below it are held by empty placeholder regions for the connection's
//!    life.
//! 2. **No popup mutter dismisses** ([`popup_touches_parent`]). mutter
//!    dismisses an `xdg_popup` whose buffer neither overlaps nor touches its
//!    parent's ("Buggy client caused popup to be placed outside of parent
//!    window", `meta_wayland_xdg_popup_post_apply_state`), and that is fatal
//!    as soon as the popup has a popup of its own: a child made on it before
//!    its `popup_done` arrives is "Invalid popup parent window"
//!    (`xdg_surface.get_popup`), and a child that was set up before is
//!    "destroyed popup not top most popup" when the parent is dismissed
//!    (`on_parent_surface_unmapped`). X override-redirect windows go where
//!    their client puts them, so the bridge shows one only as a popup of a
//!    window it touches.
//! 3. **No popup left on a window that goes** ([`Rehome`]). A window's
//!    popups are destroyed before it (xdg-shell: children first), and a
//!    popup whose parent is destroyed under it is "destroyed popup not top
//!    most popup" too. Popups taken along with a window whose X windows are
//!    still up are shown again on another window of their client, but only
//!    once the window and everything on it is gone: shown again earlier,
//!    a submenu could be put on the very window that is going.

use wayland_client::protocol::{wl_compositor, wl_region, wl_surface};
use wayland_client::{Dispatch, Proxy, QueueHandle};
use x11rb::protocol::xproto::Window;

/// The lowest number a `wl_surface` of ours gets on mutter. GNOME's Xwayland
/// would need this many Wayland objects at once (each X window shown on its
/// desktop takes a surface and a few buffers and callbacks) for one of its
/// windows to wait on a number of ours (its highest number was 58 in a test
/// that mapped about 350 windows on it). The placeholders cost mutter 150 to 200
/// bytes each (a `wl_resource`, a `MetaWaylandRegion` and an empty
/// `MtkRegion`), well under 1 MB for all of them.
pub(super) const SURFACE_ID_FLOOR: u32 = 4096;

/// The highest floor `XWLBRIDGE_SURFACE_ID_FLOOR` may ask for (each number
/// below the floor is an object in both processes).
const SURFACE_ID_FLOOR_MAX: u32 = 1 << 16;

/// How many surfaces [`create_surface`] makes at most before it gives one
/// back below the floor (each one but the last was destroyed at once).
const FLOOR_TRIES: u32 = 4;

/// How the bridge's `wl_surface`s are made on this compositor (rule 1): each
/// one by [`Surfaces::create`], numbered at least [`Surfaces::floor`]. No
/// caller names the floor: it follows from the globals the compositor
/// announces, each of which the registry tells [`Surfaces::global`], so a
/// surface made anywhere (a window, a menu, a header, a shadow, the cursor, a
/// game's presentation, `-showscreen`'s root) is above it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Surfaces {
    /// The compositor announces `gtk_shell1`: it is mutter (or a fork).
    mutter: bool,
    /// The floor `XWLBRIDGE_SURFACE_ID_FLOOR` asks for, if it is set.
    asked: Option<u32>,
}

impl Surfaces {
    /// Before the compositor's globals are known; `env` is
    /// `XWLBRIDGE_SURFACE_ID_FLOOR` (a number up to 65536, 0 for none), which
    /// overrides what the globals say, for measurements. A value that is no
    /// number is not taken.
    pub(super) fn new(env: Option<&str>) -> Surfaces {
        let asked = env
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .and_then(|v| v.parse::<u32>().ok())
            .map(|f| f.min(SURFACE_ID_FLOOR_MAX));
        Surfaces {
            mutter: false,
            asked,
        }
    }

    /// The compositor announced the global `interface` (every
    /// `wl_registry.global` comes here, bound or not).
    pub(super) fn global(&mut self, interface: &str) {
        if interface == "gtk_shell1" {
            self.mutter = true;
        }
    }

    /// The lowest number a new surface of ours gets: [`SURFACE_ID_FLOOR`] on
    /// mutter (which announces `gtk_shell1`; mutter 50 has only Xwayland's
    /// `WL_SURFACE_ID` association), none elsewhere: compositors that give
    /// Xwayland `xwayland_shell_v1` (wlroots, KWin) pair its windows by a
    /// serial set on Xwayland's own surfaces, which no surface of another
    /// client can take. `XWLBRIDGE_SURFACE_ID_FLOOR` overrides it.
    pub(super) fn floor(&self) -> u32 {
        self.asked
            .unwrap_or(if self.mutter { SURFACE_ID_FLOOR } else { 0 })
    }

    /// A new `wl_surface` of ours on `compositor`, at least [`Self::floor`]
    /// ([`create_surface`]).
    pub(super) fn create<D, U>(
        &self,
        compositor: &wl_compositor::WlCompositor,
        qh: &QueueHandle<D>,
        data: U,
    ) -> wl_surface::WlSurface
    where
        D: Dispatch<wl_surface::WlSurface, U> + Dispatch<wl_region::WlRegion, ()> + 'static,
        U: Clone + Send + Sync + 'static,
    {
        create_surface(compositor, qh, data, self.floor(), || {})
    }
}

/// A new `wl_surface`, numbered at least `floor` (0: any number).
///
/// wayland-client gives a new object the lowest free number, so a probe
/// region shows where that is: below the floor, the region stays as a
/// placeholder (a dropped proxy is not destroyed, so the connection keeps it
/// and the number), and the next one is tried; at or above the floor, every
/// number below it is held, the probe is destroyed and the surface gets a
/// number above it. Numbers freed below the floor later (a seat's keyboard
/// made again) are filled the same way at the next surface. The first surface
/// on mutter makes the 4000-odd placeholders (about 48 KB of requests, once);
/// every later one costs one region made and destroyed.
///
/// The ping thread reads the same connection, and a `delete_id` it reads
/// frees its number at once, so a number below the floor can come free
/// between the probe and the surface (`between` stands for that moment, for
/// the tests). A surface that got such a number is destroyed before it has a
/// role (always a valid request) and another is made, so every surface is
/// above the floor; after [`FLOOR_TRIES`] the last one is kept, with a
/// warning.
#[allow(clippy::disallowed_methods)] // the one place surfaces are made
fn create_surface<D, U>(
    compositor: &wl_compositor::WlCompositor,
    qh: &QueueHandle<D>,
    data: U,
    floor: u32,
    mut between: impl FnMut(),
) -> wl_surface::WlSurface
where
    D: Dispatch<wl_surface::WlSurface, U> + Dispatch<wl_region::WlRegion, ()> + 'static,
    U: Clone + Send + Sync + 'static,
{
    let mut tries = 0;
    loop {
        hold_below(compositor, qh, floor);
        between();
        let surface = compositor.create_surface(qh, data.clone());
        let id = surface.id().protocol_id();
        tries += 1;
        // (0: the connection is gone, nothing is sent any more)
        if id >= floor || id == 0 {
            return surface;
        }
        if tries == FLOOR_TRIES {
            crate::warning!(
                "-showwindows: a surface of ours is numbered {id}, below {floor}: mutter may give it to its own Xwayland"
            );
            return surface;
        }
        crate::vlog!(
            "-showwindows: number {id} came free below {floor} as a surface was made: that surface is destroyed and another made"
        );
        surface.destroy();
    }
}

/// Holds every free number below `floor` with an empty placeholder region
/// (see [`create_surface`]).
fn hold_below<D>(compositor: &wl_compositor::WlCompositor, qh: &QueueHandle<D>, floor: u32)
where
    D: Dispatch<wl_region::WlRegion, ()> + 'static,
{
    for _ in 0..floor {
        let probe = compositor.create_region(qh, ());
        let id = probe.id().protocol_id();
        if id == 0 {
            break; // the connection is gone: nothing is sent any more
        }
        if id >= floor {
            probe.destroy();
            break;
        }
        // below the floor: kept for the connection's life (not destroyed)
    }
}

/// Whether mutter keeps a popup at `popup` (x, y, width, height, in its
/// parent's surface coordinates, logical pixels) on a parent whose surface is
/// `parent` (width, height) logical pixels: their rectangles overlap or share
/// an edge (`mtk_rectangle_overlap` || `mtk_rectangle_is_adjacent_to`, the
/// test of `meta_wayland_xdg_popup_post_apply_state`). A popup that fails it
/// is dismissed at its commit.
pub(super) fn popup_touches_parent(popup: (i32, i32, i32, i32), parent: (i32, i32)) -> bool {
    let (x1, y1) = (popup.0, popup.1);
    let (x2, y2) = (popup.0 + popup.2, popup.1 + popup.3);
    let (ox1, oy1, ox2, oy2) = (0, 0, parent.0, parent.1);
    let overlap = !(x2 <= ox1 || ox2 <= x1 || y2 <= oy1 || oy2 <= y1);
    let adjacent = ((x1 == ox2 || x2 == ox1) && !(y2 <= oy1 || y1 >= oy2))
        || ((y1 == oy2 || y2 == oy1) && !(x2 <= ox1 || x1 >= ox2));
    overlap || adjacent
}

/// The popups that hides took along with the windows they were on, to be
/// shown again on another parent once the outermost hide is done (rule 3).
///
/// Hides nest: a window's popups are hidden before it, and theirs before
/// them. A popup shown again while a window that this hide takes is still
/// shown could be put on that window (its client's other windows are its
/// candidate parents), whose destruction then leaves a popup under it.
#[derive(Debug, Default)]
pub(super) struct Rehome {
    /// How many hides are under way.
    depth: u32,
    /// What they took, parents before the popups that were on them.
    queue: Vec<Window>,
}

impl Rehome {
    /// A hide begins.
    pub(super) fn begin(&mut self) {
        self.depth += 1;
    }

    /// The hide begun last is done, and `back` are the popups it took off
    /// its window: they come back before the popups that were on them,
    /// which their own hides took. The popups to show again now, in that
    /// order: none while an outer hide is still under way.
    #[must_use]
    pub(super) fn end(&mut self, back: impl IntoIterator<Item = Window>) -> Vec<Window> {
        self.queue.splice(0..0, back);
        self.depth = self.depth.saturating_sub(1);
        if self.depth == 0 {
            std::mem::take(&mut self.queue)
        } else {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use wayland_client::protocol::{wl_compositor, wl_region, wl_registry, wl_surface};
    use wayland_client::{Connection, EventQueue, Proxy, delegate_noop};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    use super::*;

    struct Client;
    delegate_noop!(Client: ignore wl_registry::WlRegistry);
    delegate_noop!(Client: ignore wl_compositor::WlCompositor);
    delegate_noop!(Client: ignore wl_region::WlRegion);
    delegate_noop!(Client: ignore wl_surface::WlSurface);
    delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(Client: ignore xdg_surface::XdgSurface);
    delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);

    /// A compositor end that keeps mutter's surface association table: an X
    /// window of GNOME's own Xwayland waits on each number in `waiting`, and
    /// the first `wl_surface` created with such a number, by this client,
    /// gets the Xwayland role (`meta_wayland_compositor_notify_surface_id`).
    /// A role request on such a surface is the protocol error that ends the
    /// connection, as mutter answers it.
    struct Mutter {
        sock: UnixStream,
        compositor: u32,
        wm_base: u32,
        waiting: HashSet<u32>,
        taken: HashSet<u32>,
        /// Live objects, by number: their interface's name.
        objects: HashMap<u32, &'static str>,
        errors: Vec<String>,
        pending: Vec<u8>,
    }

    impl Mutter {
        /// Reads and handles every request that reached it.
        fn pump(&mut self, conn: &Connection) {
            conn.flush().expect("the connection is alive");
            let mut buf = [0u8; 65536];
            loop {
                match self.sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("read: {e}"),
                }
            }
            let word = |b: &[u8], at: usize| u32::from_ne_bytes(b[at..at + 4].try_into().unwrap());
            let mut at = 0;
            let all = std::mem::take(&mut self.pending);
            while at + 8 <= all.len() {
                let (id, w) = (word(&all, at), word(&all, at + 4));
                let (size, opcode) = ((w >> 16) as usize, w & 0xffff);
                let arg = |i: usize| word(&all, at + 8 + 4 * i);
                match (id, opcode) {
                    (c, 0) if c == self.compositor => {
                        let new = arg(0);
                        self.objects.insert(new, "wl_surface");
                        if self.waiting.remove(&new) {
                            self.taken.insert(new);
                        }
                    }
                    (c, 1) if c == self.compositor => {
                        self.objects.insert(arg(0), "wl_region");
                    }
                    (b, 2) if b == self.wm_base => {
                        let surface = arg(1);
                        if self.taken.contains(&surface) {
                            self.errors
                                .push(format!("wl_surface@{surface} already has a different role"));
                        }
                    }
                    (o, 0)
                        if matches!(self.objects.get(&o), Some(&"wl_region" | &"wl_surface")) =>
                    {
                        // wl_region.destroy, wl_surface.destroy: mutter
                        // frees the number
                        self.objects.remove(&o);
                        self.delete_id(o);
                    }
                    _ => {}
                }
                at += size;
            }
        }

        /// `wl_display.delete_id(id)`, as libwayland-server sends it.
        fn delete_id(&mut self, id: u32) {
            let mut ev = Vec::new();
            ev.extend_from_slice(&1u32.to_ne_bytes());
            ev.extend_from_slice(&((12u32 << 16) | 1).to_ne_bytes());
            ev.extend_from_slice(&id.to_ne_bytes());
            self.sock.write_all(&ev).unwrap();
        }
    }

    /// A client connection, its globals bound, and the compositor end above
    /// it.
    fn connect(
        waiting: impl IntoIterator<Item = u32>,
    ) -> (
        Connection,
        EventQueue<Client>,
        wl_compositor::WlCompositor,
        xdg_wm_base::XdgWmBase,
        Mutter,
    ) {
        let (client, server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<Client>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let compositor = registry.bind::<wl_compositor::WlCompositor, _, _>(1, 4, &qh, ());
        let wm_base = registry.bind::<xdg_wm_base::XdgWmBase, _, _>(2, 2, &qh, ());
        let mutter = Mutter {
            sock: server,
            compositor: compositor.id().protocol_id(),
            wm_base: wm_base.id().protocol_id(),
            waiting: waiting.into_iter().collect(),
            taken: HashSet::new(),
            objects: HashMap::new(),
            errors: Vec::new(),
            pending: Vec::new(),
        };
        (conn, queue, compositor, wm_base, mutter)
    }

    /// Reads what the compositor end sent (delete_id) and dispatches it.
    fn receive(conn: &Connection, queue: &mut EventQueue<Client>) {
        if let Some(guard) = conn.prepare_read() {
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut Client).unwrap();
    }

    /// A shown window's surface and its xdg role, as `show` makes them.
    fn show(
        compositor: &wl_compositor::WlCompositor,
        wm_base: &xdg_wm_base::XdgWmBase,
        qh: &QueueHandle<Client>,
        floor: u32,
    ) -> (wl_surface::WlSurface, xdg_surface::XdgSurface) {
        let surface = create_surface(compositor, qh, (), floor, || {});
        let xdg = wm_base.get_xdg_surface(&surface, qh, ());
        (surface, xdg)
    }

    #[test]
    fn mutter_finds_the_floor_by_its_gtk_shell_and_the_variable_overrides_it() {
        // as the registry tells the globals, in any order
        let seen = |env: Option<&str>, globals: &[&str]| {
            let mut s = Surfaces::new(env);
            for g in globals {
                s.global(g);
            }
            s.floor()
        };
        let mutter = ["wl_compositor", "gtk_shell1", "xdg_wm_base"];
        let other = ["wl_compositor", "xdg_wm_base", "xwayland_shell_v1"];
        assert_eq!(seen(None, &mutter), SURFACE_ID_FLOOR);
        assert_eq!(
            seen(None, &["gtk_shell1", "wl_compositor"]),
            SURFACE_ID_FLOOR
        );
        assert_eq!(seen(None, &other), 0);
        assert_eq!(seen(None, &[]), 0, "nothing heard yet");
        assert_eq!(seen(Some("0"), &mutter), 0);
        assert_eq!(seen(Some("64"), &other), 64);
        assert_eq!(seen(Some(" "), &mutter), SURFACE_ID_FLOOR);
        assert_eq!(seen(Some("many"), &mutter), SURFACE_ID_FLOOR);
        assert_eq!(seen(Some("-1"), &other), 0);
        // not a billion placeholders
        assert_eq!(seen(Some("1000000000"), &mutter), SURFACE_ID_FLOOR_MAX);
    }

    #[test]
    fn a_surface_of_ours_never_takes_a_number_gnomes_xwayland_waits_on() {
        // GNOME's Xwayland has a window waiting on every number it could
        // have used so far (fewer objects than the floor): without the
        // floor, our very first surface is taken (in the field it was a
        // header's surface, wl_surface@37, refused by wl_subcompositor)
        let floor = 256;
        let (conn, mut queue, compositor, wm_base, mut mutter) = connect(1..floor);
        let qh = queue.handle();
        let mut shown = Vec::new();
        for round in 0..3 {
            for _ in 0..5 {
                let (s, x) = show(&compositor, &wm_base, &qh, floor);
                assert!(s.id().protocol_id() >= floor, "surface {:?}", s.id());
                shown.push((s, x));
            }
            mutter.pump(&conn);
            receive(&conn, &mut queue);
            assert_eq!(mutter.errors, Vec::<String>::new(), "round {round}");
            // windows go away and come back: their numbers are reused
            for (s, x) in shown.drain(..) {
                x.destroy();
                s.destroy();
            }
        }
        assert!(mutter.taken.is_empty(), "taken: {:?}", mutter.taken);
    }

    #[test]
    fn without_the_floor_mutter_hands_our_surface_to_its_xwayland() {
        // the same table with no floor: what 0.3.0 did, the error of the
        // field (and the proof that the model above can fail)
        let (conn, queue, compositor, wm_base, mut mutter) = connect(1..256);
        let qh = queue.handle();
        let (_s, _x) = show(&compositor, &wm_base, &qh, 0);
        mutter.pump(&conn);
        assert_eq!(mutter.errors.len(), 1, "{:?}", mutter.errors);
        assert!(mutter.errors[0].ends_with("already has a different role"));
    }

    #[test]
    fn a_number_freed_below_the_floor_is_filled_before_the_next_surface() {
        // an object made before the first surface (a seat's keyboard) and
        // destroyed later frees a number below the floor; the next surface
        // must not get it
        let floor = 64;
        let (conn, mut queue, compositor, wm_base, mut mutter) = connect([]);
        let qh = queue.handle();
        let early = compositor.create_region(&qh, ());
        let low = early.id().protocol_id();
        assert!(low < floor);
        let (first, _x) = show(&compositor, &wm_base, &qh, floor);
        assert!(first.id().protocol_id() >= floor);
        early.destroy();
        mutter.pump(&conn);
        receive(&conn, &mut queue);
        // the number is free again: the next object would get it
        let probe = compositor.create_region(&qh, ());
        assert_eq!(probe.id().protocol_id(), low, "freed by delete_id");
        probe.destroy();
        mutter.pump(&conn);
        receive(&conn, &mut queue);
        mutter.waiting.insert(low);
        let (second, _y) = show(&compositor, &wm_base, &qh, floor);
        assert!(
            second.id().protocol_id() >= floor,
            "{:?} took the freed number",
            second.id()
        );
        mutter.pump(&conn);
        assert_eq!(mutter.errors, Vec::<String>::new());
    }

    #[test]
    fn a_number_freed_as_a_surface_is_made_is_not_the_surfaces() {
        // the ping thread reads the connection too, and the delete_id it
        // reads frees a number at once: one freed below the floor between
        // the probe and the surface would be the surface's (`between`)
        let floor = 64;
        let (conn, mut queue, compositor, wm_base, mut mutter) = connect([]);
        let qh = queue.handle();
        let early = compositor.create_region(&qh, ());
        let low = early.id().protocol_id();
        let (_first, _x) = show(&compositor, &wm_base, &qh, floor);
        early.destroy();
        mutter.pump(&conn);
        // GNOME's Xwayland waits on that number now; its delete_id is on
        // the way, not read yet
        mutter.waiting.insert(low);
        let mut calls = 0;
        let surface = create_surface(&compositor, &qh, (), floor, || {
            calls += 1;
            if calls == 1 {
                receive(&conn, &mut queue);
            }
        });
        assert!(calls >= 2, "made again");
        assert!(
            surface.id().protocol_id() >= floor,
            "{:?} took the number freed in between",
            surface.id()
        );
        let _xdg = wm_base.get_xdg_surface(&surface, &qh, ());
        mutter.pump(&conn);
        assert_eq!(mutter.errors, Vec::<String>::new());
        // the one that got it was made and destroyed with no role
        assert!(mutter.taken.contains(&low));
        assert_eq!(mutter.objects.get(&low), None);
    }

    #[test]
    fn the_probe_leaves_no_region_behind() {
        // after the first surface, each one costs a region made and
        // destroyed: the regions mutter holds stay the placeholders
        let floor = 64;
        let (conn, mut queue, compositor, wm_base, mut mutter) = connect([]);
        let qh = queue.handle();
        let regions = |m: &Mutter| m.objects.values().filter(|k| **k == "wl_region").count();
        let mut shown = vec![show(&compositor, &wm_base, &qh, floor)];
        mutter.pump(&conn);
        receive(&conn, &mut queue);
        let held = regions(&mutter);
        assert!(held > 0 && held < floor as usize, "{held} placeholders");
        for _ in 0..10 {
            shown.push(show(&compositor, &wm_base, &qh, floor));
            mutter.pump(&conn);
            receive(&conn, &mut queue);
        }
        assert_eq!(regions(&mutter), held);
    }

    #[test]
    fn a_dead_connection_makes_no_endless_placeholders() {
        let (client, server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<Client>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let compositor = registry.bind::<wl_compositor::WlCompositor, _, _>(1, 4, &qh, ());
        drop(server);
        // the protocol error a dead compositor end gives on the next read
        let _ = conn.flush();
        let _ = conn.prepare_read().map(|g| g.read());
        // returns (with an inert surface) instead of looping
        let _ = create_surface(&compositor, &qh, (), SURFACE_ID_FLOOR, || {});
    }

    #[test]
    fn popups_are_kept_where_mutter_keeps_them() {
        let parent = (300, 200);
        // inside, crossing an edge, sharing an edge, sharing a corner only
        assert!(popup_touches_parent((10, 10, 50, 50), parent));
        assert!(popup_touches_parent((-20, 190, 50, 50), parent));
        assert!(
            popup_touches_parent((300, 20, 50, 50), parent),
            "right edge"
        );
        assert!(popup_touches_parent((-50, 20, 50, 50), parent), "left edge");
        assert!(
            popup_touches_parent((20, 200, 50, 50), parent),
            "bottom edge"
        );
        assert!(popup_touches_parent((20, -50, 50, 50), parent), "top edge");
        assert!(
            !popup_touches_parent((300, 200, 50, 50), parent),
            "corner only"
        );
        assert!(
            !popup_touches_parent((-50, -50, 50, 50), parent),
            "corner only"
        );
        // apart: a menu its client placed 210 px left of and 76 px above
        // its parent (the window had been placed elsewhere by the desktop)
        assert!(!popup_touches_parent((-210, -76, 122, 92), (232, 172)));
        assert!(!popup_touches_parent((301, 20, 50, 50), parent));
        assert!(!popup_touches_parent((20, 201, 50, 50), parent));
    }

    #[test]
    fn popups_a_hide_took_come_back_only_once_the_outermost_hide_is_done() {
        // a window W with a menu M on it and a submenu S on M: hide(W)
        // hides M first, and hide(M) hides S first
        const M: Window = 0x400001;
        const S: Window = 0x400002;
        let mut r = Rehome::default();
        r.begin(); // W
        r.begin(); // M
        r.begin(); // S
        assert_eq!(r.end([]), Vec::<Window>::new(), "nothing was on S");
        // M is gone, W is not: S shown again now could be put on W (a window
        // of its client), and W's destruction would then leave it under W
        // ("destroyed popup not top most popup", what 0.3.0 did)
        assert_eq!(r.end([S]), Vec::<Window>::new(), "W is still shown");
        assert_eq!(r.end([M]), vec![M, S], "the menu before its submenu");
        // done: nothing is left over for the next hide
        r.begin();
        assert_eq!(r.end([]), Vec::<Window>::new());
    }

    #[test]
    fn two_menus_of_a_window_come_back_in_its_order_before_the_popups_on_them() {
        // W has two menus (newest first, as `hide_one` returns them) and the
        // older one a submenu
        let (newer, older, sub) = (0x10, 0x11, 0x12);
        let mut r = Rehome::default();
        r.begin(); // W
        r.begin(); // newer
        assert!(r.end([]).is_empty());
        r.begin(); // older
        r.begin(); // sub
        assert!(r.end([]).is_empty());
        assert!(r.end([sub]).is_empty());
        assert_eq!(r.end([newer, older]), vec![newer, older, sub]);
    }

    #[test]
    fn a_popup_moved_to_another_parent_comes_back_before_its_submenu() {
        // keep_popups_on: a menu P its parent shrank away from is hidden
        // (its submenu S with it) and shown again where it fits, then S
        let (p, s) = (0x20, 0x21);
        let mut r = Rehome::default();
        r.begin(); // keep_popups_on
        r.begin(); // hide(P)
        r.begin(); // hide(S)
        assert!(r.end([]).is_empty());
        assert!(r.end([s]).is_empty(), "keep_popups_on is still under way");
        assert_eq!(r.end([p]), vec![p, s]);
    }
}
