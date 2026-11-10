//! GNOME's live settings for `-showwindows` decorations (design section 10
//! decision 3): `org.freedesktop.portal.Settings` (`Read` + `SettingChanged`)
//! with dconf (`ca.desrt.dconf`) as the fallback and the schema defaults last.
//!
//! The portal is the only interface that sees a per-application sandbox's view
//! of the settings; dconf is what GSettings itself reads, so a desktop without
//! a settings portal (`gnome` build on a non-GNOME session) still follows the
//! user. Both are D-Bus, through the `zbus` the `gnome` build already uses; no
//! GIO, no new crates.
//!
//! The watcher runs on its own thread and sends a whole [`Settings`] snapshot
//! on every change. The reverse thread applies it at its next dispatch (the
//! header is repainted only then, never per client frame).

use std::sync::mpsc::Sender;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

use super::decor::TitlebarAction;

/// The settings the header uses, as GNOME's defaults say them until a value
/// arrives.
#[derive(Clone, Debug)]
pub struct Settings {
    pub button_layout: String,
    pub double_click: TitlebarAction,
    pub middle_click: TitlebarAction,
    pub right_click: TitlebarAction,
    /// `org.gnome.desktop.interface font-name` (the system font): GNOME's own
    /// X11 frame titles with it in bold. `titlebar-font` and
    /// `titlebar-uses-system-font` are not read: neither mutter 50.1 nor
    /// gnome-shell 50.1 reads them, and its frame ignores them (measured).
    pub font_name: String,
    /// `org.gnome.desktop.interface text-scaling-factor` (0.5 to 3.0): the
    /// title is laid out at 96 x this dpi.
    pub text_scale: f64,
    /// `org.gnome.desktop.interface gtk-theme`: Yaru* gets Ubuntu's Yaru
    /// palette of the frame, anything else the upstream one.
    pub gtk_theme: String,
    pub dark: bool,
    pub accent: String,
    /// Where the values came from: "settings portal", "dconf" or "defaults".
    pub origin: &'static str,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            button_layout: "appmenu:minimize,maximize,close".into(),
            double_click: TitlebarAction::ToggleMaximize,
            middle_click: TitlebarAction::Lower,
            right_click: TitlebarAction::Menu,
            // GNOME 50's schema default
            font_name: "Adwaita Sans 11".into(),
            text_scale: 1.0,
            gtk_theme: super::decor::default_gtk_theme(
                std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            )
            .into(),
            dark: false,
            accent: "blue".into(),
            origin: "defaults",
        }
    }
}

/// The keys read, in the order `read_all` asks for them.
const KEYS: [(&str, &str); 9] = [
    (WM, "button-layout"),
    (WM, "action-double-click-titlebar"),
    (WM, "action-middle-click-titlebar"),
    (WM, "action-right-click-titlebar"),
    (IFACE, "font-name"),
    (IFACE, "text-scaling-factor"),
    (IFACE, "gtk-theme"),
    (IFACE, "color-scheme"),
    (IFACE, "accent-color"),
];

const WM: &str = "org.gnome.desktop.wm.preferences";
const IFACE: &str = "org.gnome.desktop.interface";

/// Starts the watcher thread; every snapshot (the first one included) arrives
/// on `tx`. Failure to reach the session bus sends the defaults.
pub fn watch(tx: Sender<Settings>) {
    let _ = std::thread::Builder::new()
        .name("decor-settings".into())
        .spawn(move || run(tx));
}

fn run(tx: Sender<Settings>) {
    let Ok(conn) = Connection::session() else {
        let _ = tx.send(Settings::default());
        return;
    };
    let mut s = read_all(&conn);
    let _ = tx.send(s.clone());
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    ) else {
        return;
    };
    let Ok(signals) = proxy.receive_signal("SettingChanged") else {
        return;
    };
    for msg in signals {
        let Ok((ns, key, value)) = msg.body().deserialize::<(String, String, OwnedValue)>() else {
            continue;
        };
        if apply(&mut s, &ns, &key, &value) {
            let _ = tx.send(s.clone());
        }
    }
}

/// Reads every key: the settings portal first, dconf for the keys the portal
/// does not answer (an older portal, a key it does not relay), defaults last.
fn read_all(conn: &Connection) -> Settings {
    let mut s = Settings::default();
    let mut portal = 0;
    let mut dconf = 0;
    for (ns, key) in KEYS {
        if let Some(v) = portal_read(conn, ns, key) {
            portal += 1;
            set(&mut s, key, &v);
        } else if let Some(v) = dconf_read(conn, ns, key) {
            dconf += 1;
            set(&mut s, key, &v);
        }
    }
    s.origin = if portal == KEYS.len() {
        "settings portal"
    } else if portal > 0 {
        "settings portal + dconf"
    } else if dconf > 0 {
        "dconf"
    } else {
        "defaults"
    };
    s
}

fn apply(s: &mut Settings, ns: &str, key: &str, value: &Value) -> bool {
    let known = matches!(ns, WM | IFACE);
    if !known {
        return false;
    }
    set(s, key, value)
}

fn set(s: &mut Settings, key: &str, value: &Value) -> bool {
    match key {
        "button-layout" => {
            let Some(v) = as_string(value) else {
                return false;
            };
            if s.button_layout == v {
                return false;
            }
            s.button_layout = v;
        }
        "action-double-click-titlebar" => {
            let Some(v) = as_string(value).and_then(|v| TitlebarAction::parse(&v)) else {
                return false;
            };
            if s.double_click == v {
                return false;
            }
            s.double_click = v;
        }
        "action-middle-click-titlebar" => {
            let Some(v) = as_string(value).and_then(|v| TitlebarAction::parse(&v)) else {
                return false;
            };
            if s.middle_click == v {
                return false;
            }
            s.middle_click = v;
        }
        "action-right-click-titlebar" => {
            let Some(v) = as_string(value).and_then(|v| TitlebarAction::parse(&v)) else {
                return false;
            };
            if s.right_click == v {
                return false;
            }
            s.right_click = v;
        }
        "text-scaling-factor" => {
            let Some(v) = as_f64(value).filter(|v| v.is_finite()) else {
                return false;
            };
            let v = v.clamp(0.5, 3.0);
            if s.text_scale == v {
                return false;
            }
            s.text_scale = v;
        }
        "gtk-theme" => {
            let Some(v) = as_string(value) else {
                return false;
            };
            if s.gtk_theme == v {
                return false;
            }
            s.gtk_theme = v;
        }
        "font-name" => {
            let Some(v) = as_string(value) else {
                return false;
            };
            if s.font_name == v {
                return false;
            }
            s.font_name = v;
        }
        "color-scheme" => {
            let Some(v) = as_string(value) else {
                return false;
            };
            let dark = v == "prefer-dark";
            if s.dark == dark {
                return false;
            }
            s.dark = dark;
        }
        "accent-color" => {
            let Some(v) = as_string(value) else {
                return false;
            };
            if s.accent == v {
                return false;
            }
            s.accent = v;
        }
        _ => return false,
    }
    true
}

fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::Value(inner) => as_string(inner),
        _ => None,
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::F64(f) => Some(*f),
        Value::Value(inner) => as_f64(inner),
        _ => None,
    }
}

/// `org.freedesktop.portal.Settings.Read(namespace, key) -> v`.
fn portal_read(conn: &Connection, ns: &str, key: &str) -> Option<OwnedValue> {
    let proxy = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .ok()?;
    let reply = proxy.call_method("Read", &(ns, key)).ok()?;
    let (v,): (OwnedValue,) = reply.body().deserialize().ok()?;
    Some(v)
}

/// dconf's `ca.desrt.dconf.Writer.Read(key) -> ay`, the value GSettings
/// stores for `ns.key` (the key path is the schema path).
fn dconf_read(conn: &Connection, ns: &str, key: &str) -> Option<OwnedValue> {
    let proxy = Proxy::new(
        conn,
        "ca.desrt.dconf",
        "/ca/desrt/dconf/Writer/user",
        "ca.desrt.dconf.Writer",
    )
    .ok()?;
    let path = format!("/{}/{}/", ns.replace('.', "/"), key);
    let reply = proxy.call_method("Read", &(path,)).ok()?;
    let (bytes,): (Vec<u8>,) = reply.body().deserialize().ok()?;
    // dconf returns the GVariant serialisation of the value: a string is
    // UTF-8 bytes without a length prefix, a double 8 little-endian bytes.
    match key {
        "text-scaling-factor" => {
            let b: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
            OwnedValue::try_from(Value::F64(f64::from_le_bytes(b))).ok()
        }
        _ => {
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            OwnedValue::try_from(Value::Str(
                std::str::from_utf8(&bytes[..end]).ok()?.to_string().into(),
            ))
            .ok()
        }
    }
}
