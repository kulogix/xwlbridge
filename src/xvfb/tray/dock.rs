//! Docking one icon: its container, `_XEMBED_INFO`, and where it is (out of the way).
//!
//! The tray's container windows are mapped (the X server sends no events to, and draws nothing of, an
//! unmapped window's children) and at [`PARK`], off the screen to the left, like the agent's own windows on
//! the engine display. [`CONTAINER`] marks them, so anything else that looks at the display's windows (the
//! reverse path above all: a tray icon is not a window to show on the desktop) can tell them apart; a
//! container never has the shape of a window the desktop could show (it is `ICON_SIZE` square).
//!
//! Whether an icon is shown is the app's choice, and the tray's to carry out: an XEmbed client does not map
//! its window, it sets [`XEMBED_MAPPED`] in its `_XEMBED_INFO`, and clears it to hide the icon ([`wanted`]).
//! An icon without the property is mapped as it docks (GNOME Shell's na-xembed.c). What the desktop is told
//! follows the window: an app may map and unmap its icon itself as well.

use x11rb::protocol::xproto::Window;

/// Where container windows live: just off the top left of the usual screen sizes, so that a stray
/// screenshot of the screen is all a user could ever see of them.
pub const PARK: (i16, i16) = (-200, -200);

/// The flag of `_XEMBED_INFO` that says that the window is to be mapped.
pub const XEMBED_MAPPED: u32 = 1 << 0;

/// The property every container carries (with its icon window as its value): this is ours, and it holds a
/// tray icon.
pub const CONTAINER: &str = "_XWLBridge_TRAY_CONTAINER";

/// Whether an icon with this `_XEMBED_INFO` (a version, then flags) is to be mapped; `None`: the property
/// does not say (there is none, it has another type, or it is too short).
pub fn wanted(info: &[u32]) -> Option<bool> {
    info.get(1).map(|flags| flags & XEMBED_MAPPED != 0)
}

/// One docked icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Icon {
    /// The icon's own window (a child of `container`).
    pub window: Window,
    /// Our container (see [`CONTAINER`]).
    pub container: Window,
    /// The icon's DAMAGE object.
    pub damage: u32,
    /// The icon window's last size, as the desktop shows it.
    pub size: (u16, u16),
    /// Whether the icon's window is mapped: the desktop shows nothing of one that is not.
    pub mapped: bool,
}

impl Icon {
    pub fn new(window: Window, container: Window, damage: u32) -> Icon {
        Icon {
            window,
            container,
            damage,
            size: (0, 0),
            mapped: true,
        }
    }

    /// The icon's `Id` on the desktop: its class (what a task bar would group it by), or its title, or its
    /// window.
    #[allow(dead_code)]
    pub fn id(&self, class: Option<&str>, title: &str) -> String {
        let class = class.map(str::trim).filter(|c| !c.is_empty());
        let title = title.trim();
        match (class, title.is_empty()) {
            (Some(c), _) => c.to_string(),
            (None, false) => title.to_string(),
            (None, true) => format!("xwlbridge-tray-{}", self.window),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flags_say_whether_an_icon_is_mapped() {
        // the first word is the version, which is 1 in most clients and 0 in some
        assert_eq!(wanted(&[1, 0]), Some(false));
        assert_eq!(wanted(&[0, XEMBED_MAPPED]), Some(true));
        assert_eq!(wanted(&[1, XEMBED_MAPPED | 2]), Some(true));
        assert_eq!(wanted(&[1, 2]), Some(false));
        assert_eq!(wanted(&[1]), None);
        assert_eq!(wanted(&[]), None);
    }

    #[test]
    fn the_id_is_the_class_then_the_title() {
        let icon = Icon::new(7, 8, 9);
        assert_eq!(icon.id(Some("java"), "J"), "java");
        assert_eq!(icon.id(Some("  "), "J"), "J");
        assert_eq!(icon.id(None, " "), "xwlbridge-tray-7");
    }
}
