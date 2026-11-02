//! The desktop's pointer on shown windows (`wl_pointer`).

use wayland_client::protocol::wl_pointer;
use wayland_client::{Connection as WlConnection, Dispatch, Proxy, QueueHandle, WEnum};
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, StackMode, Window};

use super::{State, Target, scroll_forgets, x_button};
use crate::xvfb::decor;

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        // the drag-and-drop measurement's event order, per dispatch
        // (`-verbose`; `dispatch_tag` is the number of dispatches done)
        match &event {
            wl_pointer::Event::Enter { serial, .. } => crate::vlog!(
                "-showwindows: dispatch {} wl_pointer enter (serial {serial})",
                state.dispatch_tag()
            ),
            wl_pointer::Event::Leave { serial, .. } => crate::vlog!(
                "-showwindows: dispatch {} wl_pointer leave (serial {serial})",
                state.dispatch_tag()
            ),
            wl_pointer::Event::Button {
                serial,
                button,
                state: bs,
                ..
            } => crate::vlog!(
                "-showwindows: dispatch {} wl_pointer button {button:#x} {bs:?} (serial {serial})",
                state.dispatch_tag()
            ),
            _ => {}
        }
        // during a held self-drag the motion of a frame goes at its end
        // (with its relative motion), before anything else the frame has
        if state
            .drag
            .as_ref()
            .is_some_and(|d| d.of_pointer(state.pointer_on))
            && !matches!(
                event,
                wl_pointer::Event::Motion { .. } | wl_pointer::Event::Frame
            )
            && let Some(f) = state.drag_parts.other()
        {
            state.drag_frame(f);
        }
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let Some((w, (sx, sy))) = state.surface_point(&surface, surface_x, surface_y)
                else {
                    return;
                };
                if w == 0 {
                    return; // the cursor surface
                }
                // a pointer focus means no drag grab of the bridge's runs
                let cmds = state.dnd.pointer_entered();
                state.dnd_apply(cmds);
                state.pointer_s = Some((sx, sy));
                state.pointer_on = Some(w);
                state.pointer_entered = true;
                crate::vlog!(
                    "-showwindows: pointer entered {w:#x} {:?} at {sx},{sy} (surface {surface_x},{surface_y})",
                    surface.data::<Target>().copied()
                );
                state.pointer_target = surface
                    .data::<Target>()
                    .copied()
                    .or_else(|| surface.data::<Window>().map(|w| Target::Content(*w)));
                state.enter_serial = serial;
                scroll_forgets(
                    &mut state.axis_rest,
                    &mut state.axis_source,
                    &mut state.axis_discrete_seen,
                );
                if w != state.root {
                    // the reverse pointer must hit this window, not one
                    // stacked above it on the X screen; the popups shown stay
                    // above it. With the window sync too: X's stacking
                    // follows the desktop's only as fast as D-Bus brings it,
                    // and the desktop's order also holds windows that are
                    // not showing (minimised, on another workspace), which
                    // stay mapped in X. The raise is ours, not the client's
                    // (`stack_echo`), and the desktop's next order puts X
                    // back in line.
                    if let Ok(c) = state.x.configure_window(
                        w,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    ) && state.synced_toplevel(w)
                        && let Some(sync) = state.sync.as_mut()
                    {
                        sync.stack_echo.insert(w, c.sequence_number());
                    }
                    for p in state.popups.clone() {
                        if p != w {
                            let _ = state.x.configure_window(
                                p,
                                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                            );
                        }
                    }
                }
                state.motion(w, sx, sy, None);
                state.update_hover();
                state.update_edge_cursor();
                state.update_confine();
                state.apply_cursor();
            }
            wl_pointer::Event::Leave { .. } => {
                // leaving the window its button went down on is the X
                // source's drag leaving it: P takes over, and the buttons
                // stay down for the Wayland drag that starts next
                if !state.buttons_down.is_empty() && state.held_on.is_some() {
                    state.dnd_origin_left();
                }
                if !state.dnd.leave_keeps_buttons() {
                    let (release, cmds) = state.dnd.pointer_left();
                    state.dnd_apply(cmds);
                    if release {
                        state.release_buttons();
                    }
                }
                // a header press owns its release even if a compositor grab
                // (move/resize) moves the pointer off our surfaces first
                state.clear_header_pressed();
                state.pointer_on = None;
                state.pointer_entered = false;
                state.pointer_target = None;
                state.edge_cursor = None;
                state.update_confine();
                scroll_forgets(
                    &mut state.axis_rest,
                    &mut state.axis_source,
                    &mut state.axis_discrete_seen,
                );
            }
            wl_pointer::Event::Motion {
                time,
                surface_x,
                surface_y,
            } => {
                let Some(target) = state.pointer_target else {
                    return;
                };
                let (w, (sx, sy)) = match target {
                    Target::Content(w) => {
                        let frame = state
                            .windows
                            .get(&w)
                            .map_or(decor::FrameGeom::NONE, |s| s.frame);
                        let (ox, oy) = frame.content_origin();
                        (w, (surface_x - f64::from(ox), surface_y - f64::from(oy)))
                    }
                    Target::Header(w) => {
                        // the header sits at the left margin: its own x is
                        // the content-local one, its y above the content
                        let frame = state
                            .windows
                            .get(&w)
                            .map_or(decor::FrameGeom::NONE, |s| s.frame);
                        let oy = frame.header.max(0);
                        (w, (surface_x, surface_y - f64::from(oy)))
                    }
                    // visual only, empty input region
                    Target::Shadow(_) => return,
                };
                state.pointer_s = Some((sx, sy));
                // the X source's drag leaves the window its button went down
                // on: mutter keeps the pointer's focus on that surface while
                // the button is held (default_get_focus_surface,
                // meta-wayland-seat.c:202, meta-wayland-pointer.c:1658), so
                // the leave is motion outside it, not a wl_pointer.leave
                if !state.buttons_down.is_empty()
                    && state
                        .held_on
                        .is_some_and(|origin| origin != w || state.outside_window(origin, (sx, sy)))
                {
                    state.dnd_origin_left();
                }
                if state
                    .drag
                    .as_ref()
                    .is_some_and(|d| d.of_pointer(state.pointer_on))
                {
                    state.drag_parts.motion((sx, sy), time);
                } else if state.pointer_on.is_some() {
                    state.motion(w, sx, sy, Some(time));
                }
                state.update_hover();
                state.update_edge_cursor();
            }
            wl_pointer::Event::Button {
                serial,
                time,
                button,
                state: WEnum::Value(bs),
            } if state.pointer_on.is_some() => {
                let pressed = bs == wl_pointer::ButtonState::Pressed;
                if pressed {
                    state.press_serial = serial;
                    if let Some(w) = state.pointer_on
                        && let Some(s) = state.windows.get_mut(&w)
                    {
                        s.press_serial = serial;
                    }
                    state.input_time = time;
                    let p = state.pointer_s.unwrap_or((0.0, 0.0));
                    // wl_pointer gives Linux BTN_* codes; the header's
                    // actions are X buttons (1/2/3), as `button()` maps them
                    let xb = x_button(button).map_or(button, u32::from);
                    let consumed = state.pointer_on.is_some_and(|w| {
                        state.header_press(w, xb, serial, p) || state.csd_press(w, xb, serial, p)
                    });
                    if consumed {
                        // the header took it: no XTest press reaches the client
                        state.header_button = Some(button);
                        if let Some(w) = state.pointer_on
                            && let Some(c) =
                                state.windows.get_mut(&w).and_then(|s| s.chrome.as_mut())
                            && c.state.hover.is_some()
                        {
                            c.state.pressed = c.state.hover;
                            c.dirty = true;
                        }
                    } else {
                        state.button(button, true);
                    }
                } else if state.header_button == Some(button) {
                    state.header_button = None;
                    state.clear_header_pressed();
                } else {
                    let (forward, cmds) = state.dnd.button_released();
                    state.dnd_apply(cmds);
                    if forward {
                        state.button(button, false);
                    }
                }
            }
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(src),
            } => state.axis_source = Some(src),
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } if state.pointer_on.is_some()
                && !state.axis_discrete_seen
                && !matches!(
                    state.axis_source,
                    Some(wl_pointer::AxisSource::Wheel | wl_pointer::AxisSource::WheelTilt)
                ) =>
            {
                state.smooth_scroll(axis, value);
            }
            wl_pointer::Event::AxisStop {
                axis: WEnum::Value(axis),
                ..
            } => {
                if axis == wl_pointer::Axis::VerticalScroll {
                    state.axis_rest.1 = 0.0;
                } else {
                    state.axis_rest.0 = 0.0;
                }
            }
            wl_pointer::Event::Frame => {
                state.axis_source = None;
                state.axis_discrete_seen = false;
                if state
                    .drag
                    .as_ref()
                    .is_some_and(|d| d.of_pointer(state.pointer_on))
                    && let Some(f) = state.drag_parts.end()
                {
                    state.drag_frame(f);
                }
            }
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } if state.pointer_on.is_some() => {
                state.axis_discrete_seen = true;
                state.wheel(axis, discrete);
            }
            _ => {}
        }
    }
}
