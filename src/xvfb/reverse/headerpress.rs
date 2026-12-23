//! The controls of a drawn header (Minimise, Maximise, Close), press to
//! release, as the title bar of GNOME's own X11 frame takes them
//! (mutter-x11-frames: GtkButtons in a GtkWindowHandle).
//!
//! Measured there (run_buttons.sh, header_buttons.py): any mouse button
//! going down on a control holds it, drawn pressed until the last one is up,
//! wherever the pointer goes. Button 1's release over the control carries it
//! out; a release off it does nothing, and so does one after another button
//! went down meanwhile. A hand that moves more than GTK's drag threshold from
//! button 1's press drags the window, from a control as from the title, and
//! buttons 2 and 3 do on a control what they do on the title (nothing and the
//! window menu, by default). The control stays drawn pressed under the open
//! menu; when the menu is closed with the pointer elsewhere GNOME's stays so
//! until it is pressed again, which is not copied.

use std::time::Instant;

use x11rb::protocol::xproto::Window;

use super::{Role, State};
use crate::xvfb::decor;

/// GTK's `gtk-dnd-drag-threshold`, logical pixels on either axis.
const DRAG_THRESHOLD: f64 = 8.0;

/// The header control that mouse buttons hold.
pub(super) struct Held {
    w: Window,
    b: decor::Button,
    /// The X buttons that went down on it and are not up yet.
    down: Vec<u32>,
    /// Button 1's press, while its release over the control carries it out:
    /// its serial and place (content-local).
    click: Option<(u32, (f64, f64))>,
    /// Its press opened the window menu, which has the pointer and the
    /// keyboard until it closes.
    menu: bool,
}

impl State {
    /// X button `button` went down on control `b` of `w`'s header, at
    /// content-local `p`.
    pub(super) fn control_pressed(
        &mut self,
        w: Window,
        b: decor::Button,
        button: u32,
        serial: u32,
        p: (f64, f64),
        menu: bool,
    ) {
        let click = (button == 1).then_some((serial, p));
        match self.control_held.as_mut().filter(|h| (h.w, h.b) == (w, b)) {
            Some(h) => {
                h.down.push(button);
                h.click = click;
            }
            None => {
                self.control_held = Some(Held {
                    w,
                    b,
                    down: vec![button],
                    click,
                    menu,
                });
            }
        }
        self.update_hover();
    }

    /// X button `button` came up: the control it held is let go, and carried
    /// out when that was button 1's click on it.
    pub(super) fn control_released(&mut self, button: u32) {
        let Some(h) = self.control_held.as_mut() else {
            return;
        };
        let (w, b) = (h.w, h.b);
        h.down.retain(|d| *d != button);
        let click = button == 1 && h.click.take().is_some();
        if h.down.is_empty() {
            self.control_held = None;
        }
        self.update_hover();
        if click && self.control_under_pointer() == Some((w, b)) {
            self.control_action(w, b);
        }
    }

    /// The pointer left our windows, and the buttons' releases with it: no
    /// control is held any more but under the window menu.
    pub(super) fn control_left(&mut self) {
        self.control_held.take_if(|h| !h.menu);
        self.update_hover();
    }

    /// The window menu is closed (the pointer or the keyboard is back on our
    /// windows, or `w` lost the focus to another).
    pub(super) fn control_menu_closed(&mut self, w: Option<Window>) {
        let of = |h: &mut Held| h.menu && w.is_none_or(|w| w == h.w);
        if self.control_held.take_if(of).is_some() {
            self.update_hover();
        }
    }

    /// The pointer moved with button 1 down on a control: past the drag
    /// threshold the window goes with it, as from the title bar.
    pub(super) fn control_dragged(&mut self) {
        let Some((serial, from)) = self.control_held.as_ref().and_then(|h| h.click) else {
            return;
        };
        let Some(p) = self.pointer_s else {
            return;
        };
        if (p.0 - from.0).abs() <= DRAG_THRESHOLD && (p.1 - from.1).abs() <= DRAG_THRESHOLD {
            return;
        }
        let Some(h) = self.control_held.take() else {
            return;
        };
        if let Some(seat) = self.seat.as_ref()
            && let Some(Role::Toplevel(t)) = self.windows.get(&h.w).map(|s| &s.role)
        {
            crate::log!(
                "-showwindows: {:#x} header: move, dragged from the {:?} button (serial {serial})",
                h.w,
                h.b
            );
            self.header_press_at = Some(Instant::now());
            t._move(seat, serial);
            self.grab_asked = true;
        }
    }

    /// The header control under the desktop's pointer.
    fn control_under_pointer(&self) -> Option<(Window, decor::Button)> {
        let w = self.pointer_on?;
        Some((w, self.header_button_at(w, self.pointer_s?)?))
    }

    /// Repaints the headers whose control under the pointer changed, or the
    /// held one's look: a held control is the only one that lights up, and
    /// none does while the X client has a button.
    pub(super) fn update_hover(&mut self) {
        let pressed = self.control_held.as_ref().map(|h| (h.w, h.b));
        let hover = self
            .control_under_pointer()
            .filter(|_| pressed.is_none() && self.buttons_down.is_empty());
        for (w, s) in self.windows.iter_mut() {
            let Some(c) = s.chrome.as_mut() else {
                continue;
            };
            let of = |v: Option<(Window, decor::Button)>| v.filter(|v| v.0 == *w).map(|v| v.1);
            let look = (of(hover), of(pressed));
            if (c.state.hover, c.state.pressed) != look {
                (c.state.hover, c.state.pressed) = look;
                c.dirty = true;
            }
        }
    }

    /// What control `b` does. A drawn control does what mutter lets it do:
    /// mutter refuses a minimise without the window's minimise function
    /// (core/window.c:2737) and a maximise without its maximise function
    /// (x11/window-x11.c:3341); an unmaximise always works, and close is the
    /// frames client's own WM_DELETE_WINDOW (drawn only when the window's
    /// Motif functions allow it).
    fn control_action(&mut self, w: Window, b: decor::Button) {
        let Some(s) = self.windows.get(&w) else {
            return;
        };
        let Role::Toplevel(t) = &s.role else {
            return;
        };
        match b {
            decor::Button::Close => {
                crate::log!("-showwindows: {w:#x} header: close button");
                // as mutter's frames client: WM_DELETE_WINDOW with time
                // 0 (`frames/meta-frame.c`), so no close ping
                self.close.push((w, Some(0)));
            }
            decor::Button::Maximize if s.maximized => {
                crate::log!("-showwindows: {w:#x} header: maximize button (restore)");
                t.unset_maximized();
            }
            decor::Button::Maximize if s.decision.maximize => {
                crate::log!("-showwindows: {w:#x} header: maximize button (maximize)");
                t.set_maximized();
            }
            decor::Button::Minimize if s.decision.minimize => {
                crate::log!("-showwindows: {w:#x} header: minimize button");
                t.set_minimized();
            }
            decor::Button::Maximize | decor::Button::Minimize => {
                crate::log!(
                    "-showwindows: {w:#x} header: {b:?} button: the window has no such function, nothing done (as mutter refuses it)"
                );
            }
            decor::Button::Spacer => {}
        }
    }
}
