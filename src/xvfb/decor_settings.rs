//! GNOME's live settings for `-showwindows` decorations (design section 10
//! decision 3), out of the ones the X apps get (`settings.rs`: the settings
//! portal's, GSettings' while the portal does not answer or where there is
//! none, and the defaults below last). Both are read before the first window,
//! so its first frame has the title bar of the user's settings.
//!
//! The reverse thread asks for them at each dispatch and applies them when
//! they are new (the header is repainted only then, never per client frame).

use super::decor::TitlebarAction;
use super::settings::GnomeSettings;

/// The settings the header uses, as GNOME's defaults say them until a value
/// arrives.
#[derive(Clone, Debug, PartialEq)]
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
    /// Where the values came from: "settings portal", "GSettings" or "defaults".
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

impl From<&GnomeSettings> for Settings {
    fn from(gnome: &GnomeSettings) -> Settings {
        const WM: &str = "org.gnome.desktop.wm.preferences";
        const IFACE: &str = "org.gnome.desktop.interface";
        let d = Settings::default();
        let action =
            |key, default| TitlebarAction::parse(&gnome.string(WM, key, "")).unwrap_or(default);
        let scale = gnome.double(IFACE, "text-scaling-factor", d.text_scale);
        Settings {
            button_layout: gnome.string(WM, "button-layout", &d.button_layout),
            double_click: action("action-double-click-titlebar", d.double_click),
            middle_click: action("action-middle-click-titlebar", d.middle_click),
            right_click: action("action-right-click-titlebar", d.right_click),
            font_name: gnome.string(IFACE, "font-name", &d.font_name),
            text_scale: if scale.is_finite() {
                scale.clamp(0.5, 3.0)
            } else {
                d.text_scale
            },
            gtk_theme: gnome.string(IFACE, "gtk-theme", &d.gtk_theme),
            dark: gnome.string(IFACE, "color-scheme", "") == "prefer-dark",
            accent: gnome.string(IFACE, "accent-color", &d.accent),
            origin: gnome.origin(),
        }
    }
}
