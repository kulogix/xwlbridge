//! GNOME's settings, mirrored onto the engine display: a faithful XSETTINGS
//! manager and `RESOURCE_MANAGER`, so X apps on `-showwindows` look and size
//! like the same apps on GNOME's own Xwayland (design section 4, phase 5).
//!
//! The bridge owns `_XSETTINGS_S0` only when no other manager owns it (on an
//! engine display there normally is none: gsd-xsettings runs on the desktop's
//! Xwayland); otherwise it leaves the existing manager alone and says so.
//!
//! The table is what `gsd-xsettings` publishes, derived the same way from
//! GNOME's settings: theme, icon and cursor theme, fonts and Xft rendering,
//! cursor size/blink, double-click and drag times, decoration layout, titlebar
//! actions, sounds, recent-files, accessibility, the scale/DPI keys and the
//! fixed GTK keys (palette, toolbar style, module list, session bus id...).
//! Values come from the settings portal (`org.freedesktop.portal.Settings`,
//! live `SettingChanged`) and fall back to GSettings through `gsettings`
//! (a poll of dconf for live changes), also while the portal does not answer:
//! no window waits for it longer than [`PORTAL_WAIT`], and its values are
//! taken when they come. The title bars of shown windows have the same source
//! (`decor_settings.rs`). An S change re-derives the DPI and
//! cursor-size keys; `Xft.dpi`/`Xft.*`/`Xcursor.*` in the root's
//! `RESOURCE_MANAGER` are kept in step, preserving other resources: written
//! when one of them changes and after each session script (`sessiond`).
//!
//! On an Xwayland display gsd-xsettings is that daemon; this is the same table
//! for the engine display. XSETTINGS wire format: freedesktop.org "XSETTINGS".

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{AnyError, decor_settings, gsettings};

/// One XSETTINGS value (an XSETTINGS integer is also how booleans travel).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Int(i32),
    Str(String),
}

impl Value {
    fn str(s: &str) -> Value {
        Value::Str(s.to_owned())
    }
    fn int(n: i64) -> Value {
        Value::Int(n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
    }
}

/// A GNOME setting as the portal/GSettings reader sees it.
#[derive(Clone, Debug, PartialEq)]
enum Setting {
    Bool(bool),
    Int(i64),
    Str(String),
    Double(f64),
}

/// One live change from the portal (`SettingChanged`) or `gsettings monitor`.
struct Change {
    key: String,
    value: Option<Setting>,
}

/// All the values a source has; an empty map is no answer.
#[derive(Default)]
struct All {
    map: BTreeMap<String, Setting>,
    bus_id: Option<String>,
    animations: Option<bool>,
}

/// What the thread of a source says: first all its values, then each change.
enum News {
    All(All),
    Change(Change),
    /// gnome-shell has said late whether animations are on.
    #[cfg(feature = "gnome")]
    Animations(bool),
}

/// The thread that reads and polls GSettings; it ends once `_wanted` is gone.
struct GsettingsWatch {
    rx: Receiver<News>,
    _wanted: Arc<()>,
}

/// The enabled and the disabled GTK modules of GSettings.
type ModuleLists = (Vec<String>, Vec<String>);

/// GNOME's settings and the threads that follow them.
pub struct GnomeSettings {
    map: BTreeMap<String, Setting>,
    bus_id: String,
    animations: bool,
    enabled_modules: Vec<String>,
    disabled_modules: Vec<String>,
    /// The settings portal, also while it has not answered.
    portal: Option<Receiver<News>>,
    /// GSettings, for as long as the portal has not answered.
    gsettings: Option<GsettingsWatch>,
    source: &'static str,
}

/// How long the first window waits for the settings portal. GNOME 50's took
/// 7 to 13 ms to answer, and 400 to 460 ms when the call had to start it (on a
/// machine under heavy load); after a login it can take minutes. GSettings,
/// read instead, has the same values, so a longer wait would only delay the
/// windows.
const PORTAL_WAIT: Duration = Duration::from_millis(500);

/// How long the first window then waits for GSettings (ten short processes,
/// 0.1 to 0.2 s in all), and in all for the GTK module lists, which come from
/// GSettings with either source.
const GSETTINGS_WAIT: Duration = Duration::from_secs(3);

const SCHEMAS: &[&str] = &[
    "org.gnome.desktop.interface",
    "org.gnome.desktop.wm.preferences",
    "org.gnome.desktop.peripherals.mouse",
    "org.gnome.desktop.sound",
    "org.gnome.desktop.privacy",
    "org.gnome.desktop.a11y",
    "org.gnome.desktop.a11y.interface",
    "org.gnome.desktop.background",
];

impl GnomeSettings {
    fn load() -> Self {
        #[cfg(feature = "gnome")]
        let portal = spawn_portal_watch(None);
        #[cfg(not(feature = "gnome"))]
        let portal = None;
        // (beside the wait for the portal: two processes, some 30 ms)
        let (tx, modules) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("gtk-modules".into())
            .spawn(move || {
                let list = |key| gsettings_strv("org.gnome.settings-daemon.plugins.xsettings", key);
                let _ = tx.send((list("enabled-gtk-modules"), list("disabled-gtk-modules")));
            });
        Self::first(portal, PORTAL_WAIT, spawn_gsettings_watch, &modules)
    }

    /// The first values: the portal's if it answers within `wait`, else
    /// GSettings'.
    fn first(
        portal: Option<Receiver<News>>,
        wait: Duration,
        fallback: impl FnOnce() -> GsettingsWatch,
        modules: &Receiver<ModuleLists>,
    ) -> GnomeSettings {
        let start = Instant::now();
        let mut me = Self {
            map: BTreeMap::new(),
            bus_id: String::new(),
            animations: false,
            enabled_modules: Vec::new(),
            disabled_modules: Vec::new(),
            portal: None,
            gsettings: None,
            source: "none",
        };
        if let Some(rx) = portal {
            match rx.recv_timeout(wait) {
                Ok(news) => {
                    me.hear("portal", news);
                }
                Err(RecvTimeoutError::Timeout) => crate::log!(
                    "settings: the settings portal did not answer in {} ms: GSettings' values until it does",
                    wait.as_millis()
                ),
                Err(RecvTimeoutError::Disconnected) => {}
            }
            me.portal = Some(rx);
        }
        if me.source == "none" {
            let watch = fallback();
            me.source = "gsettings";
            if let Ok(news) = watch.rx.recv_timeout(GSETTINGS_WAIT) {
                me.hear("gsettings", news);
            }
            me.gsettings = Some(watch);
            // (the portal may have answered by now)
            me.poll();
        }
        // (not there in time: none, as when they cannot be read)
        (me.enabled_modules, me.disabled_modules) = modules
            .recv_timeout(GSETTINGS_WAIT.saturating_sub(start.elapsed()))
            .unwrap_or_default();
        me
    }

    /// Applies everything the sources said since; true when anything changed.
    fn poll(&mut self) -> bool {
        let mut heard = Vec::new();
        if let Some(watch) = self.gsettings.as_ref() {
            heard.extend(watch.rx.try_iter().map(|news| ("gsettings", news)));
        }
        if let Some(rx) = self.portal.as_ref() {
            heard.extend(rx.try_iter().map(|news| ("portal", news)));
        }
        let mut changed = false;
        for (source, news) in heard {
            changed |= self.hear(source, news);
        }
        changed
    }

    /// Takes what `source` said; true when it is news.
    fn hear(&mut self, source: &'static str, news: News) -> bool {
        let all = match news {
            News::Change(Change { key, value }) => {
                match value {
                    Some(value) => self.map.insert(key, value),
                    None => self.map.remove(&key),
                };
                return true;
            }
            #[cfg(feature = "gnome")]
            News::Animations(on) => return std::mem::replace(&mut self.animations, on) != on,
            News::All(all) if all.map.is_empty() => return false,
            News::All(all) => all,
        };
        if source == "portal" && self.gsettings.take().is_some() {
            crate::log!(
                "settings: the settings portal has answered ({} keys): its values from now on",
                all.map.len()
            );
        }
        self.source = source;
        // over what is there: a key that this source does not have keeps the
        // value another one gave
        let mut changed = false;
        for (key, value) in all.map {
            if self.map.get(&key) != Some(&value) {
                self.map.insert(key, value);
                changed = true;
            }
        }
        if let Some(id) = all.bus_id.filter(|id| *id != self.bus_id) {
            self.bus_id = id;
            changed = true;
        }
        if let Some(on) = all.animations.filter(|on| *on != self.animations) {
            self.animations = on;
            changed = true;
        }
        changed
    }

    /// Where the values come from, for the title bars' log line.
    pub fn origin(&self) -> &'static str {
        match self.source {
            "portal" => "settings portal",
            _ if self.map.is_empty() => "defaults",
            _ => "GSettings",
        }
    }

    fn get(&self, schema: &str, key: &str) -> Option<&Setting> {
        self.map.get(&format!("{schema}:{key}"))
    }

    pub fn string(&self, schema: &str, key: &str, default: &str) -> String {
        match self.get(schema, key) {
            Some(Setting::Str(s)) => s.clone(),
            _ => default.to_owned(),
        }
    }

    fn int(&self, schema: &str, key: &str, default: i64) -> i64 {
        match self.get(schema, key) {
            Some(Setting::Int(n)) => *n,
            _ => default,
        }
    }

    pub fn double(&self, schema: &str, key: &str, default: f64) -> f64 {
        match self.get(schema, key) {
            Some(Setting::Double(n)) => *n,
            Some(Setting::Int(n)) => *n as f64,
            _ => default,
        }
    }

    fn boolean(&self, schema: &str, key: &str, default: bool) -> bool {
        match self.get(schema, key) {
            Some(Setting::Bool(b)) => *b,
            Some(Setting::Int(n)) => *n != 0,
            _ => default,
        }
    }
}

/// The `_XSETTINGS_SETTINGS` property bytes (native little-endian, as the
/// spec's byte-order field says LSBFirst). Every entry carries the serial at
/// which it last changed, as `gsd-xsettings` does.
fn encode(
    settings: &BTreeMap<String, Value>,
    serial: u32,
    last_change: &BTreeMap<String, u32>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(2048);
    out.push(0); // LSBFirst
    out.extend_from_slice(&[0; 3]);
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(settings.len() as u32).to_le_bytes());
    for (name, value) in settings {
        let nb = name.as_bytes();
        // XSETTINGS: 0 = Integer, 1 = String
        let kind = u8::from(matches!(value, Value::Str(_)));
        out.push(kind);
        out.push(0);
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(nb);
        out.resize(out.len() + (4 - nb.len() % 4) % 4, 0);
        out.extend_from_slice(
            &last_change
                .get(name)
                .copied()
                .unwrap_or(serial)
                .to_le_bytes(),
        );
        match value {
            Value::Int(v) => out.extend_from_slice(&v.to_le_bytes()),
            Value::Str(s) => {
                let vb = s.as_bytes();
                out.extend_from_slice(&(vb.len() as u32).to_le_bytes());
                out.extend_from_slice(vb);
                out.resize(out.len() + (4 - vb.len() % 4) % 4, 0);
            }
        }
    }
    out
}

/// The default colour palette string gsd-xsettings publishes.
const COLOR_PALETTE: &str = "black:white:gray50:red:purple:blue:light blue:green:yellow:orange:lavender:brown:goldenrod4:dodger blue:pink:light green:gray10:gray30:gray75:gray90";

/// The 1x scale/DPI table, for when GNOME's settings cannot be read at all:
/// today's 0.2.0 behaviour, so the engine still tells apps the scale.
fn basic_values(s: u32) -> BTreeMap<String, Value> {
    let s = s.max(1);
    let mut m = BTreeMap::new();
    m.insert("Gdk/WindowScalingFactor".into(), Value::int(i64::from(s)));
    m.insert("Gdk/UnscaledDPI".into(), Value::int(96 * 1024));
    m.insert("Xft/DPI".into(), Value::int(96 * i64::from(s) * 1024));
    m.insert("Gtk/CursorThemeSize".into(), Value::int(24 * i64::from(s)));
    m
}

/// Translates a GNOME/WM button layout (`appmenu:close`) into GTK's
/// (`menu:close`), exactly like gsd-xsettings' `translate_wm_button_layout_to_gtk`.
fn gtk_button_layout(layout: &str) -> String {
    fn buttons(part: &str) -> Vec<&'static str> {
        part.split(',')
            .filter_map(|b| match b {
                "menu" => Some("icon"),
                "appmenu" => Some("menu"),
                "minimize" => Some("minimize"),
                "maximize" => Some("maximize"),
                "close" => Some("close"),
                _ => None,
            })
            .collect()
    }
    match layout.split_once(':') {
        Some((left, right)) => format!("{}:{}", buttons(left).join(","), buttons(right).join(",")),
        None => buttons(layout).join(","),
    }
}

fn hint_style(hint: &str) -> &'static str {
    match hint {
        "none" => "hintnone",
        "medium" => "hintmedium",
        "full" => "hintfull",
        _ => "hintslight",
    }
}

fn rgba_order(aa: &str, order: &str) -> &'static str {
    if aa != "rgba" {
        return "none";
    }
    match order {
        "rgba" => "rgba",
        "bgr" => "bgr",
        "vrgb" => "vrgb",
        "vbgr" => "vbgr",
        _ => "rgb",
    }
}

/// The GTK modules gsd-xsettings would publish: the `.desktop` module files in
/// gsd's module directory (conditions read from GNOME's settings), plus the
/// enabled and minus the disabled GSettings lists.
fn gtk_modules(g: &GnomeSettings) -> String {
    let mut dirs: Vec<String> = Vec::new();
    if let Ok(d) = std::env::var("GSD_gtk_modules_dir")
        && !d.is_empty()
    {
        dirs.push(d);
    }
    for d in [
        "/usr/lib/gnome-settings-daemon-3.0/gtk-modules",
        "/usr/lib/unity-settings-daemon-1.0/gtk-modules",
        "/usr/lib64/gnome-settings-daemon-3.0/gtk-modules",
        "/usr/lib/gnome-settings-daemon/gtk-modules",
    ] {
        if !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_owned());
        }
    }
    // gsd-xsettings iterates a GHashTable of module files; GNOME's own
    // Xwayland publishes canberra first, then the AT-SPI pair. Sort the
    // module *groups* (canberra-gtk-module < gail:atk-bridge) and keep each
    // group's own colon order, which reproduces that string.
    let mut groups: Vec<String> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(name.ends_with(".desktop") || name.ends_with(".gtk-module")) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut module = None;
            let mut schema = None;
            let mut key = None;
            let mut in_group = false;
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_group = line == "[GTK Module]";
                    continue;
                }
                if !in_group {
                    continue;
                }
                if let Some(v) = line.strip_prefix("X-GTK-Module-Name=") {
                    module = Some(v.trim().to_owned());
                } else if let Some(v) = line.strip_prefix("X-GTK-Module-Enabled-Schema=") {
                    schema = Some(v.trim().to_owned());
                } else if let Some(v) = line.strip_prefix("X-GTK-Module-Enabled-Key=") {
                    key = Some(v.trim().to_owned());
                }
            }
            let Some(module) = module else { continue };
            let enabled = match (schema.as_deref(), key.as_deref()) {
                (Some(schema), Some(key)) => g.boolean(schema, key, true),
                _ => true,
            };
            if enabled && !groups.iter().any(|x| x == &module) {
                groups.push(module);
            }
        }
    }
    for m in &g.enabled_modules {
        if !m.is_empty() && !groups.iter().any(|x| x == m) {
            groups.push(m.clone());
        }
    }
    groups.sort();
    let mut found: Vec<String> = Vec::new();
    for group in groups {
        for m in group.split(':') {
            if !m.is_empty()
                && !found.iter().any(|x| x == m)
                && !g.disabled_modules.iter().any(|d| d == m)
            {
                found.push(m.to_owned());
            }
        }
    }
    found.join(":")
}

/// The full XSETTINGS table gsd-xsettings publishes, for scale `s`.
fn derive(g: &GnomeSettings, s: u32) -> BTreeMap<String, Value> {
    let s = s.max(1);
    let scale = f64::from(s);
    let iface = "org.gnome.desktop.interface";
    let wm = "org.gnome.desktop.wm.preferences";
    let mouse = "org.gnome.desktop.peripherals.mouse";
    let sound = "org.gnome.desktop.sound";
    let privacy = "org.gnome.desktop.privacy";
    let a11y = "org.gnome.desktop.a11y";

    let text_scale = g.double(iface, "text-scaling-factor", 1.0).max(0.1);
    let dpi = 96.0 * text_scale;
    let unscaled_dpi = (dpi * 1024.0) as i64;
    let scaled_dpi = (dpi * scale * 1024.0) as i64;
    let aa = g.string(iface, "font-antialiasing", "grayscale");
    let hint = g.string(iface, "font-hinting", "slight");
    let hintstyle = hint_style(&hint);
    let order = g.string(iface, "font-rgba-order", "rgb");
    let high_contrast = g.boolean("org.gnome.desktop.a11y.interface", "high-contrast", false);
    let cursor_size = g.int(iface, "cursor-size", 24).max(1);
    let cursor_theme = g.string(iface, "cursor-theme", "Adwaita");
    let theme = if high_contrast {
        "HighContrast".to_owned()
    } else {
        g.string(iface, "gtk-theme", "Adwaita")
    };
    let im_module = {
        let m = g.string(iface, "gtk-im-module", "");
        if m.is_empty() { "ibus".to_owned() } else { m }
    };

    let mut m = BTreeMap::new();
    macro_rules! put_i {
        ($k:expr, $v:expr $(,)?) => {
            m.insert($k.to_owned(), Value::int($v));
        };
    }
    macro_rules! put_s {
        ($k:expr, $v:expr $(,)?) => {
            m.insert($k.to_owned(), Value::str($v));
        };
    }

    put_s!("Net/ThemeName", &theme);
    put_s!("Net/IconThemeName", &g.string(iface, "icon-theme", "Yaru"));
    put_s!("Net/FallbackIconTheme", "gnome");
    put_s!(
        "Net/SoundThemeName",
        &g.string(sound, "theme-name", "freedesktop"),
    );
    put_i!(
        "Net/EnableEventSounds",
        i64::from(g.boolean(sound, "event-sounds", true)),
    );
    put_i!(
        "Net/EnableInputFeedbackSounds",
        i64::from(g.boolean(sound, "input-feedback-sounds", true)),
    );
    put_i!(
        "Net/CursorBlink",
        i64::from(g.boolean(iface, "cursor-blink", true)),
    );
    put_i!(
        "Net/CursorBlinkTime",
        g.int(iface, "cursor-blink-time", 1200),
    );
    put_i!("Net/DoubleClickTime", g.int(mouse, "double-click", 400));
    put_i!("Net/DndDragThreshold", g.int(mouse, "drag-threshold", 8));

    put_s!("Gtk/FontName", &g.string(iface, "font-name", "Sans 11"));
    put_s!(
        "Gtk/KeyThemeName",
        &g.string(iface, "gtk-key-theme", "Default"),
    );
    put_s!("Gtk/CursorThemeName", &cursor_theme);
    put_i!("Gtk/CursorThemeSize", cursor_size * i64::from(s));
    put_i!(
        "Gtk/CursorBlinkTimeout",
        g.int(iface, "cursor-blink-timeout", 10),
    );
    put_i!(
        "Gtk/EnablePrimaryPaste",
        i64::from(g.boolean(iface, "gtk-enable-primary-paste", true)),
    );
    put_i!(
        "Gtk/OverlayScrolling",
        i64::from(g.boolean(iface, "overlay-scrolling", true)),
    );
    put_i!(
        "Gtk/RecentFilesMaxAge",
        g.int(privacy, "recent-files-max-age", -1),
    );
    put_i!(
        "Gtk/RecentFilesEnabled",
        i64::from(g.boolean(privacy, "remember-recent-files", true)),
    );
    put_s!(
        "Gtk/DecorationLayout",
        &gtk_button_layout(&g.string(wm, "button-layout", "appmenu:close")),
    );
    put_s!(
        "Gtk/TitlebarDoubleClick",
        &g.string(wm, "action-double-click-titlebar", "toggle-maximize"),
    );
    put_s!(
        "Gtk/TitlebarMiddleClick",
        &g.string(wm, "action-middle-click-titlebar", "none"),
    );
    put_s!(
        "Gtk/TitlebarRightClick",
        &g.string(wm, "action-right-click-titlebar", "menu"),
    );
    // Gtk/EnableAnimations is only published when gnome-shell says animations
    // are on; gsd-xsettings' initial state is false and it does not publish a
    // false value at startup (the key is absent, as on a stock GNOME 50).
    if g.animations {
        put_i!("Gtk/EnableAnimations", 1);
    }
    put_i!(
        "Gtk/KeynavUseCaret",
        i64::from(g.boolean(a11y, "always-show-text-caret", false)),
    );
    put_i!(
        "Gtk/ShowStatusShapes",
        i64::from(g.boolean(
            "org.gnome.desktop.a11y.interface",
            "show-status-shapes",
            false,
        )),
    );
    put_i!(
        "Gtk/ShellShowsDesktop",
        i64::from(g.boolean("org.gnome.desktop.background", "show-desktop-icons", true)),
    );

    // fixed entries (gsd-xsettings fixed_entries[])
    put_i!("Gtk/MenuImages", 0);
    put_i!("Gtk/ButtonImages", 0);
    put_i!("Gtk/ShowInputMethodMenu", 0);
    put_i!("Gtk/ShowUnicodeMenu", 0);
    put_i!("Gtk/AutoMnemonics", 1);
    put_i!("Gtk/DialogsUseHeader", 1);
    put_i!("Gtk/ShellShowsAppMenu", 0);
    put_i!("Gtk/CanChangeAccels", 0);
    put_i!("Gtk/TimeoutInitial", 200);
    put_i!("Gtk/TimeoutRepeat", 20);
    put_s!("Gtk/ColorPalette", COLOR_PALETTE);
    put_s!("Gtk/ColorScheme", "");
    put_s!("Gtk/ToolbarStyle", "both-horiz");
    put_s!("Gtk/ToolbarIconSize", "large");
    put_s!("Gtk/IMPreeditStyle", "callback");
    put_s!("Gtk/IMStatusStyle", "callback");
    put_s!("Gtk/MenuBarAccel", "F10");
    put_s!("Gtk/SessionBusId", &g.bus_id);
    put_s!("Gtk/Modules", &gtk_modules(g));
    put_s!("Gtk/IMModule", &im_module);

    // Xft and the scale/DPI keys
    put_i!("Xft/Antialias", i64::from(aa != "none"));
    put_i!("Xft/Hinting", i64::from(hint != "none"));
    put_s!("Xft/HintStyle", hintstyle);
    put_s!("Xft/RGBA", rgba_order(&aa, &order));
    put_i!("Gdk/WindowScalingFactor", i64::from(s));
    put_i!("Gdk/UnscaledDPI", unscaled_dpi);
    put_i!("Xft/DPI", scaled_dpi);

    m
}

/// The `RESOURCE_MANAGER` lines gsd-xsettings writes (`Xft.*`, `Xcursor.*`).
/// `xrdb` (00-xrdb ran) supplies `*customization` itself.
fn resources(g: &GnomeSettings, s: u32, xrdb: bool) -> BTreeMap<String, String> {
    let iface = "org.gnome.desktop.interface";
    let s = s.max(1);
    let text_scale = g.double(iface, "text-scaling-factor", 1.0).max(0.1);
    let dpi = (96.0 * text_scale * f64::from(s) + 0.5) as i64;
    let aa = g.string(iface, "font-antialiasing", "grayscale");
    let hint = g.string(iface, "font-hinting", "slight");
    let order = g.string(iface, "font-rgba-order", "rgb");
    let cursor_size = g.int(iface, "cursor-size", 24).max(1) * i64::from(s);
    let cursor_theme = g.string(iface, "cursor-theme", "Adwaita");
    let mut m = BTreeMap::new();
    // Xwayland's root has this; Xt apps read it to load their colour
    // app-defaults. gsd-xsettings leaves it in place, and 00-xrdb supplies the
    // distribution's own while the bridge runs the Xwayland-session.d scripts.
    if !xrdb {
        m.insert("*customization".into(), "-color".into());
    }
    m.insert("Xft.dpi".into(), dpi.to_string());
    m.insert("Xft.antialias".into(), i64::from(aa != "none").to_string());
    m.insert("Xft.hinting".into(), i64::from(hint != "none").to_string());
    m.insert("Xft.hintstyle".into(), hint_style(&hint).to_owned());
    m.insert("Xft.rgba".into(), rgba_order(&aa, &order).to_owned());
    m.insert("Xcursor.size".into(), cursor_size.to_string());
    m.insert("Xcursor.theme".into(), cursor_theme);
    m
}

fn basic_resources(s: u32) -> BTreeMap<String, String> {
    let s = s.max(1);
    let mut m = BTreeMap::new();
    m.insert("Xft.dpi".into(), (96 * s).to_string());
    m.insert("Xcursor.size".into(), (24 * s).to_string());
    m
}

/// Merges our resource lines into the existing `RESOURCE_MANAGER` text,
/// keeping every other line byte for byte (gsd-xsettings updates in place and
/// leaves the rest of XResourceManagerString alone; a user's file may be
/// Latin-1).
fn merge_resources(old: &[u8], ours: &BTreeMap<String, String>) -> Vec<u8> {
    let mut out = Vec::with_capacity(old.len() + 256);
    for line in old.split_inclusive(|&b| b == b'\n') {
        let key = line.split(|&b| b == b':').next().unwrap_or_default();
        if !ours.keys().any(|k| k.as_bytes() == key.trim_ascii()) {
            out.extend_from_slice(line);
        }
    }
    if out.last().is_some_and(|&b| b != b'\n') {
        out.push(b'\n');
    }
    for (k, v) in ours {
        out.extend_from_slice(format!("{k}:\t{v}\n").as_bytes());
    }
    out
}

/// The manager on one X connection. Dropping it leaves the selection and the
/// resource property as they are (the bridge's connection normally outlives
/// the process).
pub struct Settings {
    pub owner: Window,
    /// The `_XSETTINGS_S0` selection atom (for the `MANAGER` announcement).
    selection: u32,
    prop: u32,
    resource_manager: u32,
    /// Our resource lines as last written.
    resources: BTreeMap<String, String>,
    serial: u32,
    /// The scale currently published (0: not installed).
    pub scale: u32,
    active: bool,
    gnome: Option<GnomeSettings>,
    current: BTreeMap<String, Value>,
    last_change: BTreeMap<String, u32>,
    /// There are title bars, which take their settings from here too.
    title_bars: bool,
    /// What they have, and whether GNOME's settings changed since.
    bars: Option<decor_settings::Settings>,
    bars_due: bool,
}

impl Settings {
    /// Takes `_XSETTINGS_S0` if no other manager owns it and publishes S = 1.
    /// A selection held by someone else is left alone (`active` false).
    /// GNOME's settings are read here, for the apps and, with `title_bars`
    /// also where another manager has the apps, for [`Settings::title_bars`].
    pub fn install(
        conn: &RustConnection,
        root: Window,
        title_bars: bool,
    ) -> Result<Settings, AnyError> {
        Self::install_with(conn, root, title_bars, GnomeSettings::load)
    }

    fn install_with(
        conn: &RustConnection,
        root: Window,
        title_bars: bool,
        load: impl FnOnce() -> GnomeSettings,
    ) -> Result<Settings, AnyError> {
        let atom = |name: &[u8]| -> Result<u32, AnyError> {
            Ok(conn.intern_atom(false, name)?.reply()?.atom)
        };
        let selection = atom(b"_XSETTINGS_S0")?;
        let prop = atom(b"_XSETTINGS_SETTINGS")?;
        let resource_manager = atom(b"RESOURCE_MANAGER")?;
        let owner = conn.generate_id()?;
        // 1x1 InputOnly, off-screen: a selection owner needs a window
        conn.create_window(
            0,
            owner,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )?;
        let mut me = Settings {
            owner,
            selection,
            prop,
            resource_manager,
            resources: BTreeMap::new(),
            serial: 0,
            scale: 0,
            active: false,
            gnome: None,
            current: BTreeMap::new(),
            last_change: BTreeMap::new(),
            title_bars,
            bars: None,
            bars_due: title_bars,
        };
        me.active = me.take_selection(conn)?;
        if !me.active && !title_bars {
            return Ok(me);
        }
        let gnome = load();
        if me.active {
            crate::log!(
                "settings: mirroring GNOME's settings ({} keys) as XSETTINGS, source {}",
                gnome.map.len(),
                gnome.source
            );
        }
        me.gnome = Some(gnome);
        if me.active {
            me.publish(conn, 1)?;
        }
        Ok(me)
    }

    /// Whether the XSETTINGS manager's selection is ours now.
    fn take_selection(&self, conn: &RustConnection) -> Result<bool, AnyError> {
        let (owner, selection) = (self.owner, self.selection);
        let current = conn.get_selection_owner(selection)?.reply()?.owner;
        if current != x11rb::NONE && current != owner {
            crate::log!(
                "settings: _XSETTINGS_S0 is owned by 0x{current:x}; leaving that manager in charge (no bridge XSETTINGS)"
            );
            return Ok(false);
        }
        // CurrentTime: the server takes the request's time (a selection
        // owner with no competing manager does not need a real timestamp)
        conn.set_selection_owner(owner, selection, x11rb::CURRENT_TIME)?;
        conn.sync()?;
        if conn.get_selection_owner(selection)?.reply()?.owner != owner {
            crate::log!("settings: another XSETTINGS manager took _XSETTINGS_S0; not publishing");
            return Ok(false);
        }
        Ok(true)
    }

    /// The title bars' settings when they are new: from [`Settings::install`]
    /// on, which has waited for them, so before the first window.
    pub fn title_bars(&mut self) -> Option<decor_settings::Settings> {
        if !std::mem::take(&mut self.bars_due) {
            return None;
        }
        let bars = decor_settings::Settings::from(self.gnome.as_ref()?);
        if self.bars.as_ref() == Some(&bars) {
            return None;
        }
        self.bars = Some(bars);
        self.bars.clone()
    }

    /// Tells every client that there is an XSETTINGS manager now (the spec's `MANAGER`
    /// ClientMessage: SelectionTime, the selection atom, the owner window). Without it a client
    /// that was already connected when the bridge took the selection only learns of the
    /// settings from a property change.
    fn announce(&self, conn: &RustConnection, selection: u32) -> Result<(), AnyError> {
        let manager = conn.intern_atom(false, b"MANAGER")?.reply()?.atom;
        let mut data = [0u32; 5];
        data[..3].copy_from_slice(&[x11rb::CURRENT_TIME, selection, self.owner]);
        let event = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: conn.setup().roots[0].root,
            type_: manager,
            data: data.into(),
        };
        conn.send_event(
            false,
            conn.setup().roots[0].root,
            EventMask::STRUCTURE_NOTIFY,
            event,
        )?;
        conn.flush()?;
        Ok(())
    }

    /// Publishes S (the X scale) if it changed, and any live GNOME setting
    /// changes. Called from the reverse event loop, which is also the only
    /// place the X connection is used.
    pub fn update(&mut self, conn: &RustConnection, scale: u32) -> Result<(), AnyError> {
        let news = self.gnome.as_mut().is_some_and(GnomeSettings::poll);
        self.bars_due |= news && self.title_bars;
        if self.active && (news || scale.max(1) != self.scale) {
            self.publish(conn, scale.max(1))?;
        }
        Ok(())
    }

    fn publish(&mut self, conn: &RustConnection, scale: u32) -> Result<(), AnyError> {
        let scale = scale.max(1);
        let table = match self.gnome.as_ref() {
            Some(g) => derive(g, scale),
            None => basic_values(scale),
        };
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        let mut changed: Vec<String> = Vec::new();
        for (k, v) in &table {
            if self.current.get(k) != Some(v) {
                self.last_change.insert(k.clone(), serial);
                changed.push(k.clone());
            }
        }
        self.current = table;
        let data = encode(&self.current, serial, &self.last_change);
        conn.change_property8(PropMode::REPLACE, self.owner, self.prop, self.prop, &data)?;
        self.publish_resources(conn, scale)?;
        // (re-)announce on every change too: a client that connected after the manager
        // took the selection still learns that the settings it has are new
        self.announce(conn, self.selection)?;
        conn.sync()?;
        // the distribution's Xwayland-session.d scripts wait for this first
        // XSETTINGS/RESOURCE_MANAGER publish on the engine display
        crate::xvfb::sessiond::published();
        self.scale = scale;
        let keys = self.current.len();
        if changed.is_empty() {
            crate::log!(
                "settings: XSETTINGS serial {serial}: {keys} keys at S={scale} (Xft.dpi={}, Xft/DPI={})",
                self.resources
                    .get("Xft.dpi")
                    .map(String::as_str)
                    .unwrap_or("?"),
                self.current
                    .get("Xft/DPI")
                    .map(|v| match v {
                        Value::Int(n) => n.to_string(),
                        Value::Str(s) => s.clone(),
                    })
                    .unwrap_or_default()
            );
        } else {
            crate::log!(
                "settings: XSETTINGS serial {serial}: {keys} keys at S={scale}, changed {}",
                changed.join(", ")
            );
        }
        Ok(())
    }

    /// A session script has ended (`sessiond::take_ended`): our resource lines
    /// are written again. `xrdb -merge` (`00-xrdb`) writes the whole text back
    /// as it was when it started, so with our lines of that time, and the
    /// user's file may have such lines too. gsd-xsettings waits for its scripts
    /// and then does the same.
    pub fn script_ended(&mut self, conn: &RustConnection) -> Result<(), AnyError> {
        self.resources.clear();
        if self.active {
            self.publish_resources(conn, self.scale)?;
        }
        Ok(())
    }

    /// Our resource lines for `scale`, if they are others than last time: what
    /// a program sets later (`xrdb -merge`) stays until then, as on GNOME's own
    /// Xwayland.
    fn publish_resources(&mut self, conn: &RustConnection, scale: u32) -> Result<(), AnyError> {
        let res = match self.gnome.as_ref() {
            Some(g) => resources(g, scale, crate::xvfb::sessiond::xrdb_ran()),
            None => basic_resources(scale),
        };
        if res != self.resources {
            self.set_resource_manager(conn, &res)?;
            self.resources = res;
        }
        Ok(())
    }

    /// Replaces the Xft/Xcursor resources in the root's RESOURCE_MANAGER,
    /// keeping the other resource lines. Read and written under one server
    /// grab: a line that a script's `xrdb` wrote in between would be lost.
    fn set_resource_manager(
        &self,
        conn: &RustConnection,
        ours: &BTreeMap<String, String>,
    ) -> Result<(), AnyError> {
        // RESOURCE_MANAGER lives on the root
        let root = conn.setup().roots[0].root;
        conn.grab_server()?;
        let old = conn
            .get_property(
                false,
                root,
                self.resource_manager,
                AtomEnum::STRING,
                0,
                u32::MAX / 4,
            )?
            .reply()
            .ok()
            .map(|r| r.value)
            .unwrap_or_default();
        conn.change_property8(
            PropMode::REPLACE,
            root,
            self.resource_manager,
            AtomEnum::STRING,
            &merge_resources(&old, ours),
        )?;
        conn.ungrab_server()?;
        conn.flush()?;
        Ok(())
    }
}

// ---- reading GNOME's settings ----

#[cfg(feature = "gnome")]
fn setting_from_zv(v: &zbus::zvariant::OwnedValue) -> Option<Setting> {
    use zbus::zvariant::Value as V;
    match &**v {
        V::Bool(b) => Some(Setting::Bool(*b)),
        V::U8(n) => Some(Setting::Int(i64::from(*n))),
        V::I16(n) => Some(Setting::Int(i64::from(*n))),
        V::U16(n) => Some(Setting::Int(i64::from(*n))),
        V::I32(n) => Some(Setting::Int(i64::from(*n))),
        V::U32(n) => Some(Setting::Int(i64::from(*n))),
        V::I64(n) => Some(Setting::Int(*n)),
        V::U64(n) => i64::try_from(*n).ok().map(Setting::Int),
        V::F64(n) => Some(Setting::Double(*n)),
        V::Str(s) => Some(Setting::Str(s.to_string())),
        V::ObjectPath(p) => Some(Setting::Str(p.to_string())),
        _ => None,
    }
}

/// The settings portal's news, from a thread of its own; None: no thread.
#[cfg(feature = "gnome")]
fn spawn_portal_watch(address: Option<String>) -> Option<Receiver<News>> {
    use super::portal;

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("gnome-settings".into())
        .spawn(move || {
            portal::follow(address.as_deref(), SCHEMAS, |news| {
                let news = match news {
                    portal::News::All(values, bus) => {
                        let animations = animations_enabled(&bus);
                        let busy = matches!(&animations, Err(zbus::Error::InputOutput(e))
                            if e.kind() == std::io::ErrorKind::TimedOut);
                        let all = News::All(portal_all(&values, &bus, animations.ok()));
                        if busy {
                            // (gnome-shell at a login: once more, now that
                            // the values are on their way)
                            if tx.send(all).is_err() {
                                return false;
                            }
                            match animations_enabled(&bus) {
                                Ok(on) => News::Animations(on),
                                Err(_) => return true,
                            }
                        } else {
                            all
                        }
                    }
                    portal::News::Changed(schema, key, value) => match setting_from_zv(&value) {
                        Some(value) => News::Change(Change {
                            key: format!("{schema}:{key}"),
                            value: Some(value),
                        }),
                        None => return true,
                    },
                    portal::News::Nothing(why) => {
                        crate::vlog!("settings: nothing from the settings portal: {why}");
                        News::All(All::default())
                    }
                };
                tx.send(news).is_ok()
            });
        })
        .ok()?;
    Some(rx)
}

/// Whether gnome-shell's animations are on, where gsd-xsettings has it from.
#[cfg(feature = "gnome")]
fn animations_enabled(bus: &zbus::blocking::Connection) -> zbus::Result<bool> {
    // (asked by its name, not through a Proxy: that has no limit on properties)
    let reply = bus.call_method(
        Some("org.gnome.Shell.Introspect"),
        "/org/gnome/Shell/Introspect",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.gnome.Shell.Introspect", "AnimationsEnabled"),
    )?;
    let value: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
    Ok(bool::try_from(value)?)
}

/// The portal's values, with the session bus's id and gnome-shell's
/// `animations`.
#[cfg(feature = "gnome")]
fn portal_all(
    values: &super::portal::Values,
    bus: &zbus::blocking::Connection,
    animations: Option<bool>,
) -> All {
    let mut map = BTreeMap::new();
    for (schema, keys) in values {
        for (key, value) in keys {
            if let Some(v) = setting_from_zv(value) {
                map.insert(format!("{schema}:{key}"), v);
            }
        }
    }
    let bus_id = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetId",
            &(),
        )
        .and_then(|m| m.body().deserialize::<String>());
    All {
        map,
        bus_id: bus_id.ok(),
        animations,
    }
}

fn parse_gvariant(text: &str) -> Option<Setting> {
    let text = text.trim();
    match text {
        "true" => return Some(Setting::Bool(true)),
        "false" => return Some(Setting::Bool(false)),
        _ => {}
    }
    for prefix in [
        "uint32 ", "int32 ", "uint64 ", "int64 ", "uint16 ", "int16 ",
    ] {
        if let Some(rest) = text.strip_prefix(prefix)
            && let Ok(n) = rest.trim().parse::<i64>()
        {
            return Some(Setting::Int(n));
        }
    }
    if let Some(rest) = text.strip_prefix('@') {
        // annotations like @as [] are lists we do not mirror
        if rest.starts_with("as ") || rest.starts_with("a{") {
            return None;
        }
    }
    if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        let inner = &text[1..text.len() - 1];
        // GNOME's string settings do not contain quotes; unescape the two
        // sequences GVariant uses for them anyway.
        return Some(Setting::Str(
            inner.replace("\\'", "'").replace("\\\\", "\\"),
        ));
    }
    if let Ok(n) = text.parse::<i64>() {
        return Some(Setting::Int(n));
    }
    if let Ok(n) = text.parse::<f64>() {
        return Some(Setting::Double(n));
    }
    None
}

fn gsettings_output(args: &[&str]) -> Option<String> {
    gsettings::run("gsettings", args, gsettings::GET_TIMEOUT).ok()
}

/// `gdbus call --session ...`: a second is long for the bus or gnome-shell.
fn gdbus_output(args: &[&str]) -> Option<String> {
    let args = [&["call", "--session"], args].concat();
    gsettings::run("gdbus", &args, Duration::from_secs(1)).ok()
}

fn gsettings_read_all() -> BTreeMap<String, Setting> {
    let mut map = BTreeMap::new();
    for schema in SCHEMAS {
        let Some(text) = gsettings_output(&["list-recursively", schema]) else {
            continue;
        };
        for line in text.lines() {
            let mut parts = line.splitn(3, ' ');
            let (Some(ns), Some(key), Some(value)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if ns != *schema {
                continue;
            }
            if let Some(v) = parse_gvariant(value) {
                map.insert(format!("{schema}:{key}"), v);
            }
        }
    }
    map
}

fn gsettings_strv(schema: &str, key: &str) -> Vec<String> {
    let Some(text) = gsettings_output(&["get", schema, key]) else {
        return Vec::new();
    };
    let text = text.trim();
    let inner = text
        .strip_prefix('@')
        .and_then(|t| t.split_once(' ').map(|(_, v)| v))
        .unwrap_or(text);
    inner
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .filter_map(|s| {
            let s = s.trim().trim_matches('\'');
            (!s.is_empty()).then(|| s.to_owned())
        })
        .collect()
}

fn parse_bus_id(text: &str) -> Option<String> {
    let start = text.find(&['\'', '"'][..])? + 1;
    let end = text.rfind(&['\'', '"'][..])?;
    (end > start).then(|| text[start..end].to_owned())
}

fn gsettings_bus_id() -> Option<String> {
    let out = gdbus_output(&[
        "--dest",
        "org.freedesktop.DBus",
        "--object-path",
        "/org/freedesktop/DBus",
        "--method",
        "org.freedesktop.DBus.GetId",
    ])?;
    parse_bus_id(&out)
}

fn gsettings_animations() -> Option<bool> {
    let out = gdbus_output(&[
        "--dest",
        "org.gnome.Shell.Introspect",
        "--object-path",
        "/org/gnome/Shell/Introspect",
        "--method",
        "org.freedesktop.DBus.Properties.Get",
        "org.gnome.Shell.Introspect",
        "AnimationsEnabled",
    ])?;
    Some(out.contains("true"))
}

fn dconf_dump() -> Option<String> {
    gsettings::run(
        "dconf",
        &["dump", "/org/gnome/desktop/"],
        gsettings::GET_TIMEOUT,
    )
    .ok()
}

/// The GSettings fallback: all its values, then its live changes: poll
/// dconf's dump of the desktop schemas (one cheap process), and on any change
/// re-read the settings with `gsettings` and send what differs. `gsettings
/// monitor` is line-buffered only on a terminal, so a pipe would never see a
/// change in a daemon.
fn spawn_gsettings_watch() -> GsettingsWatch {
    let (tx, rx) = std::sync::mpsc::channel();
    let wanted = Arc::new(());
    let still = Arc::downgrade(&wanted);
    let _ = std::thread::Builder::new()
        .name("gsettings-watch".into())
        .spawn(move || {
            let mut known = gsettings_read_all();
            // gsd-xsettings takes the animation state from gnome-shell, not a
            // GSettings key; without the portal, ask the shell the same way
            // through `gdbus` when it is there.
            let all = All {
                map: known.clone(),
                bus_id: gsettings_bus_id(),
                animations: gsettings_animations(),
            };
            if tx.send(News::All(all)).is_err() {
                return;
            }
            let send = |key: &str, value: Option<Setting>| {
                let key = key.to_owned();
                tx.send(News::Change(Change { key, value })).is_ok()
            };
            let mut last = dconf_dump().unwrap_or_default();
            loop {
                std::thread::sleep(Duration::from_millis(1500));
                if still.strong_count() == 0 {
                    return;
                }
                let now = dconf_dump().unwrap_or_default();
                if now == last {
                    continue;
                }
                last = now;
                let fresh = gsettings_read_all();
                for (key, value) in &fresh {
                    if known.get(key) != Some(value) && !send(key, Some(value.clone())) {
                        return;
                    }
                }
                for key in known.keys() {
                    if !fresh.contains_key(key) && !send(key, None) {
                        return;
                    }
                }
                known = fresh;
            }
        });
    GsettingsWatch {
        rx,
        _wanted: wanted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xvfb::tests::TestXvfb;

    fn int_at(bytes: &[u8], name: &str) -> Option<i32> {
        // minimal decoder for the test: walk the entries
        let mut off = 12;
        let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        for _ in 0..n {
            let kind = bytes[off];
            let nl = u16::from_le_bytes(bytes[off + 2..off + 4].try_into().unwrap()) as usize;
            let nm = std::str::from_utf8(&bytes[off + 4..off + 4 + nl]).unwrap();
            off += 4 + nl + (4 - nl % 4) % 4 + 4;
            if kind == 0 {
                let v = i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
                off += 4;
                if nm == name {
                    return Some(v);
                }
            } else {
                let vl = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
                off += 4 + vl + (4 - vl % 4) % 4;
            }
        }
        None
    }

    fn str_at(bytes: &[u8], name: &str) -> Option<String> {
        let mut off = 12;
        let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        for _ in 0..n {
            let kind = bytes[off];
            let nl = u16::from_le_bytes(bytes[off + 2..off + 4].try_into().unwrap()) as usize;
            let nm = std::str::from_utf8(&bytes[off + 4..off + 4 + nl]).unwrap();
            off += 4 + nl + (4 - nl % 4) % 4 + 4;
            if kind == 0 {
                off += 4;
            } else {
                let vl = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
                let v = String::from_utf8_lossy(&bytes[off + 4..off + 4 + vl]).into_owned();
                off += 4 + vl + (4 - vl % 4) % 4;
                if nm == name {
                    return Some(v);
                }
            }
        }
        None
    }

    /// The settings a stock GNOME 50 desktop had when the mirror was measured
    /// (Ubuntu 26.04, Yaru; the same values for both displays of dsh-p2mon).
    fn gnome50() -> GnomeSettings {
        let mut map = BTreeMap::new();
        let mut add = |k: &str, v: Setting| {
            map.insert(k.to_owned(), v);
        };
        let iface = "org.gnome.desktop.interface";
        let wm = "org.gnome.desktop.wm.preferences";
        let mouse = "org.gnome.desktop.peripherals.mouse";
        let sound = "org.gnome.desktop.sound";
        let privacy = "org.gnome.desktop.privacy";
        add(
            &format!("{iface}:font-name"),
            Setting::Str("Ubuntu Sans 11".into()),
        );
        add(
            &format!("{iface}:gtk-key-theme"),
            Setting::Str("Default".into()),
        );
        add(&format!("{iface}:cursor-blink"), Setting::Bool(true));
        add(&format!("{iface}:cursor-blink-time"), Setting::Int(1200));
        add(&format!("{iface}:cursor-blink-timeout"), Setting::Int(10));
        add(&format!("{iface}:gtk-theme"), Setting::Str("Yaru".into()));
        add(&format!("{iface}:icon-theme"), Setting::Str("Yaru".into()));
        add(
            &format!("{iface}:cursor-theme"),
            Setting::Str("Yaru".into()),
        );
        add(&format!("{iface}:cursor-size"), Setting::Int(24));
        add(
            &format!("{iface}:gtk-enable-primary-paste"),
            Setting::Bool(false),
        );
        add(&format!("{iface}:overlay-scrolling"), Setting::Bool(true));
        add(
            &format!("{iface}:text-scaling-factor"),
            Setting::Double(1.0),
        );
        add(
            &format!("{iface}:font-antialiasing"),
            Setting::Str("rgba".into()),
        );
        add(
            &format!("{iface}:font-hinting"),
            Setting::Str("slight".into()),
        );
        add(
            &format!("{iface}:font-rgba-order"),
            Setting::Str("rgb".into()),
        );
        add(
            &format!("{iface}:gtk-im-module"),
            Setting::Str(String::new()),
        );
        add(
            &format!("{iface}:toolkit-accessibility"),
            Setting::Bool(true),
        );
        add(
            &format!("{iface}:color-scheme"),
            Setting::Str("default".into()),
        );
        add(
            &format!("{iface}:gtk-color-scheme"),
            Setting::Str(String::new()),
        );
        add(
            &format!("{wm}:button-layout"),
            Setting::Str(":minimize,maximize,close".into()),
        );
        add(
            &format!("{wm}:action-double-click-titlebar"),
            Setting::Str("toggle-maximize".into()),
        );
        add(
            &format!("{wm}:action-middle-click-titlebar"),
            Setting::Str("lower".into()),
        );
        add(
            &format!("{wm}:action-right-click-titlebar"),
            Setting::Str("menu".into()),
        );
        add(&format!("{mouse}:double-click"), Setting::Int(400));
        add(&format!("{mouse}:drag-threshold"), Setting::Int(8));
        add(&format!("{sound}:theme-name"), Setting::Str("Yaru".into()));
        add(&format!("{sound}:event-sounds"), Setting::Bool(true));
        add(
            &format!("{sound}:input-feedback-sounds"),
            Setting::Bool(true),
        );
        add(&format!("{privacy}:recent-files-max-age"), Setting::Int(-1));
        add(
            &format!("{privacy}:remember-recent-files"),
            Setting::Bool(true),
        );
        add(
            "org.gnome.desktop.a11y:always-show-text-caret",
            Setting::Bool(false),
        );
        add(
            "org.gnome.desktop.a11y.interface:high-contrast",
            Setting::Bool(false),
        );
        add(
            "org.gnome.desktop.a11y.interface:show-status-shapes",
            Setting::Bool(false),
        );
        add(
            "org.gnome.desktop.background:show-desktop-icons",
            Setting::Bool(true),
        );
        GnomeSettings {
            map,
            bus_id: "b2da8f8186bebaa6d2aa27f06add27fd".into(),
            animations: false,
            enabled_modules: Vec::new(),
            disabled_modules: Vec::new(),
            portal: None,
            gsettings: None,
            source: "test",
        }
    }

    fn table(g: &GnomeSettings, scale: u32) -> BTreeMap<String, Value> {
        derive(g, scale)
    }

    fn encoded(g: &GnomeSettings, scale: u32, serial: u32) -> Vec<u8> {
        encode(&table(g, scale), serial, &BTreeMap::new())
    }

    fn last_change_at(bytes: &[u8], name: &str) -> Option<u32> {
        let mut off = 12;
        let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        for _ in 0..n {
            let kind = bytes[off];
            let nl = u16::from_le_bytes(bytes[off + 2..off + 4].try_into().unwrap()) as usize;
            let nm = std::str::from_utf8(&bytes[off + 4..off + 4 + nl]).unwrap();
            off += 4 + nl + (4 - nl % 4) % 4;
            let serial = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
            off += 4;
            if kind == 0 {
                off += 4;
            } else {
                let vl = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
                off += 4 + vl + (4 - vl % 4) % 4;
            }
            if nm == name {
                return Some(serial);
            }
        }
        None
    }

    #[test]
    fn one_setting_carries_its_own_last_change_serial() {
        let mut lc = BTreeMap::new();
        lc.insert("Xft/DPI".to_owned(), 5);
        let b = encode(&basic_values(1), 9, &lc);
        assert_eq!(last_change_at(&b, "Xft/DPI"), Some(5));
        assert_eq!(
            last_change_at(&b, "Gdk/WindowScalingFactor"),
            Some(9),
            "a key that did not change keeps the batch serial"
        );
    }

    #[test]
    fn encodes_the_scale_settings() {
        let b = encode(&basic_values(2), 7, &BTreeMap::new());
        assert_eq!(b[0], 0, "LSBFirst");
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 7);
        assert_eq!(int_at(&b, "Gdk/WindowScalingFactor"), Some(2));
        assert_eq!(int_at(&b, "Xft/DPI"), Some(96 * 2 * 1024));
        assert_eq!(int_at(&b, "Gdk/UnscaledDPI"), Some(96 * 1024));
    }

    #[test]
    fn one_x_table_is_gsd_settings_table() {
        let g = gnome50();
        let t = table(&g, 1);
        // the 53 keys of GNOME 50's Xwayland XSETTINGS at 1x
        assert_eq!(t.len(), 53, "{:?}", t.keys().collect::<Vec<_>>());
        assert_eq!(t["Gdk/WindowScalingFactor"], Value::Int(1));
        assert_eq!(t["Gdk/UnscaledDPI"], Value::Int(98304));
        assert_eq!(t["Xft/DPI"], Value::Int(98304));
        assert_eq!(t["Gtk/CursorThemeSize"], Value::Int(24));
        assert_eq!(t["Net/ThemeName"], Value::str("Yaru"));
        assert_eq!(t["Net/IconThemeName"], Value::str("Yaru"));
        assert_eq!(t["Gtk/FontName"], Value::str("Ubuntu Sans 11"));
        assert_eq!(t["Gtk/CursorThemeName"], Value::str("Yaru"));
        assert_eq!(
            t["Gtk/DecorationLayout"],
            Value::str(":minimize,maximize,close")
        );
        assert_eq!(t["Xft/RGBA"], Value::str("rgb"));
        assert_eq!(t["Gtk/IMModule"], Value::str("ibus"));
        assert_eq!(t["Gtk/TitlebarMiddleClick"], Value::str("lower"));
        assert_eq!(t["Gtk/TimeoutInitial"], Value::Int(200));
        assert_eq!(t["Gtk/ColorPalette"], Value::str(COLOR_PALETTE));
        assert!(!t.contains_key("Gtk/EnableAnimations"));
        let b = encoded(&g, 1, 9);
        assert_eq!(int_at(&b, "Gtk/TimeoutInitial"), Some(200));
        assert_eq!(str_at(&b, "Net/ThemeName").as_deref(), Some("Yaru"));
    }

    #[test]
    fn two_x_and_mixed_layouts_publish_the_same_table_at_s2() {
        let g = gnome50();
        let one = table(&g, 1);
        let two = table(&g, 2);
        assert_eq!(two["Gdk/WindowScalingFactor"], Value::Int(2));
        assert_eq!(two["Gdk/UnscaledDPI"], Value::Int(98304));
        assert_eq!(two["Xft/DPI"], Value::Int(196608));
        assert_eq!(two["Gtk/CursorThemeSize"], Value::Int(48));
        // theme/font do not depend on S
        for k in [
            "Net/ThemeName",
            "Net/IconThemeName",
            "Gtk/FontName",
            "Gtk/CursorThemeName",
            "Gtk/DecorationLayout",
            "Xft/Antialias",
            "Xft/HintStyle",
            "Xft/RGBA",
        ] {
            assert_eq!(one[k], two[k], "{k}");
        }
        // a mixed 1x+2x layout has S = 2 (the largest scale rounded up), so it
        // is exactly the 2x table; 1.25x also runs at S = 2.
        assert_eq!(two, table(&g, 2));
    }

    #[test]
    fn one_point_two_five_x_uses_s_two_and_the_text_scaling_dpi() {
        let mut g = gnome50();
        g.map.insert(
            "org.gnome.desktop.interface:text-scaling-factor".into(),
            Setting::Double(1.25),
        );
        let t = table(&g, 2);
        assert_eq!(t["Gdk/WindowScalingFactor"], Value::Int(2));
        // 96 * 1.25 = 120 dpi unscaled; 240 dpi at S = 2
        assert_eq!(t["Gdk/UnscaledDPI"], Value::Int(122880));
        assert_eq!(t["Xft/DPI"], Value::Int(245760));
        assert_eq!(t["Gtk/CursorThemeSize"], Value::Int(48));
        let r = resources(&g, 2, false);
        assert_eq!(r["Xft.dpi"], "240");
        assert_eq!(r["Xcursor.size"], "48");
    }

    #[test]
    fn a_scale_change_republishes_dpi_and_cursor_but_not_the_theme() {
        let g = gnome50();
        let one = table(&g, 1);
        let mut g2 = g;
        // live setting changes (portal SettingChanged)
        g2.map.insert(
            "org.gnome.desktop.interface:gtk-theme".into(),
            Setting::Str("HighContrast".into()),
        );
        g2.map.insert(
            "org.gnome.desktop.interface:font-name".into(),
            Setting::Str("Ubuntu Sans 14".into()),
        );
        let two = table(&g2, 2);
        assert_eq!(two["Net/ThemeName"], Value::str("HighContrast"));
        assert_eq!(two["Gtk/FontName"], Value::str("Ubuntu Sans 14"));
        assert_eq!(one["Xft/DPI"], Value::Int(98304));
        assert_eq!(two["Xft/DPI"], Value::Int(196608));
    }

    #[test]
    fn high_contrast_dark_and_xft_mapping() {
        let mut g = gnome50();
        g.map.insert(
            "org.gnome.desktop.a11y.interface:high-contrast".into(),
            Setting::Bool(true),
        );
        g.map.insert(
            "org.gnome.desktop.interface:font-antialiasing".into(),
            Setting::Str("grayscale".into()),
        );
        g.map.insert(
            "org.gnome.desktop.interface:font-hinting".into(),
            Setting::Str("full".into()),
        );
        let t = table(&g, 1);
        assert_eq!(t["Net/ThemeName"], Value::str("HighContrast"));
        assert_eq!(t["Xft/Antialias"], Value::Int(1));
        assert_eq!(t["Xft/Hinting"], Value::Int(1));
        assert_eq!(t["Xft/HintStyle"], Value::str("hintfull"));
        assert_eq!(t["Xft/RGBA"], Value::str("none"));
        g.map.insert(
            "org.gnome.desktop.interface:font-antialiasing".into(),
            Setting::Str("none".into()),
        );
        let t = table(&g, 1);
        assert_eq!(t["Xft/Antialias"], Value::Int(0));
        assert_eq!(t["Xft/RGBA"], Value::str("none"));
    }

    #[test]
    fn wm_button_layout_is_translated_like_gsd() {
        assert_eq!(gtk_button_layout("appmenu:close"), "menu:close");
        assert_eq!(
            gtk_button_layout(":minimize,maximize,close"),
            ":minimize,maximize,close"
        );
        assert_eq!(gtk_button_layout("menu:appmenu"), "icon:menu");
        assert_eq!(gtk_button_layout("appmenu:"), "menu:");
        assert_eq!(gtk_button_layout("close"), "close");
    }

    #[test]
    fn animations_are_published_only_when_gnome_shell_has_them() {
        let mut g = gnome50();
        assert!(!table(&g, 1).contains_key("Gtk/EnableAnimations"));
        g.animations = true;
        assert_eq!(table(&g, 1)["Gtk/EnableAnimations"], Value::Int(1));
    }

    #[test]
    fn customization_is_kept_only_without_xrdb() {
        let g = gnome50();
        assert_eq!(
            resources(&g, 1, false)
                .get("*customization")
                .map(String::as_str),
            Some("-color"),
            "the hardcoded line when 00-xrdb did not run"
        );
        assert!(
            !resources(&g, 1, true).contains_key("*customization"),
            "00-xrdb supplies the distribution's own *customization"
        );
        // the merge leaves the line 00-xrdb put there alone
        let old = "*customization:\t-color\nXft.dpi:\t96\n";
        let new = merged(old, &resources(&g, 1, true));
        assert!(new.contains("*customization:\t-color"));
        assert!(new.contains("Xft.dpi:\t96"));
    }

    fn merged(old: &str, ours: &BTreeMap<String, String>) -> String {
        String::from_utf8(merge_resources(old.as_bytes(), ours)).unwrap()
    }

    #[test]
    fn resources_replace_only_the_keys_gsd_owns() {
        let ours = basic_resources(2);
        let old = "Xft.dpi:\t96\nXcursor.theme:\tAdwaita\n*font:\tSans\n";
        let new = merged(old, &ours);
        assert!(new.contains("Xft.dpi:\t192"));
        assert!(new.contains("Xcursor.size:\t48"));
        assert!(!new.contains("Xft.dpi:\t96"));
        assert!(new.contains("*font:\tSans"), "other resources preserved");
        assert_eq!(
            new.matches("Xcursor.theme").count(),
            1,
            "old Xcursor.theme replaced"
        );
        // a value that goes on in the next line ends at a blank one
        let old = "*keys:\ta \\\n\n*font:\tSans\n";
        assert!(merged(old, &ours).starts_with(old));
    }

    /// A manager with the selection on the display of `conn`, nothing published.
    fn manager(conn: &RustConnection) -> Settings {
        let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let owner = conn.generate_id().unwrap();
        let (root, input_only) = (conn.setup().roots[0].root, WindowClass::INPUT_ONLY);
        let aux = CreateWindowAux::new();
        conn.create_window(0, owner, root, 0, 0, 1, 1, 0, input_only, 0, &aux)
            .unwrap();
        Settings {
            owner,
            selection: atom(b"_XSETTINGS_S0"),
            prop: atom(b"_XSETTINGS_SETTINGS"),
            resource_manager: AtomEnum::RESOURCE_MANAGER.into(),
            resources: BTreeMap::new(),
            serial: 0,
            scale: 0,
            active: true,
            gnome: Some(gnome50()),
            current: BTreeMap::new(),
            last_change: BTreeMap::new(),
            title_bars: false,
            bars: None,
            bars_due: false,
        }
    }

    /// What `xrdb -merge` does: it has the text from when it connected, and
    /// writes that and its own lines (here after the others: the last counts).
    struct Xrdb(RustConnection, Vec<u8>);

    impl Xrdb {
        fn start(x: &TestXvfb) -> Xrdb {
            let mut xrdb = Xrdb(x.connect(), Vec::new());
            xrdb.1 = xrdb.read();
            xrdb
        }

        fn read(&self) -> Vec<u8> {
            let (root, atom) = (self.0.setup().roots[0].root, AtomEnum::RESOURCE_MANAGER);
            let text = self
                .0
                .get_property(false, root, atom, AtomEnum::STRING, 0, 1 << 20);
            text.unwrap().reply().unwrap().value
        }

        fn write(&self, lines: &[u8]) {
            let (root, atom) = (self.0.setup().roots[0].root, AtomEnum::RESOURCE_MANAGER);
            let text = [&self.1, lines].concat();
            self.0
                .change_property8(PropMode::REPLACE, root, atom, AtomEnum::STRING, &text)
                .unwrap();
            self.0.sync().unwrap();
        }

        /// The resource's value now, Latin-1.
        fn get(&self, name: &str) -> Option<String> {
            let text: String = self.read().iter().map(|&b| char::from(b)).collect();
            let line = text.lines().rfind(|l| l.starts_with(&format!("{name}:")));
            line.map(|l| l[name.len() + 1..].trim().to_owned())
        }
    }

    #[test]
    fn a_scripts_older_resource_lines_go_when_it_ends_and_a_later_programs_stay() {
        // (`*customization` is one of our lines or not as 00-xrdb ran)
        let _one = crate::xvfb::sessiond::XRDB_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(x) = TestXvfb::start() else {
            return;
        };
        let conn = x.connect();
        let mut s = manager(&conn);
        s.publish(&conn, 1).unwrap();
        // 00-xrdb starts, then the desktop's scale comes, then it writes
        let xrdb = Xrdb::start(&x);
        s.update(&conn, 2).unwrap();
        assert_eq!(xrdb.get("Xft.dpi").as_deref(), Some("192"));
        xrdb.write(b"Xft.antialias:\t0\nXTerm.title:\t\xe9t\xe9\n");
        assert_eq!(xrdb.get("Xft.dpi").as_deref(), Some("96"));
        s.script_ended(&conn).unwrap();
        for (name, want) in [
            ("Xft.dpi", "192"),
            ("Xcursor.size", "48"),
            // ours, not the user's file's, as with gsd-xsettings
            ("Xft.antialias", "1"),
            // the user's, byte for byte
            ("XTerm.title", "\u{e9}t\u{e9}"),
        ] {
            assert_eq!(xrdb.get(name).as_deref(), Some(want), "{name}");
        }
        // what a program sets later stays until one of our lines changes
        Xrdb::start(&x).write(b"Xft.dpi:\t55\n");
        let set = |s: &mut Settings, key: &str, value| {
            let map = &mut s.gnome.as_mut().unwrap().map;
            map.insert(format!("org.gnome.desktop.{key}"), value);
            s.publish(&conn, 2).unwrap();
            xrdb.get("Xft.dpi")
        };
        let dpi = set(&mut s, "sound:event-sounds", Setting::Bool(false));
        assert_eq!(dpi.as_deref(), Some("55"), "another setting changed");
        let dpi = set(
            &mut s,
            "interface:font-hinting",
            Setting::Str("full".into()),
        );
        assert_eq!(dpi.as_deref(), Some("192"), "one of the resources changed");
    }

    #[test]
    fn no_resource_line_is_lost_that_comes_while_ours_are_written() {
        let Some(x) = TestXvfb::start() else {
            return;
        };
        let conn = x.connect();
        let mut s = manager(&conn);
        s.publish(&conn, 1).unwrap();
        let mut xrdb = Xrdb::start(&x);
        let script = std::thread::spawn(move || {
            for i in 0..300 {
                xrdb.0.grab_server().unwrap();
                xrdb.1 = xrdb.read();
                xrdb.write(format!("line{i}:\t{i}\n").as_bytes());
                xrdb.0.ungrab_server().unwrap();
                xrdb.0.sync().unwrap();
            }
            xrdb
        });
        let mut scale = 1;
        while !script.is_finished() {
            scale = 3 - scale;
            s.update(&conn, scale).unwrap();
        }
        let xrdb = script.join().unwrap();
        let lost = (0..300).filter(|i| xrdb.get(&format!("line{i}")).is_none());
        assert_eq!(lost.count(), 0, "lines lost");
    }

    #[test]
    fn parses_gdbus_string_replies() {
        assert_eq!(
            parse_bus_id("('b2da8f8186bebaa6d2aa27f06add27fd',)\n"),
            Some("b2da8f8186bebaa6d2aa27f06add27fd".to_owned())
        );
        assert_eq!(parse_bus_id("(\"abc\",)"), Some("abc".to_owned()));
        assert_eq!(parse_bus_id("no string"), None);
    }

    #[test]
    fn parses_the_portal_and_gsettings_value_forms() {
        assert_eq!(parse_gvariant("'Yaru'"), Some(Setting::Str("Yaru".into())));
        assert_eq!(parse_gvariant("true"), Some(Setting::Bool(true)));
        assert_eq!(parse_gvariant("uint32 0"), Some(Setting::Int(0)));
        assert_eq!(parse_gvariant("-1"), Some(Setting::Int(-1)));
        assert_eq!(parse_gvariant("1.25"), Some(Setting::Double(1.25)));
        assert_eq!(parse_gvariant("@as []"), None);
    }

    #[test]
    fn an_answer_with_the_same_values_is_no_news() {
        let mut g = gnome50();
        let same = |g: &GnomeSettings| All {
            map: g.map.clone(),
            bus_id: Some(g.bus_id.clone()),
            animations: Some(g.animations),
        };
        let mut all = same(&g);
        all.map.remove("org.gnome.desktop.sound:theme-name");
        assert!(!g.hear("portal", News::All(all)), "published for nothing");
        assert_eq!(table(&g, 1)["Net/SoundThemeName"], Value::str("Yaru"));
        let mut all = same(&g);
        all.animations = Some(true);
        assert!(g.hear("portal", News::All(all)));
        assert_eq!(table(&g, 1)["Gtk/EnableAnimations"], Value::Int(1));
    }

    /// [`GnomeSettings::first`], which fails here where it would wait for ever.
    fn first_in_time(
        portal: Option<Receiver<News>>,
        watch: GsettingsWatch,
        modules: Receiver<ModuleLists>,
    ) -> GnomeSettings {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(GnomeSettings::first(
                portal,
                PORTAL_WAIT,
                || watch,
                &modules,
            ));
        });
        rx.recv_timeout(Duration::from_secs(20))
            .expect("the window thread still waits")
    }

    #[test]
    fn gsettings_that_does_not_answer_holds_no_window_either() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let (_modules_tx, modules) = std::sync::mpsc::channel();
        let watch = GsettingsWatch {
            rx,
            _wanted: Arc::new(()),
        };
        let start = Instant::now();
        let g = first_in_time(None, watch, modules);
        // (one limit for both, not one after the other)
        let took = start.elapsed();
        assert!(took < 2 * GSETTINGS_WAIT, "{took:?}");
        // nothing to be had: the defaults, at the scale the desktop has
        assert_eq!(table(&g, 2)["Net/ThemeName"], Value::str("Adwaita"));
        assert_eq!(table(&g, 2)["Xft/DPI"], Value::Int(196608));
        assert_eq!(bars(&g), decor_settings::Settings::default());
    }

    fn bars(g: &GnomeSettings) -> decor_settings::Settings {
        decor_settings::Settings::from(g)
    }

    #[test]
    fn the_title_bars_have_the_settings_that_the_apps_have() {
        use crate::xvfb::decor::TitlebarAction as Action;
        let mut g = gnome50();
        g.source = "portal";
        let s = bars(&g);
        assert_eq!(
            (s.button_layout.as_str(), s.font_name.as_str(), s.text_scale),
            (":minimize,maximize,close", "Ubuntu Sans 11", 1.0)
        );
        assert_eq!(
            (s.double_click, s.middle_click, s.right_click),
            (Action::ToggleMaximize, Action::Lower, Action::Menu)
        );
        assert_eq!(
            (s.gtk_theme.as_str(), s.dark, s.origin),
            ("Yaru", false, "settings portal")
        );
        let wm = "org.gnome.desktop.wm.preferences";
        let iface = "org.gnome.desktop.interface";
        for (schema, key, value) in [
            (wm, "button-layout", "close:"),
            (wm, "action-double-click-titlebar", "none"),
            (wm, "action-middle-click-titlebar", "minimize"),
            (wm, "action-right-click-titlebar", "a new one"),
            (iface, "color-scheme", "prefer-dark"),
            (iface, "accent-color", "teal"),
        ] {
            g.map
                .insert(format!("{schema}:{key}"), Setting::Str(value.into()));
        }
        g.map
            .insert(format!("{iface}:text-scaling-factor"), Setting::Double(9.0));
        g.source = "gsettings";
        let s = bars(&g);
        assert_eq!(
            (s.button_layout.as_str(), s.dark, s.accent.as_str()),
            ("close:", true, "teal")
        );
        assert_eq!(
            (s.double_click, s.middle_click, s.right_click),
            (Action::None, Action::Minimize, Action::Menu)
        );
        assert_eq!((s.text_scale, s.origin), (3.0, "GSettings"));
    }

    /// GNOME's settings of `gnome50`, and the sender of what comes later.
    fn gnome50_live() -> (std::sync::mpsc::Sender<News>, GnomeSettings) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut g = gnome50();
        g.portal = Some(rx);
        (tx, g)
    }

    #[test]
    fn title_bars_have_their_settings_also_beside_another_xsettings_manager() {
        let Some(xvfb) = crate::xvfb::tests::TestXvfb::start() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let (other, x) = (xvfb.connect(), xvfb.connect());
        let root = x.setup().roots[0].root;
        let selection = other.intern_atom(false, b"_XSETTINGS_S0").unwrap();
        let selection = selection.reply().unwrap().atom;
        let manager = other.generate_id().unwrap();
        let aux = CreateWindowAux::new();
        let class = WindowClass::INPUT_ONLY;
        other
            .create_window(0, manager, root, 0, 0, 1, 1, 0, class, 0, &aux)
            .unwrap();
        other
            .set_selection_owner(manager, selection, x11rb::CURRENT_TIME)
            .unwrap();
        other.sync().unwrap();
        // no title bars: nobody wants GNOME's settings
        let mut s =
            Settings::install_with(&x, root, false, || panic!("GSettings was read")).unwrap();
        s.update(&x, 2).unwrap();
        assert_eq!(s.title_bars(), None);
        // with them: there from the start, then what changes, and once each
        let (tx, g) = gnome50_live();
        let mut s = Settings::install_with(&x, root, true, || g).unwrap();
        assert_eq!(s.title_bars().unwrap().font_name, "Ubuntu Sans 11");
        s.update(&x, 2).unwrap();
        assert_eq!(s.title_bars(), None);
        let change = |key: &str, value: &str| {
            let news = Change {
                key: format!("org.gnome.desktop.interface:{key}"),
                value: Some(Setting::Str(value.into())),
            };
            tx.send(News::Change(news)).unwrap();
        };
        change("cursor-theme", "Other");
        s.update(&x, 2).unwrap();
        assert_eq!(s.title_bars(), None, "nothing of theirs");
        change("font-name", "Sans 20");
        s.update(&x, 2).unwrap();
        assert_eq!(s.title_bars().unwrap().font_name, "Sans 20");
        // the apps' settings stay the other manager's
        let owner = x.get_selection_owner(selection).unwrap();
        assert_eq!(owner.reply().unwrap().owner, manager);
        assert_eq!((s.serial, s.scale), (0, 0), "published");
    }

    #[cfg(feature = "gnome")]
    mod portal {
        use super::super::super::portal::fake::{Mode, Portal};
        use super::*;
        use crate::util::testbus::{TestBus, bus};
        use std::sync::atomic::Ordering;
        use std::time::Instant;

        /// GSettings with `values` of the interface schema, as its watcher sends
        /// them; the sender, for what comes later.
        fn gsettings_with(
            values: &[(&str, Setting)],
        ) -> (std::sync::mpsc::Sender<News>, GsettingsWatch) {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(News::All(All {
                map: values
                    .iter()
                    .map(|(k, v)| (format!("org.gnome.desktop.interface:{k}"), v.clone()))
                    .collect(),
                bus_id: Some("id".into()),
                animations: Some(true),
            }))
            .unwrap();
            let _wanted = Arc::new(());
            (tx, GsettingsWatch { rx, _wanted })
        }

        /// The GTK module lists where there are none to have.
        fn no_modules() -> Receiver<ModuleLists> {
            std::sync::mpsc::channel().1
        }

        /// (a portal that answers may take its time on a busy machine)
        fn load(bus: &TestBus, fallback: impl FnOnce() -> GsettingsWatch) -> GnomeSettings {
            let portal = spawn_portal_watch(Some(bus.address.clone()));
            GnomeSettings::first(portal, Duration::from_secs(20), fallback, &no_modules())
        }

        fn yaru() -> [(&'static str, Setting); 2] {
            [
                ("gtk-theme", Setting::Str("Yaru".into())),
                ("cursor-size", Setting::Int(32)),
            ]
        }

        /// Polls as the window thread does, until something changed.
        fn news(g: &mut GnomeSettings) {
            let t = Instant::now();
            while !g.poll() {
                assert!(t.elapsed() < Duration::from_secs(20), "no news");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn theme(g: &GnomeSettings) -> Value {
            table(g, 1)["Net/ThemeName"].clone()
        }

        fn theme_of_bars(g: &GnomeSettings) -> (&'static str, String) {
            (bars(g).origin, bars(g).gtk_theme)
        }

        #[test]
        fn a_busy_gnome_shell_is_asked_once_more_for_its_animations() {
            let Some(bus) = bus() else { return };
            // it does not answer the first call, and the second at once
            let shell = zbus::blocking::connection::Builder::address(bus.address.as_str())
                .and_then(|b| b.build())
                .unwrap();
            let calls = zbus::blocking::MessageIterator::from(&shell);
            shell.request_name("org.gnome.Shell.Introspect").unwrap();
            std::thread::spawn(move || {
                let gets = calls.map_while(Result::ok).filter(|m| {
                    let header = m.header();
                    header.member().is_some_and(|n| n.as_str() == "Get")
                });
                for m in gets.skip(1) {
                    let on = zbus::zvariant::Value::from(true);
                    let _ = shell.reply(&m.header(), &on);
                }
            });
            let _p = Portal::start(&bus.address, Mode::Theme("Portal"));
            let mut g = load(&bus, || panic!("GSettings was read"));
            assert_eq!(theme(&g), Value::str("Portal"));
            assert!(!table(&g, 1).contains_key("Gtk/EnableAnimations"));
            news(&mut g);
            assert_eq!(table(&g, 1)["Gtk/EnableAnimations"], Value::Int(1));
        }

        #[test]
        fn a_portal_that_answers_is_the_only_source() {
            let Some(bus) = bus() else { return };
            let p = Portal::start(&bus.address, Mode::Theme("Portal"));
            let mut g = load(&bus, || panic!("GSettings was read"));
            assert_eq!((g.source, theme(&g)), ("portal", Value::str("Portal")));
            assert_eq!(table(&g, 1)["Xft/DPI"], Value::Int(122880));
            assert_eq!(g.bus_id.len(), 32, "{:?}", g.bus_id);
            assert!(!g.poll(), "the first values are not published twice");
            p.changed("gtk-theme", "Changed");
            news(&mut g);
            assert_eq!(theme(&g), Value::str("Changed"));
            assert_eq!(p.asked.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn a_portal_that_does_not_answer_holds_no_window_and_its_late_answer_counts() {
            let Some(bus) = bus() else { return };
            let p = Portal::start(&bus.address, Mode::Hang);
            let (gs, watch) = gsettings_with(&yaru());
            let wanted = Arc::downgrade(&watch._wanted);
            let portal = spawn_portal_watch(Some(bus.address.clone()));
            let mut g = first_in_time(portal, watch, no_modules());
            // meanwhile GSettings' values, followed live
            assert_eq!((g.source, theme(&g)), ("gsettings", Value::str("Yaru")));
            assert_eq!(table(&g, 2)["Gtk/CursorThemeSize"], Value::Int(64));
            assert_eq!(table(&g, 1)["Gtk/EnableAnimations"], Value::Int(1));
            assert_eq!(theme_of_bars(&g), ("GSettings", "Yaru".into()));
            assert!(!g.poll());
            let change = |theme: &str| {
                News::Change(Change {
                    key: "org.gnome.desktop.interface:gtk-theme".into(),
                    value: Some(Setting::Str(theme.into())),
                })
            };
            gs.send(change("Yaru-dark")).unwrap();
            assert!(g.poll());
            assert_eq!(theme(&g), Value::str("Yaru-dark"));
            // the late answer: the portal's values, over GSettings' for the
            // rest; GSettings is no longer polled
            // (3 s is more than a call with a limit waits)
            std::thread::sleep(Duration::from_secs(3));
            p.answer("Portal");
            news(&mut g);
            assert_eq!((g.source, theme(&g)), ("portal", Value::str("Portal")));
            assert_eq!(table(&g, 1)["Xft/DPI"], Value::Int(122880));
            assert_eq!(table(&g, 1)["Gtk/CursorThemeSize"], Value::Int(32));
            assert_eq!(table(&g, 1)["Gtk/EnableAnimations"], Value::Int(1));
            assert_eq!(wanted.strong_count(), 0, "GSettings is still polled");
            assert_eq!(theme_of_bars(&g), ("settings portal", "Portal".into()));
            assert_eq!(bars(&g).text_scale, 1.25);
            p.changed("gtk-theme", "Changed");
            news(&mut g);
            assert_eq!(theme(&g), Value::str("Changed"));
        }

        #[test]
        fn a_portal_that_refuses_leaves_gsettings_until_another_one_comes() {
            let Some(bus) = bus() else { return };
            let p = Portal::start(&bus.address, Mode::Refuse);
            let mut g = load(&bus, || gsettings_with(&yaru()).1);
            assert_eq!((g.source, theme(&g)), ("gsettings", Value::str("Yaru")));
            assert_eq!(p.asked.load(Ordering::SeqCst), 1);
            drop(p);
            let _p = Portal::start(&bus.address, Mode::Theme("Portal"));
            news(&mut g);
            assert_eq!((g.source, theme(&g)), ("portal", Value::str("Portal")));
        }

        #[test]
        fn a_portal_that_comes_back_is_read_again() {
            let Some(bus) = bus() else { return };
            // it answers, ends, and comes back with other values
            let p = Portal::start(&bus.address, Mode::Theme("One"));
            let mut g = load(&bus, || panic!("GSettings was read"));
            drop(p);
            let p = Portal::start(&bus.address, Mode::Theme("Two"));
            news(&mut g);
            assert_eq!(theme(&g), Value::str("Two"));
            // it ends, and one that hangs is ended too, while it is asked
            drop(p);
            let hung = Portal::start(&bus.address, Mode::Hang);
            let t = Instant::now();
            while hung.asked.load(Ordering::SeqCst) == 0 {
                assert!(t.elapsed() < Duration::from_secs(20), "not asked");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!g.poll());
            drop(hung);
            let _p = Portal::start(&bus.address, Mode::Theme("Three"));
            news(&mut g);
            assert_eq!(theme(&g), Value::str("Three"));
        }
    }
}
