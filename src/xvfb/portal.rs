//! The settings portal (`org.freedesktop.portal.Settings`), for a thread of its own.
//!
//! After a login the portal can take minutes to answer: it waits for its
//! backends, and the bus holds a call to a portal that does not come up for
//! 120 s. The thread that shows the windows must not wait for that (GNOME's
//! own Xwayland does not): it runs [`follow`] beside it, waits a moment for
//! the first answer (`settings::PORTAL_WAIT`), goes on with GSettings' values
//! and takes the portal's when they come.

use std::collections::HashMap;
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator, connection::Builder};
use zbus::zvariant::OwnedValue;

const NAME: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.Settings";

/// How long the bus and gnome-shell have to answer (the portal: no limit).
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

/// The portal's changes, and a new process that has its name.
const RULES: [&str; 2] = [
    "type='signal',interface='org.freedesktop.portal.Settings',member='SettingChanged'",
    "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
     member='NameOwnerChanged',arg0='org.freedesktop.portal.Desktop'",
];

/// Namespace, key, value.
pub type Values = HashMap<String, HashMap<String, OwnedValue>>;

/// What the portal says.
pub enum News {
    /// All its values (`ReadAll`): first, and again from every new process
    /// that has the portal's name. With the session bus, for calls that have
    /// a limit.
    All(Values, Connection),
    /// One change (`SettingChanged`): namespace, key, value.
    Changed(String, String, OwnedValue),
    /// It has no values now, and why. They may come later.
    Nothing(String),
}

/// Asks the portal on the session bus (or the one at `address`: the tests'
/// own) for the values of `namespaces`, and follows it for as long as the bus
/// lasts and `news` returns true. The first news is its answer, however long
/// that takes; nothing here has a limit, so call it on a thread of its own.
pub fn follow(address: Option<&str>, namespaces: &[&str], mut news: impl FnMut(News) -> bool) {
    // two connections: a signal nobody reads yet must not hold up an answer
    let (bus, asker) = match (connect(address, true), connect(address, false)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            news(News::Nothing(e.to_string()));
            return;
        }
    };
    // subscribed before it is asked: no change after its answer is missed
    let signals = MessageIterator::from(&bus);
    for rule in RULES {
        if let Err(e) = bus.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "AddMatch",
            &(rule,),
        ) {
            crate::vlog!("settings: can't follow the settings portal: {e}");
        }
    }
    let read = || match asker.call_method(Some(NAME), PATH, Some(IFACE), "ReadAll", &(namespaces,))
    {
        Ok(m) => match m.body().deserialize::<Values>() {
            Ok(v) if v.values().any(|keys| !keys.is_empty()) => News::All(v, bus.clone()),
            Ok(_) => News::Nothing("it has none of GNOME's settings".into()),
            Err(e) => News::Nothing(e.to_string()),
        },
        Err(e) => News::Nothing(e.to_string()),
    };
    if !news(read()) {
        return;
    }
    for msg in signals {
        let Ok(msg) = msg else { return };
        let header = msg.header();
        if header.message_type() != zbus::message::Type::Signal {
            continue;
        }
        let go_on = match header.member().map(|m| m.as_str()) {
            Some("SettingChanged") => match msg.body().deserialize() {
                Ok((namespace, key, value)) => news(News::Changed(namespace, key, value)),
                Err(_) => true,
            },
            Some("NameOwnerChanged") => {
                match msg.body().deserialize::<(String, String, String)>() {
                    Ok((_, _, owner)) if !owner.is_empty() => news(read()),
                    _ => true,
                }
            }
            _ => true,
        };
        if !go_on {
            return;
        }
    }
}

fn connect(address: Option<&str>, limit: bool) -> zbus::Result<Connection> {
    let b = match address {
        Some(a) => Builder::address(a)?,
        None => Builder::session()?,
    };
    if limit {
        b.method_timeout(CALL_TIMEOUT)
    } else {
        b
    }
    .build()
}

/// A settings portal for the tests, on their own bus.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use zbus::zvariant::Value;

    /// What it does with a `ReadAll`.
    #[derive(Clone, Copy, PartialEq)]
    pub enum Mode {
        /// Its interface keys: `gtk-theme` this one, `text-scaling-factor` 1.25.
        Theme(&'static str),
        /// An error.
        Refuse,
        /// Nothing, for as long as it runs.
        Hang,
    }

    /// Off the bus when dropped, as a process that ended.
    pub struct Portal {
        conn: Connection,
        /// The `ReadAll` calls that reached it.
        pub asked: Arc<AtomicU32>,
        held: Arc<std::sync::Mutex<Vec<zbus::Message>>>,
    }

    impl Drop for Portal {
        fn drop(&mut self) {
            let _ = self.conn.clone().close();
        }
    }

    fn values(theme: &'static str) -> HashMap<&'static str, HashMap<&'static str, Value<'static>>> {
        HashMap::from([(
            "org.gnome.desktop.interface",
            HashMap::from([
                ("gtk-theme", Value::from(theme)),
                ("text-scaling-factor", Value::from(1.25)),
            ]),
        )])
    }

    impl Portal {
        pub fn start(address: &str, mode: Mode) -> Portal {
            let conn = connect(Some(address), true).unwrap();
            let calls = MessageIterator::from(&conn);
            let asked = Arc::new(AtomicU32::new(0));
            let held = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (c, a, h) = (conn.clone(), asked.clone(), held.clone());
            std::thread::spawn(move || {
                for m in calls.map_while(Result::ok) {
                    if m.header().member().is_none_or(|n| n.as_str() != "ReadAll") {
                        continue;
                    }
                    if mode == Mode::Hang {
                        h.lock().unwrap().push(m.clone());
                    }
                    // (counted before the asker can go on)
                    a.fetch_add(1, Ordering::SeqCst);
                    let _ = match mode {
                        Mode::Theme(t) => c.reply(&m.header(), &values(t)),
                        Mode::Refuse => c.reply_error(&m.header(), "org.test.Error.No", &"no"),
                        Mode::Hang => Ok(()),
                    };
                }
            });
            // (the bus may not have seen yet that the last one is gone)
            let t = std::time::Instant::now();
            while let Err(e) = conn.request_name(NAME) {
                assert!(t.elapsed() < Duration::from_secs(20), "{e}");
                std::thread::sleep(Duration::from_millis(5));
            }
            Portal { conn, asked, held }
        }

        /// The late answer to what a [`Mode::Hang`] portal was asked.
        pub fn answer(&self, theme: &'static str) {
            for m in self.held.lock().unwrap().drain(..) {
                self.conn.reply(&m.header(), &values(theme)).unwrap();
            }
        }

        /// `SettingChanged` for the interface key `key`.
        pub fn changed(&self, key: &str, value: &str) {
            let body = ("org.gnome.desktop.interface", key, Value::from(value));
            self.conn
                .emit_signal(None::<&str>, PATH, IFACE, "SettingChanged", &body)
                .unwrap();
        }
    }
}
