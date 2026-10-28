//! Mutter's activation rules, as pure decisions (`design_x_capability_gaps.md`
//! A2): what an X client's `_NET_ACTIVE_WINDOW`, raise, focus or map request
//! becomes once GNOME's own rule has judged it. `reverse.rs` supplies the
//! facts and carries the decision out; nothing here talks to X, Wayland or
//! D-Bus.
//!
//! The rules are mutter's, restated on declared facts:
//! - `_NET_ACTIVE_WINDOW` (`src/x11/window-x11.c`, `meta_window_x11_client_message`,
//!   -> `src/core/window.c`, `meta_window_activate_full`): an application
//!   holding the keyboard activates its own windows at any time; another
//!   application's request is honoured when its timestamp is not older than
//!   the last user input desktop-wide. A pager (source indication 2) is
//!   judged against whoever holds the keyboard, not against the target.
//! - raises (`src/core/window.c`, `meta_window_raise`, and the extension's
//!   `RaiseIf`): raise only while the keyboard is on the same application, or
//!   the window's `_NET_WM_USER_TIME` is not older than the focus window's.
//! - map focus (`src/core/window.c`, `meta_window_show`): a utility, toolbar,
//!   splash, dock, menu or notification, a zero `_NET_WM_USER_TIME`, a user
//!   time older than the focus window's, or a window that takes no input does
//!   not take the focus.
//! - startup ids go to `xdg_activation_v1`, whose compositor applies the same
//!   rule; the bridge never second-guesses a GNOME id.
//!
//! Deliberate deviation D1: mutter honours a timestamp of 0 and any X focus
//! change unconditionally (a hole it keeps for X11). Across applications, or
//! when a native window has the keyboard, the bridge refuses and asks for
//! attention instead; within the application it honours the request.

use std::collections::HashSet;

use crate::util::wire;

/// A shown window's `_NET_WM_WINDOW_TYPE`, as far as activation cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // the full type set mutter's map rule names; only some are built yet
pub enum WinType {
    Normal,
    Dialog,
    Utility,
    Toolbar,
    Splash,
    Dock,
    Menu,
    Notification,
    Other,
}

/// A startup id read from `_NET_STARTUP_ID`, as `xdg_activation_v1.activate`
/// can carry it whole: valid UTF-8, no NUL, not empty, and at most
/// [`wire::ACTIVATE_TOKEN`] bytes. A longer id is ignored, never cut (a cut id
/// names another launch, or none).
pub fn startup_id(value: &[u8]) -> Option<&str> {
    let id = std::str::from_utf8(value).ok()?;
    if id.is_empty() || id.contains('\0') {
        return None;
    }
    wire::ident(id, wire::ACTIVATE_TOKEN)
}

/// The startup ids handed to the desktop so far: an app that keeps its
/// property (GTK 3 on its client leader) must not activate on every
/// PropertyNotify, so each id is used once per bridge.
#[derive(Default)]
pub struct StartupIds {
    used: HashSet<String>,
}

impl StartupIds {
    /// Records `id`; whether it had not been used before.
    pub fn take(&mut self, id: &str) -> bool {
        self.used.insert(id.to_owned())
    }
}

/// Where a startup id came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // the Wayland origin is not seen yet; ids from both count the same
pub enum Origin {
    X11,
    Wayland,
}

/// Who holds the desktop's keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kbd {
    /// Nobody, or the desktop's focus is on the root/canvas.
    None,
    /// One of the bridge's shown windows: its X id and application.
    Ours { xid: u32, app: u32 },
    /// A window that is not the bridge's (a native GNOME app).
    Foreign,
}

/// The last user input the bridge knows of: its application, the compositor
/// time (Wayland ms) and the paired X server time (engine ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Input {
    pub app: u32,
    pub c_ms: u32,
    pub x_ms: u32,
}

/// What the bridge knows when a request is decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    pub keyboard: Kbd,
    pub last_input: Option<Input>,
    /// The requesting application is the keyboard owner's application.
    pub same_app: bool,
    /// The compositor's monotonic clock now, in ms.
    pub now_c_ms: u32,
    /// The focus window's `_NET_WM_USER_TIME`, when it has one.
    pub focus_user_time: Option<u32>,
}

/// An X client's request, as mutter receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Focus/Map/Startup are wired with their items; decide() covers them
pub enum Request {
    /// `_NET_ACTIVE_WINDOW`: data.l[0] is the source indication (1 app,
    /// 2 pager), data.l[1] the request's X timestamp.
    Activate { source: u32, x_time: u32 },
    /// A raise request; `user_time` is the window's `_NET_WM_USER_TIME`.
    Raise { user_time: Option<u32> },
    /// XSetInputFocus between an application's own toplevels.
    Focus,
    /// A window about to be mapped.
    Map {
        kind: WinType,
        user_time: Option<u32>,
        takes_input: bool,
    },
    /// An XDG activation id (startup notification).
    Startup { id: String, origin: Origin },
}

/// What to carry out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Do {
    /// Activate with this compositor timestamp.
    Activate(u32),
    /// Focus only, with this compositor timestamp.
    FocusOnly(u32),
    /// Raise without taking the focus.
    RaiseOnly,
    /// Pass the startup id to `xdg_activation_v1`.
    ActivateToken(String),
    /// Refuse the focus change and ask for attention instead.
    DemandAttention,
    /// Do not take the focus at map; `below` places the window below its
    /// parent, `attention` asks for attention.
    DenyMapFocus { below: bool, attention: bool },
    /// Nothing at all.
    Nothing,
}

/// Whether X timestamp `a` is not older than `b`, with the server clock's
/// 32-bit wrap (`a - b` in the lower half of the range).
fn not_older(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) < (1 << 31)
}

/// Translate an X server timestamp to the compositor's clock with the pair
/// recorded for the last input (`input.c_ms` is compositor, `input.x_ms` is
/// X server time).
pub fn translate(x_time: u32, input: Input) -> u32 {
    x_time.wrapping_add(input.c_ms.wrapping_sub(input.x_ms))
}

/// The `_NET_WM_USER_TIME` a window takes to map, in compositor time: 0
/// stays 0 (map without focus); another time is translated with the last
/// input's paired clocks. None: the window has no user time, or there is no
/// pair to translate it with (mutter then has no user time either).
pub fn map_user_time(user_time: Option<u32>, last_input: Option<Input>) -> Option<u32> {
    let user_time = user_time?;
    if user_time == 0 {
        return Some(0);
    }
    last_input.map(|input| translate(user_time, input))
}

fn decide_activate(source: u32, x_time: u32, f: &Facts) -> Do {
    // D1: a native window (or another application when we cannot tell) keeps
    // the keyboard; the extension's B1 check only knows the bridge's process.
    if matches!(f.keyboard, Kbd::Foreign) {
        return Do::DemandAttention;
    }
    // A pager is judged against the keyboard's owner (mutter trusts the
    // request of whoever has the keyboard), not against the target's client.
    let pager = source == 2;
    let same = if pager {
        matches!(f.keyboard, Kbd::Ours { .. })
    } else {
        f.same_app
    };
    if x_time == 0 {
        // D1: within the application (or from a pager on our keyboard) the
        // request is honoured; across applications it must not steal focus.
        return if same {
            Do::Activate(f.now_c_ms)
        } else {
            Do::DemandAttention
        };
    }
    if same {
        // An application holding the keyboard activates its own windows at
        // any time, whatever the event's age.
        return Do::Activate(
            f.last_input
                .map_or(f.now_c_ms, |input| translate(x_time, input)),
        );
    }
    // Across applications: not older than the last user input desktop-wide.
    match f.last_input {
        Some(input) => {
            if not_older(x_time, input.x_ms) {
                Do::Activate(translate(x_time, input))
            } else {
                Do::DemandAttention
            }
        }
        // No input the bridge knows of: let mutter's own last_user_time
        // check decide.
        None => Do::Activate(f.now_c_ms),
    }
}

fn decide_raise(user_time: Option<u32>, f: &Facts) -> Do {
    if f.same_app {
        return Do::RaiseOnly;
    }
    if !matches!(f.keyboard, Kbd::Foreign)
        && let Some(ut) = user_time
        && f.focus_user_time.is_none_or(|focus| not_older(ut, focus))
    {
        return Do::RaiseOnly;
    }
    Do::DemandAttention
}

fn decide_map(kind: WinType, user_time: Option<u32>, takes_input: bool, f: &Facts) -> Do {
    let modal = matches!(
        kind,
        WinType::Utility
            | WinType::Toolbar
            | WinType::Splash
            | WinType::Dock
            | WinType::Menu
            | WinType::Notification
    );
    let old = match (user_time, f.focus_user_time) {
        (Some(ut), Some(focus)) => !not_older(ut, focus),
        _ => false,
    };
    if modal || user_time == Some(0) || old || !takes_input {
        return Do::DenyMapFocus {
            below: matches!(
                kind,
                WinType::Utility
                    | WinType::Toolbar
                    | WinType::Splash
                    | WinType::Dock
                    | WinType::Menu
                    | WinType::Notification
            ),
            attention: !takes_input || user_time == Some(0) || old,
        };
    }
    Do::Nothing
}

/// Mutter's decision for `req` on the declared facts.
pub fn decide(req: &Request, f: &Facts) -> Do {
    match req {
        Request::Activate { source, x_time } => decide_activate(*source, *x_time, f),
        Request::Raise { user_time } => decide_raise(*user_time, f),
        Request::Focus => {
            if f.same_app {
                Do::FocusOnly(f.now_c_ms)
            } else {
                Do::DemandAttention
            }
        }
        Request::Map {
            kind,
            user_time,
            takes_input,
        } => decide_map(*kind, *user_time, *takes_input, f),
        Request::Startup { id, .. } => Do::ActivateToken(id.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(app: u32, c_ms: u32, x_ms: u32) -> Input {
        Input { app, c_ms, x_ms }
    }

    fn facts(keyboard: Kbd, same_app: bool, last: Option<Input>, now: u32) -> Facts {
        Facts {
            keyboard,
            last_input: last,
            same_app,
            now_c_ms: now,
            focus_user_time: None,
        }
    }

    fn ours(app: u32) -> Kbd {
        Kbd::Ours { xid: 0x40, app }
    }

    // mutter src/core/window.c: meta_window_activate_full, the same
    // application branch: it may activate at any time.
    #[test]
    fn same_app_activates_any_delay_translated() {
        let f = facts(ours(7), true, Some(input(7, 10_000, 5_000)), 20_000);
        // x_time 1 is long before the last input, but the app has the keyboard.
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 1
                },
                &f
            ),
            Do::Activate(5_001)
        );
        // and a fresh timestamp is translated with the same pair.
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 5_500
                },
                &f
            ),
            Do::Activate(10_500)
        );
    }

    // mutter src/core/window.c: meta_window_activate_full, the cross-app
    // branch: not older than the last user input desktop-wide.
    #[test]
    fn cross_app_honours_only_a_timestamp_not_older_than_the_last_input() {
        let f = facts(ours(7), false, Some(input(7, 10_000, 5_000)), 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 5_001
                },
                &f
            ),
            Do::Activate(10_001),
            "newer than the last input"
        );
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 5_000
                },
                &f
            ),
            Do::Activate(10_000),
            "equal is not older"
        );
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 4_999
                },
                &f
            ),
            Do::DemandAttention,
            "an old event must not steal the focus"
        );
    }

    // D1: mutter honours t = 0, even across applications; the bridge does
    // not reproduce that hole, but keeps the native same-app case.
    #[test]
    fn timestamp_zero_is_native_within_an_app_and_refused_across_apps() {
        let f = facts(ours(7), true, Some(input(7, 10_000, 5_000)), 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 0
                },
                &f
            ),
            Do::Activate(20_000)
        );
        let f = facts(ours(7), false, Some(input(7, 10_000, 5_000)), 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 0
                },
                &f
            ),
            Do::DemandAttention
        );
        // a native window has the keyboard: nothing an X app asks takes it.
        let f = facts(Kbd::Foreign, false, Some(input(7, 10_000, 5_000)), 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 0
                },
                &f
            ),
            Do::DemandAttention
        );
    }

    // mutter src/x11/window-x11.c: a pager (source 2) is trusted like the
    // keyboard's owner: whoever has the keyboard may activate another app's
    // window (xdotool windowactivate, wmctrl -a).
    #[test]
    fn a_pager_on_a_shown_apps_keyboard_activates_another_app() {
        let f = facts(ours(7), false, Some(input(7, 10_000, 5_000)), 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 2,
                    x_time: 0
                },
                &f
            ),
            Do::Activate(20_000),
            "xdotool and wmctrl send t = 0"
        );
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 2,
                    x_time: 4_000
                },
                &f
            ),
            Do::Activate(9_000),
            "the pager's own X timestamp is translated"
        );
    }

    #[test]
    fn a_pager_cannot_take_the_keyboard_from_a_native_window() {
        let f = facts(Kbd::Foreign, false, Some(input(7, 10_000, 5_000)), 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 2,
                    x_time: 5_000
                },
                &f
            ),
            Do::DemandAttention
        );
    }

    #[test]
    fn no_known_input_lets_mutter_decide_a_fresh_cross_app_request() {
        let f = facts(Kbd::None, false, None, 20_000);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 5_000
                },
                &f
            ),
            Do::Activate(20_000)
        );
    }

    #[test]
    fn translation_wraps_with_the_server_clock() {
        // The X clock wrapped between the last input and the request.
        let f = facts(ours(7), false, Some(input(7, 0x64, 0xffff_fff0)), 0x84);
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 0x10
                },
                &f
            ),
            Do::Activate(0x84)
        );
        // and an event from before the wrap is older.
        assert_eq!(
            decide(
                &Request::Activate {
                    source: 1,
                    x_time: 0xffff_ffe0
                },
                &f
            ),
            Do::DemandAttention
        );
    }

    // mutter src/core/window.c: meta_window_raise and the extension's
    // RaiseIf: same app, or a user time not older than the focus window's.
    #[test]
    fn raise_follows_the_keyboard_owner_or_the_user_time() {
        let f = facts(ours(7), true, None, 20_000);
        assert_eq!(
            decide(&Request::Raise { user_time: None }, &f),
            Do::RaiseOnly
        );
        let mut f = facts(ours(7), false, None, 20_000);
        f.focus_user_time = Some(100);
        assert_eq!(
            decide(
                &Request::Raise {
                    user_time: Some(100)
                },
                &f
            ),
            Do::RaiseOnly
        );
        assert_eq!(
            decide(
                &Request::Raise {
                    user_time: Some(99)
                },
                &f
            ),
            Do::DemandAttention
        );
        let f = facts(Kbd::Foreign, false, None, 20_000);
        assert_eq!(
            decide(
                &Request::Raise {
                    user_time: Some(100)
                },
                &f
            ),
            Do::DemandAttention
        );
    }

    // mutter src/core/window.c: meta_window_show, the types mutter does not
    // give the focus to.
    #[test]
    fn map_withholds_focus_from_transient_types_and_old_or_disabled_windows() {
        let f = facts(ours(7), false, None, 20_000);
        for kind in [
            WinType::Utility,
            WinType::Toolbar,
            WinType::Splash,
            WinType::Dock,
            WinType::Menu,
            WinType::Notification,
        ] {
            assert_eq!(
                decide(
                    &Request::Map {
                        kind,
                        user_time: Some(500),
                        takes_input: true
                    },
                    &f
                ),
                Do::DenyMapFocus {
                    below: true,
                    attention: false
                }
            );
        }
        assert_eq!(
            decide(
                &Request::Map {
                    kind: WinType::Normal,
                    user_time: Some(0),
                    takes_input: true
                },
                &f
            ),
            Do::DenyMapFocus {
                below: false,
                attention: true
            }
        );
        assert_eq!(
            decide(
                &Request::Map {
                    kind: WinType::Normal,
                    user_time: Some(500),
                    takes_input: false
                },
                &f
            ),
            Do::DenyMapFocus {
                below: false,
                attention: true
            }
        );
        let mut old = f;
        old.focus_user_time = Some(600);
        assert_eq!(
            decide(
                &Request::Map {
                    kind: WinType::Normal,
                    user_time: Some(500),
                    takes_input: true
                },
                &old
            ),
            Do::DenyMapFocus {
                below: false,
                attention: true
            }
        );
        assert_eq!(
            decide(
                &Request::Map {
                    kind: WinType::Normal,
                    user_time: Some(600),
                    takes_input: true
                },
                &old
            ),
            Do::Nothing
        );
    }

    #[test]
    fn map_user_time_is_translated_and_keeps_an_explicit_zero() {
        let i = input(7, 10_000, 5_000);
        assert_eq!(map_user_time(Some(0), Some(i)), Some(0));
        assert_eq!(map_user_time(Some(5_500), Some(i)), Some(10_500));
        assert_eq!(map_user_time(None, Some(i)), None);
        assert_eq!(map_user_time(Some(5_500), None), None);
    }

    #[test]
    fn startup_ids_go_to_the_compositor_untouched() {
        let f = facts(Kbd::Foreign, false, None, 20_000);
        assert_eq!(
            decide(
                &Request::Startup {
                    id: "org.gnome.Nautilus:123".into(),
                    origin: Origin::X11
                },
                &f
            ),
            Do::ActivateToken("org.gnome.Nautilus:123".into())
        );
    }

    #[test]
    fn x_focus_within_an_app_is_native_across_apps_demands_attention() {
        let f = facts(ours(7), true, None, 20_000);
        assert_eq!(decide(&Request::Focus, &f), Do::FocusOnly(20_000));
        let f = facts(ours(7), false, None, 20_000);
        assert_eq!(decide(&Request::Focus, &f), Do::DemandAttention);
    }

    #[test]
    fn startup_ids_must_fit_the_activation_request_whole() {
        assert_eq!(
            startup_id(b"gnome-shell/App/1-0-host_TIME42"),
            Some("gnome-shell/App/1-0-host_TIME42")
        );
        assert_eq!(startup_id(b""), None);
        assert_eq!(startup_id(b"gnome/App\0/1"), None);
        assert_eq!(startup_id(b"\xff\xfe"), None);
        let exact = "x".repeat(wire::ACTIVATE_TOKEN);
        assert_eq!(startup_id(exact.as_bytes()), Some(exact.as_str()));
        let long = "x".repeat(wire::ACTIVATE_TOKEN + 1);
        assert_eq!(
            startup_id(long.as_bytes()),
            None,
            "a longer id is ignored, never cut"
        );
    }

    #[test]
    fn a_startup_id_is_used_once_per_bridge() {
        let mut ids = StartupIds::default();
        assert!(ids.take("gnome-shell/App/1-0-host_TIME42"));
        assert!(!ids.take("gnome-shell/App/1-0-host_TIME42"));
        assert!(ids.take("gnome-shell/App/2-0-host_TIME43"));
    }
}
