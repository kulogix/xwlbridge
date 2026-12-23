//! Property changes of shown windows (PropertyNotify): the title, size
//! hints, a CSD window's shadow margins, an emulated mode, `_NET_WM_WINDOW_OPACITY`,
//! `_NET_WM_ICON` (a generated entry's icon) and, with the window sync, the
//! urgency hint. `_NET_WM_STATE` is not among them: after
//! map it is the window manager's (the bridge's), and a client changes its
//! state by asking (`clientmsg`), as on GNOME's own Xwayland, where mutter
//! ignores a client's write of the property.

use std::time::Instant;

use wayland_client::QueueHandle;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::AtomEnum;
use x11rb::protocol::xproto::ConnectionExt as _;

use super::{Role, State, desktop_names_bytes};
use crate::xvfb::winsync::Request;

impl State {
    /// `x_event`'s PropertyNotify arms, in their order; any other
    /// property is ignored, as it was there.
    pub(super) fn property_notify(&mut self, ev: Event, qh: &QueueHandle<State>) {
        // V36: an unshown top-level's early-entry decision waits for its
        // identity and management properties to settle (`early`)
        if let Event::PropertyNotify(e) = &ev {
            self.early_property(e.window, e.atom);
        }
        match ev {
            // E8: a client wrote the root's _NET_DESKTOP_NAMES (as xprop or a
            // pager does): rename the workspaces in GNOME's preference. The
            // bridge's own republish of the mirror's names is not a request.
            Event::PropertyNotify(e)
                if e.window == self.root && e.atom == self.atoms.net_desktop_names =>
            {
                if !self.state_synced()
                    || !self
                        .sync
                        .as_ref()
                        .is_some_and(|s| s.has("workspace-requests"))
                {
                    return;
                }
                let Some(value) = self.root_desktop_names() else {
                    return;
                };
                let current = self
                    .sync
                    .as_ref()
                    .and_then(|s| s.workspaces.as_ref())
                    .map(|w| {
                        let names = w.list.iter().map(|x| x.name.as_str()).collect::<Vec<_>>();
                        desktop_names_bytes(&names)
                    });
                if current.as_deref() == Some(value.as_slice()) {
                    return;
                }
                let names = desktop_names(&value);
                crate::vlog!(
                    "-showwindows: _NET_DESKTOP_NAMES asks for the workspace names {:?}: the desktop sets the preference",
                    names
                );
                if let Some(sync) = self.sync.as_mut() {
                    // (the root has the client's: the desktop's go there with
                    // its answer, also when they are the ones from before)
                    if let Some(said) = sync.workspaces_said.as_mut() {
                        said.2.clear();
                    }
                    sync.tell(Request::SetWorkspaceNames { names });
                }
            }
            // S8: `_NET_WM_SYNC_REQUEST_COUNTER` changed: the old alarm goes
            // and the counter is read again (a deleted property keeps the
            // counter, as mutter ignores an invalid value).
            Event::PropertyNotify(e)
                if e.atom == self.atoms.net_wm_sync_request_counter
                    && self.windows.contains_key(&e.window) =>
            {
                self.framesync_read(e.window, false)
            }
            // ... and of a window the bridge does not show (`unshown`)
            Event::PropertyNotify(e)
                if e.atom == self.atoms.net_wm_sync_request_counter
                    && self.unshown.contains_key(&e.window) =>
            {
                self.unshown_read(e.window, false)
            }
            // GNOME Shell's startup id for a launch (A4): on the shown
            // toplevel or on its client leader (GTK 3 writes it there too).
            Event::PropertyNotify(e) if e.atom == self.atoms.net_startup_id => {
                if self
                    .windows
                    .get(&e.window)
                    .is_some_and(|s| matches!(s.role, Role::Toplevel(_)))
                {
                    self.hand_startup_id(e.window);
                } else {
                    let tops: Vec<_> = self
                        .windows
                        .iter()
                        .filter(|(_, s)| {
                            matches!(s.role, Role::Toplevel(_)) && s.client_leader == Some(e.window)
                        })
                        .map(|(w, _)| *w)
                        .collect();
                    for w in tops {
                        self.hand_startup_id_from(w, Some(e.window));
                    }
                }
            }
            // WM_CLASS changed: the app GNOME Shell attributes the window to
            // follows it, as on GNOME's own Xwayland (the app id is sent
            // again; nothing when it is the same).
            Event::PropertyNotify(e)
                if e.atom == u32::from(AtomEnum::WM_CLASS)
                    && self
                        .windows
                        .get(&e.window)
                        .is_some_and(|s| matches!(s.role, Role::Toplevel(_))) =>
            {
                let (instance, class) = self.wm_class(e.window);
                let app_id = crate::xvfb::identity::app_id(self.desktop_index(), &instance, &class);
                let matched = self.desktop_index().resolve(&instance, &class).is_some();
                let changed = self
                    .windows
                    .get(&e.window)
                    .is_some_and(|s| s.app_id != app_id && !app_id.is_empty());
                if changed {
                    if let Some(s) = self.windows.get_mut(&e.window) {
                        if let Role::Toplevel(t) = &s.role {
                            super::send_app_id(t, &app_id);
                        }
                        s.app_id = app_id.clone();
                    }
                    if matched {
                        self.entry_used(&app_id);
                    } else {
                        self.queue_generated_desktop(e.window, &app_id, &class);
                    }
                    // a shown window has the app id: an early entry is in use
                    self.confirm_provisional(&app_id);
                }
            }
            // A GApplication identity changed: GNOME Shell attributes the
            // window by its application id, as on GNOME's own Xwayland
            // (gtk_shell1.set_dbus_properties; only a change is sent).
            Event::PropertyNotify(e)
                if (e.atom == self.atoms.gtk_application_id
                    || e.atom == self.atoms.gtk_unique_bus_name
                    || e.atom == self.atoms.gtk_application_object_path
                    || e.atom == self.atoms.gtk_window_object_path
                    || e.atom == self.atoms.gtk_app_menu_object_path
                    || e.atom == self.atoms.gtk_menubar_object_path)
                    && self
                        .windows
                        .get(&e.window)
                        .is_some_and(|s| matches!(s.role, Role::Toplevel(_))) =>
            {
                self.gtk_sync(e.window, qh);
            }
            Event::PropertyNotify(e)
                if (e.atom == u32::from(AtomEnum::WM_NAME)
                    || e.atom == self.atoms.net_wm_name
                    || e.atom == self.atoms.wm_client_machine)
                    && self.windows.contains_key(&e.window) =>
            {
                let title = self.title(e.window);
                let mut changed = false;
                if let Some(s) = self.windows.get_mut(&e.window) {
                    if let Role::Toplevel(t) = &s.role {
                        super::send_title(t, &title);
                    }
                    // the header's title is its own surface: relayout it, no
                    // client pixels are copied
                    if let Some(c) = &mut s.chrome
                        && c.state.title != title
                    {
                        c.state.title = title;
                        c.dirty = true;
                        changed = true;
                        self.title_changed_at = Some(Instant::now());
                    }
                }
                // a title whose line needs another title bar height (a
                // rewrite of the same title lays out nothing)
                if changed {
                    self.reheader(e.window);
                }
                self.paint_header(e.window);
            }
            Event::PropertyNotify(e)
                if e.atom == u32::from(AtomEnum::WM_NORMAL_HINTS)
                    && self.windows.contains_key(&e.window) =>
            {
                let hints = self.client_limits(e.window);
                // GTK writes the limits of a new scale and resizes its window
                // to it in one flush: committed at the old size, the new
                // limits made mutter resize a window smaller than them, and
                // its configure undid the client's own size. They go with
                // the commit of that size (`limits`), which nothing of the
                // old size comes before once X has the new one.
                let own = self
                    .server_geometry(e.window)
                    .and_then(|g| g.clients.then_some(g.size));
                let now = (self.commit_clock)();
                if let Some(s) = self.windows.get_mut(&e.window) {
                    if let Some(size) = own {
                        let first = s.frames == 0;
                        s.commit_hold.hold(size, now, first);
                    }
                    if s.limits.written(hints, (s.width, s.height), s.border, now) {
                        s.dirty = true;
                    }
                }
                self.paint(e.window);
                // a fixed size (or a minimum larger than the work area) takes
                // resize/maximise away, and the header's buttons follow
                self.refresh_actions(e.window);
            }
            // S4/W10: the Motif functions changed: mutter recalculates the
            // window's features and its allowed actions
            Event::PropertyNotify(e)
                if e.atom == self.atoms.motif_wm_hints
                    && self
                        .windows
                        .get(&e.window)
                        .is_some_and(|s| matches!(s.role, Role::Toplevel(_))) =>
            {
                self.refresh_actions(e.window)
            }
            // a CSD window's shadow margins changed: its frame stays and its
            // X window goes around it (`csd`), and the cached resize border
            // is refreshed (no X round-trip on every pointer motion)
            Event::PropertyNotify(e)
                if e.atom == self.atoms.gtk_frame_extents
                    && self.windows.contains_key(&e.window) =>
            {
                self.csd_extents_changed(e.window)
            }
            // a mode emulated for this fullscreen window (the agent set the
            // property): present it scaled on its monitor
            Event::PropertyNotify(e)
                if e.atom == self.atoms.emulated_mode && self.windows.contains_key(&e.window) =>
            {
                self.refresh_presentation(e.window, qh)
            }
            // E2: the declared type or the transient parent changed: the
            // effective skip-taskbar (what the type forces) may have
            Event::PropertyNotify(e)
                if (e.atom == self.atoms.net_wm_window_type
                    || e.atom == u32::from(AtomEnum::WM_TRANSIENT_FOR))
                    && self
                        .windows
                        .get(&e.window)
                        .is_some_and(|s| matches!(s.role, Role::Toplevel(_))) =>
            {
                self.refresh_skips(e.window)
            }
            // `_NET_WM_WINDOW_OPACITY` changed: mutter reads it on every
            // change (override-redirect windows too), and the desktop shows
            // the window at that opacity
            Event::PropertyNotify(e)
                if e.atom == self.atoms.net_wm_window_opacity
                    && self.windows.contains_key(&e.window) =>
            {
                self.refresh_opacity(e.window)
            }
            // A10: `_NET_WM_ICON` changed (Electron and Chromium rewrite it
            // for badge counts): the generated entry's icon follows, at most
            // once a minute. A client leader's property belongs to every
            // shown window of that client.
            Event::PropertyNotify(e) if e.atom == self.atoms.net_wm_icon => {
                if self
                    .windows
                    .get(&e.window)
                    .is_some_and(|s| matches!(s.role, Role::Toplevel(_)))
                {
                    self.refresh_generated_icon(e.window);
                } else {
                    let tops: Vec<_> = self
                        .windows
                        .iter()
                        .filter(|(_, s)| {
                            matches!(s.role, Role::Toplevel(_)) && s.client_leader == Some(e.window)
                        })
                        .map(|(w, _)| *w)
                        .collect();
                    for w in tops {
                        self.refresh_generated_icon(w);
                    }
                }
            }
            // E14: the WM_HINTS input bit or WM_PROTOCOLS changed: whether the
            // window is never focusable (an on-screen keyboard) follows
            Event::PropertyNotify(e)
                if (e.atom == u32::from(AtomEnum::WM_HINTS)
                    || e.atom == self.atoms.wm_protocols)
                    && self
                        .windows
                        .get(&e.window)
                        .is_some_and(|s| matches!(s.role, Role::Toplevel(_))) =>
            {
                self.sync_no_focus(e.window);
                if e.atom == self.atoms.wm_protocols
                    && let Some(s) = self.windows.get_mut(&e.window)
                {
                    // P2: mutter re-reads whether the window takes the ping
                    // when its WM_PROTOCOLS changes
                    s.ping.supported = None;
                }
                // with window state synced, or xdg_activation_v1 bound: the
                // urgency hint (attention)
                if e.atom == u32::from(AtomEnum::WM_HINTS)
                    && (self.state_synced_toplevel(e.window) || self.activation_toplevel(e.window))
                {
                    self.sync_flags(e.window);
                }
            }
            _ => {}
        }
    }
}

impl State {
    /// The root's `_NET_DESKTOP_NAMES` bytes as a client last wrote them.
    fn root_desktop_names(&self) -> Option<Vec<u8>> {
        self.x
            .get_property(
                false,
                self.root,
                self.atoms.net_desktop_names,
                AtomEnum::ANY,
                0,
                1024,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| r.format == 8)
            .map(|r| r.value)
    }
}

/// The workspace names in `_NET_DESKTOP_NAMES`' bytes: each NUL-terminated,
/// with a final name that may not be terminated. Empty names are kept.
fn desktop_names(value: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut start = 0;
    for (i, b) in value.iter().enumerate() {
        if *b == 0 {
            names.push(String::from_utf8_lossy(&value[start..i]).into_owned());
            start = i + 1;
        }
    }
    if start < value.len() {
        names.push(String::from_utf8_lossy(&value[start..]).into_owned());
    }
    names
}
