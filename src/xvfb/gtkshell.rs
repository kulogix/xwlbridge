//! The reverse path's use of GNOME's gtk-shell protocol: a shown toplevel's
//! GApplication identity (`_GTK_APPLICATION_ID` and its five D-Bus values)
//! goes to GNOME Shell through `gtk_surface1.set_dbus_properties`, as mutter
//! reads the same X properties from an X window on GNOME's own Xwayland.
//!
//! Only `get_gtk_surface`, `set_dbus_properties` and (from version 4)
//! `release` are used: no `present`, `request_focus`, `set_modal`,
//! `titlebar_gesture` or `set_a11y_properties`.

use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use crate::util::wire;

/// The `gtk_shell1` and `gtk_surface1` interfaces, from mutter's
/// `protocols/gtk-shell.xml` (see `protocols/README.md`).
#[allow(dead_code, unused_imports, non_upper_case_globals, clippy::all)] // generated bindings
pub mod gtk_shell {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/gtk-shell.xml");
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/gtk-shell.xml");
}

/// The six values of `gtk_surface1.set_dbus_properties`, in the protocol's
/// order. A value that the X window does not have (or that cannot be sent) is
/// `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Properties {
    pub application_id: Option<String>,
    pub app_menu_path: Option<String>,
    pub menubar_path: Option<String>,
    pub window_object_path: Option<String>,
    pub application_object_path: Option<String>,
    pub unique_bus_name: Option<String>,
}

impl Properties {
    /// The values, in the protocol's order.
    pub(super) fn new(values: [Option<String>; 6]) -> Properties {
        let [
            application_id,
            app_menu_path,
            menubar_path,
            window_object_path,
            application_object_path,
            unique_bus_name,
        ] = values;
        Properties {
            application_id,
            app_menu_path,
            menubar_path,
            window_object_path,
            application_object_path,
            unique_bus_name,
        }
    }

    /// Whether the X window has none of the six properties.
    pub(super) fn is_empty(&self) -> bool {
        self.application_id.is_none()
            && self.app_menu_path.is_none()
            && self.menubar_path.is_none()
            && self.window_object_path.is_none()
            && self.application_object_path.is_none()
            && self.unique_bus_name.is_none()
    }

    fn values(&self) -> [Option<&str>; 6] {
        [
            self.application_id.as_deref(),
            self.app_menu_path.as_deref(),
            self.menubar_path.as_deref(),
            self.window_object_path.as_deref(),
            self.application_object_path.as_deref(),
            self.unique_bus_name.as_deref(),
        ]
    }

    /// Sends the six values. A value that would make the request longer than a
    /// Wayland message allows is sent as `None`: an id cut short would name
    /// another application.
    pub(super) fn send(&self, surface: &gtk_shell::gtk_surface1::GtkSurface1) {
        let [
            application_id,
            app_menu_path,
            menubar_path,
            window_object_path,
            application_object_path,
            unique_bus_name,
        ] = fit(self.values());
        let own = |v: Option<&str>| v.map(str::to_owned);
        #[allow(clippy::disallowed_methods)] // the guarded sender
        surface.set_dbus_properties(
            own(application_id),
            own(app_menu_path),
            own(menubar_path),
            own(window_object_path),
            own(application_object_path),
            own(unique_bus_name),
        );
    }
}

/// `bytes` as a property value: `None` when it is empty, holds a NUL, or is
/// not valid UTF-8. The properties are UTF8_STRING (or STRING) text.
pub(super) fn value(bytes: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(bytes).ok()?;
    (!s.is_empty() && !s.contains('\0')).then(|| s.to_owned())
}

/// Reads one of the six properties (`atom`, text in `utf8_string` or STRING).
/// A property longer than any request could carry is `None`.
pub(super) fn properties(
    x: &RustConnection,
    w: Window,
    atoms: [u32; 6],
    utf8_string: u32,
) -> [Option<String>; 6] {
    // all six requests first, then their replies: one round trip at a map,
    // not six
    let long = (wire::MAX_MESSAGE / 4 + 1) as u32;
    let cookies = atoms.map(|atom| x.get_property(false, w, atom, AtomEnum::ANY, 0, long).ok());
    cookies.map(|c| {
        let r = c?.reply().ok()?;
        if r.format != 8 || (r.type_ != utf8_string && r.type_ != u32::from(AtomEnum::STRING)) {
            return None;
        }
        // not whole: sent as None rather than cut
        if r.bytes_after > 0 {
            return None;
        }
        value(&r.value)
    })
}

/// The six values that fit one `set_dbus_properties` message, in the
/// protocol's order: the longest prefix that fits, each of the rest `None`.
fn fit(values: [Option<&str>; 6]) -> [Option<&str>; 6] {
    // every one of the six strings takes its 4-byte length, a None too
    let mut used = 6 * 4;
    let mut out = [None; 6];
    for (slot, value) in out.iter_mut().zip(values) {
        let Some(s) = value else {
            continue;
        };
        // the string and its NUL, padded to 4
        let encoded = (s.len() + 1).div_ceil(4) * 4;
        if used + encoded <= wire::GTK_DBUS_PROPERTIES {
            used += encoded;
            *slot = Some(s);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(values: [&str; 6]) -> Properties {
        Properties::new(values.map(|v| Some(v.to_owned())))
    }

    #[test]
    fn the_six_properties_map_to_the_request_in_protocol_order() {
        let p = props([
            "org.example.Probe",
            "/org/example/Probe/AppMenu",
            "/org/example/Probe/Menubar",
            "/org/example/Probe/Window",
            "/org/example/Probe",
            ":1.42",
        ]);
        assert_eq!(
            p.values(),
            [
                Some("org.example.Probe"),
                Some("/org/example/Probe/AppMenu"),
                Some("/org/example/Probe/Menubar"),
                Some("/org/example/Probe/Window"),
                Some("/org/example/Probe"),
                Some(":1.42"),
            ]
        );
        assert_eq!(
            fit(p.values()),
            p.values(),
            "the values fit one message unchanged"
        );
        // a missing value stays None, in its place
        let p = Properties::new([
            Some("org.example.Probe".into()),
            None,
            None,
            None,
            None,
            None,
        ]);
        assert_eq!(
            p.values(),
            [Some("org.example.Probe"), None, None, None, None, None]
        );
        assert!(!p.is_empty());
        assert!(Properties::default().is_empty());
    }

    #[test]
    fn a_value_that_is_not_text_is_sent_as_none() {
        assert_eq!(
            value(b"org.example.Probe"),
            Some("org.example.Probe".into())
        );
        assert_eq!(value(b""), None, "empty");
        assert_eq!(value(b"a\0b"), None, "NUL");
        assert_eq!(value(b"\xff\xfe"), None, "not UTF-8");
    }

    #[test]
    fn an_over_long_value_is_sent_as_none_and_the_message_fits() {
        let long = "x".repeat(wire::GTK_DBUS_PROPERTIES);
        let short = "org.example.Probe";
        let p = Properties::new([
            Some(long.clone()),
            Some(short.into()),
            Some(short.into()),
            Some(short.into()),
            Some(short.into()),
            Some(short.into()),
        ]);
        let fitted = fit(p.values());
        assert_eq!(fitted[0], None, "the value that cannot fit is not sent");
        assert_eq!(fitted[1], Some(short));
        // the encoded size, as wire.rs's tests compute it
        let size = 8 + fitted
            .iter()
            .map(|v| match v {
                Some(s) => 4 + (s.len() + 1).div_ceil(4) * 4,
                None => 4,
            })
            .sum::<usize>();
        assert!(size <= wire::MAX_MESSAGE, "{size} bytes");
        // every value too long together: the first six bytes' worth go, the
        // rest are None, and the largest message is still one Wayland takes
        let big = "y".repeat(wire::GTK_DBUS_PROPERTIES / 6);
        let p = props([&big, &big, &big, &big, &big, &big]);
        let fitted = fit(p.values());
        let size = 8 + fitted
            .iter()
            .map(|v| match v {
                Some(s) => 4 + (s.len() + 1).div_ceil(4) * 4,
                None => 4,
            })
            .sum::<usize>();
        assert!(size <= wire::MAX_MESSAGE, "{size} bytes");
        assert!(fitted.iter().any(Option::is_some));
        assert!(fitted.iter().any(Option::is_none));
    }
}
