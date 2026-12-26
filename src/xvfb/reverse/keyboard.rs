//! The desktop's keyboard on shown windows (`wl_keyboard`).

use std::time::Instant;

use wayland_client::protocol::wl_keyboard;
use wayland_client::{Connection as WlConnection, Dispatch, QueueHandle, WEnum};
use x11rb::protocol::xproto::ConnectionExt as _;

use super::{State, on_keyboard_enter, on_keyboard_leave};

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        state.leave_now();
        // -engine xwayland: a key (or the focus, the modifiers' state) goes
        // through XTest and XKB after what the pointer sent the seat, and the
        // seat's next input after it (`seatroute`)
        if matches!(
            event,
            wl_keyboard::Event::Enter { .. }
                | wl_keyboard::Event::Key { .. }
                | wl_keyboard::Event::Modifiers { .. }
        ) {
            state.x_input_follows();
        }
        match event {
            wl_keyboard::Event::Enter {
                serial,
                surface,
                keys,
                ..
            } => {
                // the desktop's grab held the keyboard away during its
                // resize drag: this is that drag's end
                state.resize_grab_over();
                let Some((w, _)) = state.surface_point(&surface, 0.0, 0.0) else {
                    return;
                };
                crate::vlog!(
                    "-showwindows: dispatch {} wl_keyboard enter {w:#x} (serial {serial}) keys {:?}",
                    state.dispatch_tag(),
                    keycodes(&keys)
                );
                state.keyboard_enter_serial = serial;
                state.keyboard_away = false;
                state.control_menu_closed(None);
                // the enter that ends one of the bridge's own drags (the
                // leave at its start was deferred): keys let go during the
                // drag go up, the injected modifiers reconcile
                let left = state.dnd_deferred_leave;
                let ending = left.is_some();
                let same = ending && left == Some(w);
                if let Some(l) = left
                    && l != w
                {
                    // another window's: the deferred leave is applied first
                    state.apply_deferred_leave();
                }
                state.dnd_deferred_leave = None;
                if ending {
                    let held = keycodes(&keys);
                    let injected: Vec<(crate::xvfb::dnd::Modifier, u32)> = state
                        .injected_keys
                        .iter()
                        .map(|(which, kc)| (*which, u32::from(kc.saturating_sub(8))))
                        .collect();
                    let cmds = state.dnd.keyboard_enter(&held, &injected);
                    state.dnd_apply(cmds);
                    state.injected_keys.clear();
                    state.release_keys_not_in(&held);
                    if state.windows.contains_key(&w) && held.contains(&1) {
                        // a cancelling Escape is among the keys mutter's
                        // drag grab hands over at the drag's end
                        state.dnd_escape = true;
                    }
                }
                on_keyboard_enter(&mut state.keyboard_left, &mut state.keyboard_on, w);
                // keys and modifiers already held: latch the modifiers for the next key or button, as Xwayland
                // marks the held keys down when the keyboard comes (XTest would deliver a KeyPress instead).
                // Not those that are down in X already, kept or pressed for the drag that has just ended: a
                // latch beside such a key outlasts its release until the desktop's next `modifiers`, and a
                // client would hear of the modifier once more
                let up: Vec<u8> = keys
                    .chunks_exact(4)
                    .filter(|b| {
                        let key = u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
                        !u8::try_from(key.saturating_add(8))
                            .is_ok_and(|kc| state.keys_held.contains(kc))
                    })
                    .flatten()
                    .copied()
                    .collect();
                let held = held_latches(&state.modmap, &up);
                // mutter's modifiers follow: set and report all of them again (latches, layout)
                state.kbd_state.reset();
                state.kbd_state.set_held(held);
                state.late_keyboards_enter();
                state.focus_left = None;
                // mutter never gives an override-redirect window (or, with the extension's
                // `no-focus`, an on-screen keyboard) the focus on its own Xwayland: the X focus
                // stays where it was. Such a client's keyboard grab (rofi, dmenu) is of the core
                // keyboard, as it has no shown window's ClientPointer: while it holds it, the
                // desktop's keys go to the core keyboard (`coreroute`), so the grab gets them as on
                // GNOME's Xwayland; display clients' XTest keys on device 3 reach it as well.
                if state.no_focus_window(w) {
                    crate::vlog!(
                        "-showwindows: keyboard entered {w:#x} (never focusable): X focus stays"
                    );
                } else {
                    // the deferred leave ending on the same window: the
                    // desktop's active window and the window's state did
                    // not change, so do not rewrite them (GNOME's own
                    // Xwayland sends no PropertyNotify then)
                    if !same {
                        state.set_active(Some(w));
                        state.sync_focused(w);
                    }
                    if w == state.root {
                        if let Some(f) = state.canvas.as_ref().and_then(|c| c.focus) {
                            state.focus_x(f);
                        }
                    } else {
                        state.focus_x(w);
                    }
                }
            }
            // at get_keyboard and on every change of the desktop's keymap
            // (input sources, options): onto the reverse keyboards, as
            // Xwayland applies it to its seat keyboard and that one's master
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => state.desktop_keymap(fd, size),
            // after enter and on every change: the layout group (GNOME's input-source switch, Super+Space) and
            // the locked and latched modifiers, onto the reverse keyboards as Xwayland puts them onto its seat
            // keyboard (the depressed modifiers come with the keys themselves)
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                // the depressed ones only for the core keyboard's route (`coreroute`): a key held since before a
                // client grabbed the core keyboard shifts the keys typed into that grab
                state
                    .core_route
                    .desktop_depressed(super::kbdstate::real(mods_depressed));
                state.desktop_modifiers(super::kbdstate::Modifiers {
                    latched: mods_latched,
                    locked: mods_locked,
                    group,
                });
                state.late_keyboards_modifiers();
            }
            // GNOME's key repeat rate and delay: onto the reverse keyboards, as Xwayland puts them onto its
            // seat keyboard and that keyboard's master
            wl_keyboard::Event::RepeatInfo { rate, delay } => state.desktop_repeat(rate, delay),
            wl_keyboard::Event::Leave { .. } => {
                // mutter's drag grab gives the keyboard no focus while an X
                // app's drag leaves its window: the keys stay down in X and
                // the focus stays until the drag-ending enter reconciles
                if state.dnd.holds_buttons() {
                    if state.dnd_deferred_leave.is_none() {
                        state.dnd_deferred_leave = state.keyboard_on;
                    }
                    crate::vlog!(
                        "-showwindows: dispatch {} wl_keyboard leave during the bridge's own drag: deferred",
                        state.dispatch_tag()
                    );
                    return;
                }
                crate::vlog!(
                    "-showwindows: dispatch {} wl_keyboard leave (not a drag)",
                    state.dispatch_tag()
                );
                // -engine xwayland: the XTest releases (and the menus'
                // Escape) after what the pointer sent the seat, and the
                // seat's next input after them, as for a key (`seatroute`)
                state.x_input_follows();
                state.release_keys();
                state.kbd_state.clear_held();
                // (mutter tells the next client its own modifiers)
                state.core_route.desktop_depressed(0);
                let had = state.keyboard_on;
                // leave case (Alt+Tab, another desktop window taking the
                // keyboard): the emulated mode is restored through the agent
                if let Some(w) = had
                    && state.windows.get(&w).is_some_and(|s| s.present.is_some())
                {
                    let _ = state.x.delete_property(w, state.atoms.emulated_mode);
                }
                state.focus_left = had.map(|w| (w, Instant::now()));
                state.keyboard_away = true;
                on_keyboard_leave(&mut state.keyboard_left, &mut state.keyboard_on);
                state.dismiss_menus();
            }
            wl_keyboard::Event::Key {
                key,
                time,
                state: WEnum::Value(ks),
                ..
            } if state.keyboard_on.is_some() => {
                let pressed = ks == wl_keyboard::KeyState::Pressed;
                state.kbd_state.clear_held();
                if pressed && state.keyboard_on.is_some_and(|w| state.ping_dialog(w)) {
                    return;
                }
                if pressed {
                    state.input_time = time;
                    state.input_on(state.keyboard_on);
                } else if key == 1 && state.dnd_escape {
                    // the cancelling Escape's release came after the enter in
                    // this dispatch: KeyEscape must not leave it down
                    state.dnd_escape_release = true;
                }
                state.key(key, pressed);
            }
            _ => {}
        }
    }
}

/// The evdev keycodes of a `wl_keyboard.enter`'s keys.
fn keycodes(keys: &[u8]) -> Vec<u32> {
    keys.chunks_exact(4)
        .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
        .collect()
}

/// The real modifiers the keys held at `enter` depress, from the reverse
/// keyboard's cached modifier map (no X round trip).
fn held_latches(modmap: &[(u8, u8)], keys: &[u8]) -> u8 {
    let keys: Vec<u32> = keys
        .chunks_exact(4)
        .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
        .collect();
    super::kbdstate::latch_mask(&keys, modmap)
}
