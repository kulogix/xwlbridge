//! An X client's confining pointer grab (`GrabPointer` with `confine_to`) on
//! the desktop's pointer, through `zwp_confined_pointer_v1`: with a visible
//! cursor the desktop's pointer stays in the confine window, as GNOME's own
//! Xwayland confines it (to the whole surface there; here to the confine
//! window's rectangle, decision D6). A hidden cursor keeps the existing
//! relative mode (`State::motion`, `record::confining_grab`).

use std::collections::HashMap;

use wayland_client::{Connection as WlConnection, Dispatch, QueueHandle};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_confined_pointer_v1, zwp_pointer_constraints_v1,
};
use x11rb::protocol::xproto::{ConnectionExt as _, Window};

use super::super::wmfacts::{Fact, What};
use super::{Role, State};

/// An X client's active pointer grab that confines the pointer to a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConfineGrab {
    /// The grab window the request named.
    pub window: Window,
    /// The window the pointer is confined to (`confine_to`).
    pub confine_to: Window,
    /// The master pointer it holds: the client's ClientPointer.
    pub device: u16,
    /// The X request time (RECORD's FromClientTime).
    pub time: u32,
    /// The windows it hangs on, those of both (`State::grab_windows`).
    pub on: Vec<Window>,
}

/// The active confining pointer grabs, one per client (a later grab by the
/// same client replaces the earlier one, as in X).
#[derive(Clone, Debug, Default)]
pub(super) struct Confines {
    grabs: HashMap<u32, ConfineGrab>,
}

impl Confines {
    fn set(&mut self, client: u32, grab: ConfineGrab) -> Option<ConfineGrab> {
        self.grabs.insert(client, grab)
    }

    fn remove(&mut self, client: u32) -> Option<ConfineGrab> {
        self.grabs.remove(&client)
    }

    /// The clients whose grab hangs on `w`.
    fn at(&self, w: Window) -> impl Iterator<Item = u32> + '_ {
        self.grabs
            .iter()
            .filter(move |(_, g)| g.on.contains(&w))
            .map(|(c, _)| *c)
    }

    /// The clients other than `client` whose grab is on master `device`.
    fn others_on(&self, client: u32, device: u16) -> Vec<u32> {
        self.grabs
            .iter()
            .filter(|(c, g)| **c != client && g.device == device)
            .map(|(c, _)| *c)
            .collect()
    }

    fn clear(&mut self) -> Vec<ConfineGrab> {
        self.grabs.drain().map(|(_, g)| g).collect()
    }

    fn values(&self) -> impl Iterator<Item = &ConfineGrab> + '_ {
        self.grabs.values()
    }
}

/// A `zwp_confined_pointer_v1` in force: the shown window it is on and the
/// surface-local logical region it keeps the pointer in.
pub(super) struct Confined {
    pointer: zwp_confined_pointer_v1::ZwpConfinedPointerV1,
    window: Window,
    region: (i32, i32, i32, i32),
}

/// The confine window's root rectangle intersected with the target's content
/// rectangle, in the target surface's local logical coordinates, rounded
/// inward so no X pixel outside the confine window is reachable. None when
/// the intersection is empty (or rounds to nothing).
fn confine_region(
    confine: (i32, i32, i32, i32),
    target: (i32, i32, i32, i32),
    content_origin: (i32, i32),
    scale: u32,
) -> Option<(i32, i32, i32, i32)> {
    let (cx0, cy0) = (confine.0.max(target.0), confine.1.max(target.1));
    let (cx1, cy1) = (
        (confine.0 + confine.2).min(target.0 + target.2),
        (confine.1 + confine.3).min(target.1 + target.3),
    );
    if cx1 <= cx0 || cy1 <= cy0 {
        return None;
    }
    let s = i32::try_from(scale).unwrap_or(1).max(1);
    let up = |v: i32| -((-v).div_euclid(s));
    let down = |v: i32| v.div_euclid(s);
    let x0 = up(cx0 - target.0) + content_origin.0;
    let y0 = up(cy0 - target.1) + content_origin.1;
    let x1 = down(cx1 - target.0) + content_origin.0;
    let y1 = down(cy1 - target.1) + content_origin.1;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

impl State {
    /// One fact a client asked of the window manager: a successful confining
    /// `GrabPointer` starts (or replaces) the client's, a grab without
    /// `confine_to`, an ungrab or the client's end stops it.
    pub(super) fn confine_grab_fact(&mut self, f: &Fact) {
        match &f.what {
            What::GrabPointer {
                window,
                confine_to,
                status,
                ..
            } => {
                if *status != 0 || (*confine_to == 0 && self.confines.grabs.is_empty()) {
                    return;
                }
                let device = if self.core_grab_reverse(f.client, *window) {
                    self.devs.pointer
                } else {
                    super::coreroute::CORE_POINTER
                };
                self.confines_taken(f.client, device);
                if *confine_to != 0 {
                    let mut on = self.grab_windows(*window);
                    if confine_to != window {
                        on.extend(self.grab_windows(*confine_to));
                    }
                    let grab = ConfineGrab {
                        window: *window,
                        confine_to: *confine_to,
                        device,
                        time: f.time,
                        on,
                    };
                    self.confines.set(f.client, grab);
                    // (over already?)
                    self.confine_asked(f.client);
                } else {
                    self.confines.remove(f.client);
                }
            }
            // (a client's own core grab would have refused it)
            What::XiGrabDevice {
                deviceid,
                status: 0,
                ..
            } => self.confines_taken(x11rb::NONE, *deviceid),
            What::UngrabPointer { .. } | What::ClientGone => {
                self.confines.remove(f.client);
            }
            _ => return,
        }
        self.update_confine();
    }

    /// RECORD stopped (or started afresh): what it saw before is unknown, so
    /// no grab of that time confines the pointer any more.
    pub(super) fn confine_grabs_clear(&mut self, reason: &str) {
        if !self.confines.clear().is_empty() {
            crate::vlog!("-showwindows: pointer confinement ended: {reason}");
        }
        self.destroy_confined();
    }

    /// Asks the X server for the grabs that hang on `w` (None: for all of
    /// them), and ends those that are over there (`grabend`); whether any was.
    pub(super) fn confines_asked(&mut self, w: Option<Window>) -> bool {
        let asked: Vec<u32> = match w {
            Some(w) => self.confines.at(w).collect(),
            None => self.confines.grabs.keys().copied().collect(),
        };
        let mut any = false;
        for client in asked {
            any |= self.confine_asked(client);
        }
        any
    }

    fn confine_asked(&mut self, client: u32) -> bool {
        let over = self
            .confines
            .grabs
            .get(&client)
            .is_some_and(|g| self.grab_over(g.device, &[g.window, g.confine_to]));
        if over {
            self.confine_over(client);
        }
        over
    }

    /// `client` got master `device`, which one client at a time can have: the
    /// others' grabs there are over.
    fn confines_taken(&mut self, client: u32, device: u16) {
        for c in self.confines.others_on(client, device) {
            self.confine_over(c);
        }
    }

    fn confine_over(&mut self, client: u32) {
        let Some(g) = self.confines.remove(client) else {
            return;
        };
        crate::xvfb::record::confining_grab_over(client, g.time);
        crate::vlog!(
            "-showwindows: the X server ended {client:#x}'s confining grab on {:#x}",
            g.confine_to
        );
    }

    /// The shown window `w` is about to go: end the grabs X ended with it,
    /// and a confinement on its surface before the surface is destroyed.
    pub(super) fn confine_window_hiding(&mut self, w: Window) {
        self.confines_asked(Some(w));
        if self.confined.as_ref().is_some_and(|c| c.window == w) {
            self.destroy_confined();
        }
    }

    /// A configure of `w` (the target, or a window a grab hangs on): X ends a
    /// grab whose confine window has no part left to see, and the region may
    /// have changed, so the confinement is worked out again.
    pub(super) fn confine_configured(&mut self, w: Window) {
        if self.confined.as_ref().is_some_and(|c| c.window == w)
            || self.confines.at(w).next().is_some()
        {
            self.confines_asked(Some(w));
            self.update_confine();
        }
    }

    /// The shown window a confine window confines: itself if it is shown, its
    /// nearest shown ancestor, or (a direct child of the root, Wine's clip
    /// window) the shown toplevel whose rectangle contains its centre.
    fn confine_target(&self, confine: Window) -> Option<Window> {
        let mut cur = confine;
        let mut root_child = None;
        for _ in 0..64 {
            if let Some(s) = self.windows.get(&cur) {
                match &s.role {
                    Role::Toplevel(_) | Role::Screen { .. } => return Some(cur),
                    Role::Popup { parent, .. } => {
                        cur = *parent;
                        continue;
                    }
                }
            }
            if cur == self.root {
                return None;
            }
            let tree = self.x.query_tree(cur).ok()?.reply().ok()?;
            if tree.parent == 0 || tree.parent == cur {
                return None;
            }
            if tree.parent == self.root {
                root_child = Some(cur);
                break;
            }
            cur = tree.parent;
        }
        let centre = self.window_centre(root_child?)?;
        self.shown_toplevel_at(centre)
    }

    /// The root position of `w`'s centre.
    fn window_centre(&self, w: Window) -> Option<(i32, i32)> {
        let (x, y, width, height) = self.window_root_rect(w)?;
        Some((x + width / 2, y + height / 2))
    }

    /// `w`'s rectangle on the root: TranslateCoordinates and GetGeometry.
    fn window_root_rect(&self, w: Window) -> Option<(i32, i32, i32, i32)> {
        let geom = self.x.get_geometry(w).ok()?.reply().ok()?;
        let pos = self
            .x
            .translate_coordinates(w, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((
            i32::from(pos.dst_x),
            i32::from(pos.dst_y),
            i32::from(geom.width),
            i32::from(geom.height),
        ))
    }

    /// The shown toplevel whose content rectangle holds root point `p`.
    fn shown_toplevel_at(&self, p: (i32, i32)) -> Option<Window> {
        self.windows
            .iter()
            .filter(|(_, s)| matches!(s.role, Role::Toplevel(_)))
            .find(|(_, s)| {
                let (x, y) = (i32::from(s.x), i32::from(s.y));
                let (w, h) = (i32::from(s.width), i32::from(s.height));
                p.0 >= x && p.0 < x + w && p.1 >= y && p.1 < y + h
            })
            .map(|(w, _)| *w)
    }

    /// The confinement the current input calls for: the target window and the
    /// surface-local logical region. None: the pointer is not on a confined
    /// target, the cursor is hidden, a lock is held, or no grab targets it.
    fn desired_confine(&self) -> Option<(Window, (i32, i32, i32, i32))> {
        let on = self.pointer_on?;
        if self.cursor.as_ref().is_none_or(|c| c.blank) || self.lock.is_some() {
            return None;
        }
        for g in self.confines.values() {
            let Some(target) = self.confine_target(g.confine_to) else {
                continue;
            };
            if target != on {
                continue;
            }
            let Some(s) = self.windows.get(&target) else {
                continue;
            };
            let Some(confine) = self.window_root_rect(g.confine_to) else {
                continue;
            };
            let content = (
                i32::from(s.x),
                i32::from(s.y),
                i32::from(s.width),
                i32::from(s.height),
            );
            let Some(region) =
                confine_region(confine, content, s.frame.content_origin(), self.scale())
            else {
                continue;
            };
            return Some((target, region));
        }
        None
    }

    /// Works out the confinement from the current input, making, replacing or
    /// destroying the `zwp_confined_pointer_v1` as needed.
    pub(super) fn update_confine(&mut self) {
        let want = self.desired_confine();
        match (self.confined.as_ref(), want) {
            (Some(c), Some((target, region))) if c.window == target && c.region == region => {}
            (None, None) => {}
            _ => {
                self.destroy_confined();
                if let Some((target, region)) = want {
                    self.create_confined(target, region);
                }
            }
        }
    }

    fn create_confined(&mut self, target: Window, region: (i32, i32, i32, i32)) {
        let (Some(constraints), Some(compositor), Some(pointer), Some(surface)) = (
            self.constraints.clone(),
            self.compositor.clone(),
            self.pointer.clone(),
            self.windows.get(&target).map(|s| s.surface.clone()),
        ) else {
            return;
        };
        let wl_region = compositor.create_region(&self.qh, ());
        wl_region.add(region.0, region.1, region.2, region.3);
        let pointer = constraints.confine_pointer(
            &surface,
            &pointer,
            Some(&wl_region),
            zwp_pointer_constraints_v1::Lifetime::Persistent,
            &self.qh,
            (),
        );
        wl_region.destroy();
        self.confined = Some(Confined {
            pointer,
            window: target,
            region,
        });
        crate::vlog!(
            "-showwindows: {target:#x} pointer confined to {}x{}+{}+{} (surface-local logical)",
            region.2,
            region.3,
            region.0,
            region.1
        );
    }

    fn destroy_confined(&mut self) {
        let Some(c) = self.confined.take() else {
            return;
        };
        c.pointer.destroy();
        crate::vlog!("-showwindows: {:#x} pointer confinement released", c.window);
    }
}

impl Dispatch<zwp_confined_pointer_v1::ZwpConfinedPointerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwp_confined_pointer_v1::ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => {
                crate::vlog!("-showwindows: the compositor confined the pointer");
            }
            zwp_confined_pointer_v1::Event::Unconfined => {
                crate::vlog!("-showwindows: the compositor released the pointer's confinement");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use wayland_client::Proxy as _;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus,
        WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::CursorImage;
    use super::super::testbed::Bed;
    use super::*;

    pub(in crate::xvfb::reverse) fn grab_fact(
        client: u32,
        window: Window,
        confine_to: Window,
        status: u8,
    ) -> Fact {
        Fact {
            client,
            time: 1,
            what: What::GrabPointer {
                window,
                owner_events: false,
                event_mask: 0,
                pointer_mode: 1,
                keyboard_mode: 1,
                confine_to,
                cursor: 0,
                grab_time: 1,
                status,
            },
        }
    }

    fn visible_cursor(bed: &mut Bed, w: Window) {
        let surface = bed.state.windows[&w].surface.clone();
        bed.state.cursor = Some(CursorImage {
            surface,
            buffer: None,
            hot: (0, 0),
            scale: 1,
            image: None,
            serial: 1,
            blank: false,
        });
    }

    /// The client's confining grab, made in X too, as the bridge asks the X
    /// server for it.
    fn confine_to(bed: &mut Bed, client: u32, window: Window, confine_to: Window) {
        held(bed, client, window, confine_to);
        bed.settle();
    }

    pub(in crate::xvfb::reverse) fn held(bed: &mut Bed, client: u32, window: Window, to: Window) {
        grab_in_x(&bed.client, window, to);
        bed.state
            .confine_grab_fact(&grab_fact(client, window, to, 0));
    }

    fn grab_in_x(c: &RustConnection, window: Window, to: Window) {
        let (none, how) = (EventMask::NO_EVENT, GrabMode::ASYNC);
        let r = c.grab_pointer(false, window, none, how, how, to, x11rb::NONE, 0u32);
        assert_eq!(r.unwrap().reply().unwrap().status, GrabStatus::SUCCESS);
    }

    #[test]
    fn a_confining_grab_keeps_the_visible_pointer_in_the_windows_content() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        // a framed window: the content starts inside the surface
        bed.state.windows.get_mut(&w).unwrap().frame = crate::xvfb::decor::FrameGeom::ADWAITA;
        let (ox, oy) = crate::xvfb::decor::FrameGeom::ADWAITA.content_origin();
        let surface = bed.state.windows[&w].surface.id().protocol_id();
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);

        confine_to(&mut bed, client, w, w);
        let books = bed.mutter.books();
        assert_eq!(books.confines.len(), 1);
        let c = &books.confines[0];
        assert_eq!(c.surface, surface);
        assert_eq!(c.lifetime, 2, "Persistent");
        assert_eq!(c.region, Some(vec![(ox, oy, 120, 90)]));
        drop(books);
        assert!(bed.state.confined.is_some());
    }

    #[test]
    fn a_failed_grab_confines_nothing() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        for status in 1..=4 {
            bed.state
                .confine_grab_fact(&grab_fact(client, w, w, status));
            bed.settle();
        }
        assert!(bed.mutter.books().confines.is_empty());
        assert!(bed.state.confined.is_none());
    }

    #[test]
    fn an_ungrab_destroys_the_confinement() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        confine_to(&mut bed, client, w, w);
        let id = bed
            .state
            .confined
            .as_ref()
            .unwrap()
            .pointer
            .id()
            .protocol_id();
        bed.state.confine_grab_fact(&Fact {
            client,
            time: 2,
            what: What::UngrabPointer { grab_time: 2 },
        });
        bed.settle();
        assert!(bed.state.confined.is_none());
        let books = bed.mutter.books();
        assert!(books.confined.is_empty());
        assert!(books.destroys.contains(&id));
        assert_eq!(books.errors, Vec::<String>::new());
    }

    #[test]
    fn hiding_the_cursor_destroys_the_confinement() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        confine_to(&mut bed, client, w, w);
        assert!(bed.state.confined.is_some());
        bed.state.cursor.as_mut().unwrap().blank = true;
        bed.state.update_confine();
        bed.settle();
        assert!(bed.state.confined.is_none());
        assert!(bed.mutter.books().confined.is_empty());
    }

    #[test]
    fn a_child_confine_window_uses_its_rectangle_inside_the_toplevel() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        let child = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                child,
                w,
                50,
                40,
                100,
                80,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.map_window(child).unwrap();
        bed.settle();
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        confine_to(&mut bed, client, w, child);
        let region = bed.mutter.books().confines[0].region.clone();
        assert_eq!(region, Some(vec![(50, 40, 100, 80)]));
        assert_eq!(
            bed.mutter.books().confines[0].surface,
            bed.state.windows[&w].surface.id().protocol_id()
        );

        // S = 2: the same X rectangle in logical pixels, odd edges inward
        assert_eq!(
            confine_region((70, 60, 100, 80), (20, 20, 300, 200), (0, 0), 2),
            Some((25, 20, 50, 40))
        );
        assert_eq!(
            confine_region((71, 61, 101, 81), (20, 20, 300, 200), (0, 0), 2),
            Some((26, 21, 50, 40)),
            "an X pixel past the edge is not reachable"
        );
    }

    #[test]
    fn a_root_child_clip_window_targets_the_toplevel_under_it_and_its_unmap_ends_it() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 300, 200), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        // Wine's ClipCursor: an InputOnly child of the root over the window
        let clip = bed.client.generate_id().unwrap();
        bed.client
            .create_window(
                0,
                clip,
                bed.root,
                60,
                60,
                50,
                50,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        bed.client.map_window(clip).unwrap();
        bed.settle();
        assert!(!bed.state.windows.contains_key(&clip));
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        confine_to(&mut bed, client, w, clip);
        assert_eq!(
            bed.mutter.books().confines[0].surface,
            bed.state.windows[&w].surface.id().protocol_id(),
            "the clip window's toplevel holds the confinement"
        );
        assert_eq!(
            bed.mutter.books().confines[0].region,
            Some(vec![(40, 40, 50, 50)])
        );
        bed.client.unmap_window(clip).unwrap();
        bed.settle();
        assert!(bed.state.confined.is_none());
        assert!(bed.mutter.books().confined.is_empty());
        assert_eq!(bed.mutter.books().errors, Vec::<String>::new());
    }

    #[test]
    fn a_grab_without_confine_to_replaces_a_confining_one() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        confine_to(&mut bed, client, w, w);
        assert!(bed.state.confined.is_some());
        bed.state.confine_grab_fact(&grab_fact(client, w, 0, 0));
        bed.settle();
        assert!(bed.state.confined.is_none());
        assert!(bed.mutter.books().confined.is_empty());
    }

    #[test]
    fn client_gone_and_record_stopping_clear_the_confinement() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let w = bed.window((20, 20, 120, 90), false, &[]);
        bed.settle();
        let client = bed.state.client_of(w);
        bed.state.pointer_on = Some(w);
        visible_cursor(&mut bed, w);
        confine_to(&mut bed, client, w, w);
        bed.state.confine_grab_fact(&Fact {
            client,
            time: 0,
            what: What::ClientGone,
        });
        bed.settle();
        assert!(bed.state.confined.is_none());

        confine_to(&mut bed, client, w, w);
        assert!(bed.state.confined.is_some());
        bed.state
            .confine_grabs_clear("RECORD stopped following the clients");
        bed.settle();
        assert!(bed.state.confined.is_none());
        assert!(bed.mutter.books().confined.is_empty());
    }

    fn child_of(bed: &Bed, parent: Window, (x, y, w, h): (i16, i16, u16, u16)) -> Window {
        let c = &bed.client;
        let id = c.generate_id().unwrap();
        let (class, aux) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
        c.create_window(0, id, parent, x, y, w, h, 0, class, 0, &aux)
            .unwrap();
        c.map_window(id).unwrap();
        id
    }

    /// The desktop's pointer, visible, on a shown window with two windows in
    /// it: one in another, and one beside them.
    fn pointer_on_nested(bed: &mut Bed) -> (Window, Window, Window, Window) {
        let w = bed.window((20, 20, 300, 200), false, &[]);
        let middle = child_of(bed, w, (10, 10, 200, 150));
        let inner = child_of(bed, middle, (10, 10, 100, 80));
        let beside = child_of(bed, w, (220, 10, 40, 40));
        bed.settle();
        bed.state.pointer_on = Some(w);
        visible_cursor(bed, w);
        (w, middle, inner, beside)
    }

    /// The X server ends a confining grab by itself: with any window that the
    /// grab window or the confine window is in, with the grab window alone
    /// while the confine window stays, and when no part of the confine window
    /// is left to see. The desktop's pointer is free then, and stays so when
    /// the window comes back.
    #[test]
    fn a_confining_grab_ends_as_x_ends_it() {
        #[derive(Clone, Copy, Debug)]
        enum How {
            Parent,
            Toplevel,
            GrabWindow,
            GrabWindowGone,
            OutOfSight,
        }
        for how in [
            How::Parent,
            How::Toplevel,
            How::GrabWindow,
            How::GrabWindowGone,
            How::OutOfSight,
        ] {
            let Some(mut bed) = Bed::new(true, []) else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            let what = format!("{how:?}");
            let (w, middle, inner, beside) = pointer_on_nested(&mut bed);
            let client = bed.state.client_of(w);
            confine_to(&mut bed, client, beside, inner);
            assert_eq!(bed.mutter.books().confined.len(), 1, "{what}");
            let again = |bed: &Bed, w| {
                bed.client.unmap_window(w).unwrap();
                bed.client.map_window(w).unwrap();
            };
            match how {
                How::Parent => again(&bed, middle),
                How::Toplevel => again(&bed, w),
                How::GrabWindow => again(&bed, beside),
                How::GrabWindowGone => drop(bed.client.destroy_window(beside).unwrap()),
                How::OutOfSight => {
                    let out = ConfigureWindowAux::new().x(500);
                    bed.client.configure_window(inner, &out).unwrap();
                    bed.settle();
                    let back = ConfigureWindowAux::new().x(10);
                    bed.client.configure_window(inner, &back).unwrap();
                }
            }
            bed.settle();
            bed.state.pointer_on = Some(w);
            visible_cursor(&mut bed, w);
            bed.state.update_confine();
            bed.settle();
            assert!(bed.state.confined.is_none(), "{what}");
            assert!(bed.mutter.books().confined.is_empty(), "{what}");
            assert!(bed.state.confines.grabs.is_empty(), "{what}");
            assert_eq!(bed.mutter.books().errors, Vec::<String>::new(), "{what}");
        }
    }

    /// The confine window moves with a window it is in, and is still there:
    /// the grab goes on, at the new place. And an unmap that is older than the
    /// grab ends none.
    #[test]
    fn a_confining_grab_that_x_still_has_goes_on() {
        let Some(mut bed) = Bed::new(true, []) else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (w, middle, inner, _) = pointer_on_nested(&mut bed);
        let client = bed.state.client_of(w);
        confine_to(&mut bed, client, inner, inner);
        assert_eq!(
            bed.state.confined.as_ref().map(|c| c.region),
            Some((20, 20, 100, 80))
        );
        let aux = ConfigureWindowAux::new().x(30);
        bed.client.configure_window(middle, &aux).unwrap();
        bed.settle();
        assert_eq!(
            bed.state.confined.as_ref().map(|c| c.region),
            Some((40, 20, 100, 80))
        );
        bed.client.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
        bed.client.unmap_window(inner).unwrap();
        bed.client.map_window(inner).unwrap();
        held(&mut bed, client, inner, inner);
        bed.settle();
        assert!(bed.state.confined.is_some(), "the newer grab");
        // and one that X ended before the bridge read of it starts nothing
        bed.client.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
        bed.state.confine_grab_fact(&Fact {
            client,
            time: 2,
            what: What::UngrabPointer { grab_time: 2 },
        });
        let before = bed.mutter.books().confines.len();
        grab_in_x(&bed.client, inner, inner);
        bed.client.unmap_window(inner).unwrap();
        bed.client.map_window(inner).unwrap();
        bed.settle();
        bed.state
            .confine_grab_fact(&grab_fact(client, inner, inner, 0));
        bed.settle();
        assert!(bed.state.confined.is_none(), "over before its fact");
        assert_eq!(bed.mutter.books().confines.len(), before);
    }

    /// One client at a time has a master pointer: another client's grab of it,
    /// core or XI2, says that the first one's is over, and so does the RECORD
    /// thread's list of the grabs that confine a hidden pointer.
    #[test]
    fn another_clients_grab_ends_the_first_ones_confinement() {
        for xi in [false, true] {
            let Some(mut bed) = Bed::new(true, []) else {
                eprintln!("skipped: no Xvfb here");
                return;
            };
            let (w, _, inner, _) = pointer_on_nested(&mut bed);
            let client = bed.state.client_of(w);
            let _shared = crate::xvfb::record::shared_grabs_test();
            crate::xvfb::record::grab_seen_for_test(client, inner, 1);
            confine_to(&mut bed, client, inner, inner);
            assert!(bed.state.confined.is_some());
            // (the first one's ungrab is on its way: RECORD tells it late)
            bed.client.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
            bed.client.sync().unwrap();
            let other = bed.connect();
            let o = other.generate_id().unwrap();
            let (class, aux) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
            other
                .create_window(0, o, bed.root, 400, 20, 50, 50, 0, class, 0, &aux)
                .unwrap();
            other.map_window(o).unwrap();
            other.sync().unwrap();
            bed.settle();
            let owner = bed.state.client_of(o);
            let fact = if xi {
                Fact {
                    client: owner,
                    time: 2,
                    what: What::XiGrabDevice {
                        deviceid: bed.state.devs.pointer,
                        window: o,
                        cursor: 0,
                        grab_time: 2,
                        grab_mode: 1,
                        paired_device_mode: 1,
                        owner_events: false,
                        status: 0,
                    },
                }
            } else {
                grab_in_x(&other, o, x11rb::NONE);
                grab_fact(owner, o, 0, 0)
            };
            bed.state.confine_grab_fact(&fact);
            bed.settle();
            assert!(bed.state.confined.is_none(), "XI2 {xi}");
            assert!(bed.mutter.books().confined.is_empty(), "XI2 {xi}");
            assert!(!crate::xvfb::record::grab_seen_of(client), "XI2 {xi}");
        }
    }
}
