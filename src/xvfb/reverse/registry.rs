//! The compositor's globals the reverse path binds (`wl_registry`).

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection as WlConnection, Dispatch, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1;

use super::{Output, State};

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &WlConnection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            // every global, bound or not: `gtk_shell1` says the compositor
            // is mutter, whose Xwayland surface association our surfaces are
            // kept out of (`surfaces`)
            state.surfaces.global(&interface);
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                // set_dbus_properties is version 1, release version 4
                "gtk_shell1" => state.gtk_shell = Some(registry.bind(name, version.min(4), qh, ())),
                // v7 carries `xdg_toplevel` `constrained_*` (the edges of a
                // tile that cannot be resized, `csd`), v6 `suspended`, v3
                // popup reposition; a compositor older than any keeps the
                // behaviour its version has
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(7), &state.ping_qh, ()))
                }
                // v8 (axis_value120, what GNOME's Xwayland binds) when the
                // pointer goes to -engine xwayland's seat (`seatroute`): its
                // wheel frames go on as they come; else v5, whose
                // axis_discrete the XTest path clicks
                "wl_seat" if state.seat.is_none() => {
                    let v = if state.seat_route.is_some() { 8 } else { 5 };
                    state.seat = Some(registry.bind(name, version.min(v), qh, ()))
                }
                "zwp_pointer_constraints_v1" => {
                    state.constraints = Some(registry.bind(name, 1, qh, ()))
                }
                "zwp_relative_pointer_manager_v1" => {
                    state.relative_manager = Some(registry.bind(name, 1, qh, ()));
                    state.ensure_relative_pointer();
                }
                "wp_viewporter" => state.viewporter = Some(registry.bind(name, 1, qh, ())),
                "wl_output" => {
                    let idx = state.outputs.len();
                    let proxy = registry.bind(name, version.min(4), qh, idx);
                    state.outputs.push(Output {
                        proxy: Some(proxy),
                        ..Output::default()
                    });
                }
                "wp_presentation" => {
                    state.presentation = Some(registry.bind(name, version.min(2), qh, ()))
                }
                "wp_cursor_shape_manager_v1" => {
                    let m: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 =
                        registry.bind(name, 1, qh, ());
                    state.cursor_shape = state.pointer.as_ref().map(|p| m.get_pointer(p, qh, ()));
                    state.cursor_shape_manager = Some(m);
                }
                "wp_fractional_scale_manager_v1" => {
                    state.fractional_manager = Some(registry.bind(name, 1, qh, ()))
                }
                "xdg_wm_dialog_v1" => state.dialogs = Some(registry.bind(name, 1, qh, ())),
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    state.shortcuts_manager = Some(registry.bind(name, 1, qh, ()))
                }
                "xdg_toplevel_tag_manager_v1" => state.tags = Some(registry.bind(name, 1, qh, ())),
                "xdg_activation_v1" => {
                    state.activation = Some(registry.bind(name, version.min(1), qh, ()))
                }
                "zwp_tablet_manager_v2" => {
                    state.tablet_manager = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_data_device_manager" => {
                    state.data_device_manager = Some(registry.bind(name, version.min(3), qh, ()))
                }
                _ => {}
            }
            // tablets: a tool's events come only to a client that has a
            // tablet seat (mutter leaves wl_pointer when a tool comes near),
            // and the seat and the manager may arrive in either order
            if state.tablet_seat.is_none()
                && let (Some(m), Some(seat)) = (state.tablet_manager.as_ref(), state.seat.as_ref())
            {
                state.tablet_seat = Some(m.get_tablet_seat(seat, qh, ()));
            }
            // the data device too: the seat and the manager may arrive in
            // either order
            if state.data_device.is_none()
                && let (Some(m), Some(seat)) =
                    (state.data_device_manager.as_ref(), state.seat.as_ref())
            {
                state.data_device = Some(m.get_data_device(seat, qh, ()));
                state.data_device_bound();
            }
        }
    }
}
