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
        match event {
            wl_keyboard::Event::Enter {
                serial,
                surface,
                keys,
                ..
            } => {
                let Some((w, _)) = state.surface_point(&surface, 0.0, 0.0) else {
                    return;
                };
                crate::vlog!("-showwindows: keyboard entered {w:#x} (serial {serial})");
                state.keyboard_enter_serial = serial;
                state.keyboard_away = false;
                on_keyboard_enter(&mut state.keyboard_left, &mut state.keyboard_on, w);
                // keys and modifiers already held: latch the modifiers for the next key or button, as Xwayland
                // marks the held keys down when the keyboard comes (XTest would deliver a KeyPress instead)
                let held = held_latches(&state.x, state.devs.keyboard, &keys);
                // mutter's modifiers follow: set and report all of them again (latches, layout)
                state.kbd_state.reset();
                state.kbd_state.set_held(held);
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
                    state.set_active(Some(w));
                    state.sync_focused(w);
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
                })
            }
            // GNOME's key repeat rate and delay: onto the reverse keyboards, as Xwayland puts them onto its
            // seat keyboard and that keyboard's master
            wl_keyboard::Event::RepeatInfo { rate, delay } => state.desktop_repeat(rate, delay),
            wl_keyboard::Event::Leave { .. } => {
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
                state.kbd_state.clear_held();
                let pressed = ks == wl_keyboard::KeyState::Pressed;
                if pressed {
                    state.input_time = time;
                    state.input_on(state.keyboard_on);
                }
                state.key(key, pressed);
            }
            _ => {}
        }
    }
}

/// The real modifiers of the keys held at `enter`, or none if the X server's modifier map cannot be read (logged:
/// the next key is plain, as before).
fn held_latches(x: &x11rb::rust_connection::RustConnection, device: u16, keys: &[u8]) -> u8 {
    let keys: Vec<u32> = keys
        .chunks_exact(4)
        .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
        .collect();
    match super::kbdstate::held_modifiers(x, device, &keys) {
        Ok(m) => m,
        Err(e) => {
            crate::vlog!(
                "-showwindows: can't read the reverse keyboard's modifier map for held keys: {e}"
            );
            0
        }
    }
}
