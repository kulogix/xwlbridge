//! The desktop's pointer on shown windows (`wl_pointer`).

use wayland_client::protocol::wl_pointer;
use wayland_client::{Connection as WlConnection, Dispatch, Proxy, QueueHandle, WEnum};
use x11rb::protocol::xproto::Window;

use super::seatroute::Cmd;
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
        // (a leave has a frame of its own)
        if !matches!(
            event,
            wl_pointer::Event::Enter { .. } | wl_pointer::Event::Frame
        ) {
            state.leave_now();
        }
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
        // -engine xwayland: the seat's frame is this one (`seatroute`)
        match &event {
            wl_pointer::Event::Frame => {}
            wl_pointer::Event::Motion { time, .. }
            | wl_pointer::Event::Button { time, .. }
            | wl_pointer::Event::Axis { time, .. }
            | wl_pointer::Event::AxisStop { time, .. } => {
                state.pointer_time = *time;
                state.seat_desktop_event();
            }
            _ => state.seat_desktop_event(),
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
                let at = state.surface_point(&surface, surface_x, surface_y);
                let target = surface
                    .data::<Target>()
                    .copied()
                    .or_else(|| surface.data::<Window>().map(|w| Target::Content(*w)));
                let same = at.is_some_and(|(w, _)| state.same_surface(w, target));
                if at.is_none_or(|(w, _)| {
                    !state.only_surface_changed(w, target) && (same || !state.drag_stays_in(w))
                }) {
                    if same && state.leave_due && state.dnd.in_window() {
                        // a grab of the shell's came and went, and had the
                        // button's release: the X source's drag is over, not
                        // on its way out of its window
                        let (_, cmds) = state.dnd.button_released();
                        state.dnd_apply(cmds);
                    }
                    state.leave_now();
                }
                let Some((w, (sx, sy))) = at else {
                    return;
                };
                if w == 0 {
                    return; // the cursor surface
                }
                // the desktop's grab held the pointer away during its resize
                // drag, as the keyboard: the end of a drag whose window does
                // not get the keyboard back (it never takes the focus, or
                // another client's window has it)
                state.resize_grab_over();
                crate::vlog!(
                    "-showwindows: pointer entered {w:#x} {target:?} at {sx},{sy} (surface {surface_x},{surface_y})"
                );
                if state.ping_drops_input(w) {
                    // P2: mutter gives a window that is not alive no pointer
                    // focus: where the pointer is waits for it to answer
                    state.pointer_on = None;
                    state.pointer_entered = false;
                    state.pointer_s = Some((sx, sy));
                    state.pointer_target = target;
                    state.enter_serial = serial;
                    state.hang_cursor(serial);
                    return;
                }
                if std::mem::take(&mut state.leave_due) {
                    // from one surface of `w` to another, or from its drag's
                    // window to a popup of that: its motion follows
                    state.pointer_on = Some(w);
                    state.pointer_s = Some((sx, sy));
                    state.pointer_target = target;
                    state.enter_serial = serial;
                    state.edge_cursor = None;
                    state.apply_cursor();
                    state.update_edge_cursor();
                    return;
                }
                state.pointer_enter_effects(w, sx, sy, serial, target);
            }
            wl_pointer::Event::Leave { .. } => {
                if state.buttons_down.is_empty() && state.frame_buttons.is_empty() {
                    state.pointer_leave_effects();
                } else {
                    state.leave_due = true;
                }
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
                // P2: mutter pings the window under the pointer whatever its
                // pointer focus (`core/events.c`); one that is not alive has
                // none (`pointer_on` is None), so nothing below reaches it
                state.ping_motion(w, time);
                // the X source's drag leaves the window its button went down
                // on: mutter keeps the pointer's focus on that surface while
                // the button is held (default_get_focus_surface,
                // meta-wayland-seat.c:202, meta-wayland-pointer.c:1658), so
                // the leave is motion outside it, not a wl_pointer.leave
                if !state.buttons_down.is_empty()
                    && state.held_on.is_some_and(|origin| {
                        if origin == w {
                            state.outside_window(origin, (sx, sy))
                        } else {
                            !state.drag_stays_in(w)
                        }
                    })
                {
                    state.dnd_origin_left();
                }
                // -engine xwayland: the motion this makes is the desktop's
                // own (at once, or at the frame's end in a held self-drag),
                // which the seat gets as the desktop sent it (`seatroute`)
                state.seat_desktop_motion();
                if state
                    .drag
                    .as_ref()
                    .is_some_and(|d| d.of_pointer(state.pointer_on))
                {
                    state.drag_parts.motion((sx, sy), time);
                } else if state.pointer_on.is_some() {
                    state.motion(w, sx, sy, Some(time));
                }
                state.control_dragged();
                state.update_hover();
                state.update_edge_cursor();
            }
            wl_pointer::Event::Button {
                serial,
                time,
                button,
                state: WEnum::Value(bs),
            } => {
                let pressed = bs == wl_pointer::ButtonState::Pressed;
                // P2: a press on a window's content or frame pings it, alive
                // or not (`meta_window_handle_ungrabbed_event`)
                if pressed && let Some(w) = state.pointer_window() {
                    state.ping_press(w, time);
                }
                if state.pointer_on.is_none() {
                    return;
                }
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
                    if state.buttons_down.is_empty() && state.frame_buttons.is_empty() {
                        state.grab_asked = false;
                    }
                    // (a button already down has the pointer, as an X grab
                    // does: the client's, or the frame's)
                    let consumed = state.buttons_down.is_empty()
                        && (state.pointer_on.is_some_and(|w| {
                            state.header_press(w, xb, serial, p)
                                || state.csd_press(w, xb, serial, p)
                        }) || !state.frame_buttons.is_empty());
                    if consumed {
                        // the frame took it: no XTest press reaches the client
                        state.frame_buttons.push(button);
                    } else {
                        state.button(button, true);
                    }
                } else if state.frame_buttons.contains(&button) {
                    state.frame_buttons.retain(|b| *b != button);
                    state.control_released(x_button(button).map_or(button, u32::from));
                } else {
                    let (forward, cmds) = state.dnd.button_released();
                    state.dnd_apply(cmds);
                    if forward {
                        state.button(button, false);
                    }
                    state.update_hover();
                }
            }
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(src),
            } => {
                state.axis_source = Some(src);
                if state.pointer_on.is_some() && state.on_seat() {
                    state.seat_axis(Cmd::AxisSource(src.into()));
                }
            }
            // -engine xwayland: the axis events go to the seat as they came
            // (Xwayland makes the XI 2.1 scroll valuators and dix the core
            // buttons 4-7 of them)
            wl_pointer::Event::Axis {
                time,
                axis: WEnum::Value(axis),
                value,
            } if state.pointer_on.is_some() && state.on_seat() => {
                state.seat_axis(Cmd::Axis {
                    t: time,
                    axis: axis.into(),
                    value,
                });
            }
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } if state.pointer_on.is_some() => {
                if state.on_seat() {
                    state.seat_axis(Cmd::AxisValue120 {
                        axis: axis.into(),
                        v120: value120,
                    });
                } else {
                    // the XTest path on a v8 seat (before the seat is
                    // wired): whole notches as wheel clicks
                    state.axis_discrete_seen = true;
                    let rest = if axis == wl_pointer::Axis::VerticalScroll {
                        &mut state.axis_v120.1
                    } else {
                        &mut state.axis_v120.0
                    };
                    *rest += value120;
                    let steps = *rest / 120;
                    *rest -= steps * 120;
                    if steps != 0 {
                        state.wheel(axis, steps);
                    }
                }
            }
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
                time,
                axis: WEnum::Value(axis),
            } => {
                if axis == wl_pointer::Axis::VerticalScroll {
                    state.axis_rest.1 = 0.0;
                } else {
                    state.axis_rest.0 = 0.0;
                }
                if state.pointer_on.is_some() && state.on_seat() {
                    state.seat_axis(Cmd::AxisStop {
                        t: time,
                        axis: axis.into(),
                    });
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
                state.seat_desktop_frame();
            }
            // (a compositor older than wl_seat v8: Xwayland's own reading of
            // axis_discrete, 120 per step)
            wl_pointer::Event::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } if state.pointer_on.is_some() && state.on_seat() => {
                state.seat_axis(Cmd::AxisValue120 {
                    axis: axis.into(),
                    v120: discrete.saturating_mul(120),
                });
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

impl State {
    /// The window of the shown surface under the desktop's pointer, also
    /// while its input is dropped (P2: not alive).
    fn pointer_window(&self) -> Option<Window> {
        match self.pointer_target? {
            Target::Content(w) | Target::Header(w) => Some(w),
            Target::Shadow(_) => None,
        }
    }

    /// `wl_pointer.enter` on shown window `w` at content-local `sx, sy`, or
    /// the same when `w` is alive again under the pointer (P2: mutter's
    /// re-picked focus enters it at the current position).
    pub(super) fn pointer_enter_effects(
        &mut self,
        w: Window,
        sx: f64,
        sy: f64,
        serial: u32,
        target: Option<Target>,
    ) {
        // a pointer focus means no drag grab of the bridge's runs
        let cmds = self.dnd.pointer_entered();
        self.dnd_apply(cmds);
        self.pointer_s = Some((sx, sy));
        self.pointer_on = Some(w);
        self.pointer_entered = true;
        self.pointer_target = target;
        self.enter_serial = serial;
        scroll_forgets(
            &mut self.axis_rest,
            &mut self.axis_source,
            &mut self.axis_discrete_seen,
        );
        self.axis_v120 = (0, 0);
        // (`start_drag` on its way: P stays above every window, for the X
        // source to go on with it until the compositor has said where the
        // drag is)
        self.raise_due = self.dnd.start_asked();
        if w != self.root && !self.raise_due {
            // the reverse pointer must hit this window, not one stacked
            // above it on the X screen
            self.raise_for_pointer(w);
        }
        // -engine xwayland: the X pointer may have been moved by others
        // since the seat's last motion (the tray's XTest, a client's warp)
        self.seat_forget_motion();
        if self.away.is_some() {
            // (a client's warp meanwhile is no mouse-look: GNOME's Xwayland
            // takes none from a window without the pointer)
            self.last_pos = None;
        }
        self.motion(w, sx, sy, None);
        self.pointer_back();
        // the desktop's own motion of this enter goes to the same place, and
        // must go: with the frame's relative motion alone (a mouse's)
        // Xwayland would move its device by it, with no event, and the next
        // press would be that far off (`fill_pointer_events`, dix)
        self.seat_forget_motion();
        self.control_menu_closed(None);
        self.update_hover();
        self.update_edge_cursor();
        self.update_confine();
        self.apply_cursor();
    }

    /// Whether an enter on surface `target` of `w`, right after a leave that
    /// came with a button down, is only a change of surface under that
    /// button. Mutter keeps the focus of a held button from other windows only
    /// (`meta_wayland_pointer_get_implicit_grab_surface`): between the
    /// surfaces of one, the content and the title bar, it sends a leave and an
    /// enter, and nothing left then (on GNOME's own Xwayland, whose windows
    /// have one surface, the X client's grab goes on). It never does so from
    /// a surface to itself, and once the bridge asked for a grab of the
    /// desktop's (a move, a resize, the window menu) that grab has come and
    /// gone between the two, with the button's release: a bridge that was
    /// busy meanwhile reads both in one turn.
    fn only_surface_changed(&self, w: Window, target: Option<Target>) -> bool {
        self.pointer_on == Some(w) && self.pointer_target != target && !self.grab_asked
    }

    /// Whether surface `target` of `w` is the one the pointer is on.
    fn same_surface(&self, w: Window, target: Option<Target>) -> bool {
        self.pointer_on == Some(w) && self.pointer_target == target
    }

    /// Whether an X app's drag that is still in the window it started in stays
    /// inside X as the pointer goes to `w`: that window, or one on the same
    /// toplevel (a popup of it, a menu the drag opened). Mutter gives a held
    /// button's pointer to the surfaces of its toplevel, each with a leave and
    /// an enter; on GNOME's own Xwayland nothing leaves the window then, and
    /// the X source finds the popup by the X pointer. (It never does so from a
    /// surface to itself: `only_surface_changed`.)
    fn drag_stays_in(&self, w: Window) -> bool {
        !self.buttons_down.is_empty()
            && !self.grab_asked
            && self.dnd.in_window()
            && self
                .held_on
                .and_then(|origin| self.toplevel_of(origin))
                .is_some_and(|top| self.toplevel_of(w) == Some(top))
    }

    /// Carries out a `wl_pointer.leave` that came with a button down, unless
    /// an enter showed that only the surface changed
    /// (`only_surface_changed`).
    pub(super) fn leave_now(&mut self) {
        if std::mem::take(&mut self.leave_due) {
            self.pointer_leave_effects();
        }
    }

    /// `wl_pointer.leave`, or the same when the window under the pointer
    /// stops being alive (P2: mutter takes the pointer focus off it).
    pub(super) fn pointer_leave_effects(&mut self) {
        // leaving the window its button went down on is the X source's drag
        // leaving it: P takes over, and the buttons stay down for the
        // Wayland drag that starts next
        if !self.buttons_down.is_empty() && self.held_on.is_some() {
            self.dnd_origin_left();
        }
        if !self.dnd.leave_keeps_buttons() {
            let (release, cmds) = self.dnd.pointer_left();
            self.dnd_apply(cmds);
            if release {
                self.release_buttons();
                // (worked by Xwayland before the leave below: the client
                // gets it, then its LeaveNotify)
                self.seat_barrier();
            }
        }
        self.pointer_on = None;
        self.pointer_entered = false;
        self.pointer_target = None;
        // the frame's own presses end here (a compositor grab, a move or a
        // resize, takes the pointer and their release), and nothing of a
        // header is under the pointer any more
        self.frame_buttons.clear();
        self.control_left();
        self.edge_cursor = None;
        self.update_confine();
        // the X window it was in hears of it, as on GNOME's own Xwayland
        self.pointer_away();
        scroll_forgets(
            &mut self.axis_rest,
            &mut self.axis_source,
            &mut self.axis_discrete_seen,
        );
    }
}
