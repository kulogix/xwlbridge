//! Notifications: the balloon messages of X tray icons, on the desktop.
//!
//! An X tray icon shows a balloon with `SYSTEM_TRAY_BEGIN_MESSAGE` and `_NET_SYSTEM_TRAY_MESSAGE_DATA`
//! (reassembled by [`super::balloons`]); the desktop shows notifications from
//! `org.freedesktop.Notifications`. The icon's title is the notification's application name and summary, the
//! message its body, the balloon's timeout its expiry. (X apps that notify through the session bus
//! themselves need nothing from the tray: they reach GNOME's notification server directly.)
//!
//! # One connection that stays
//!
//! GNOME Shell takes an app's notifications off the desktop as soon as the connection that sent them leaves
//! the bus (50.1, js/ui/notificationDaemon.js, `FdoNotificationDaemonSource._onNameVanished`). It knows the
//! app by the sender's process, and every shown X window is the bridge's: with one open, a notification sent
//! on a connection of its own is gone within milliseconds. Only without an app is it kept (what makes
//! `notify-send` work). So the bridge has one connection for its notifications ([`Notifier`]), which stays
//! open until the bridge ends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::zvariant::Value;

/// The notification server.
pub const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
pub const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

/// How long the server has to answer. The first notification may have to start it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// `Notify`'s arguments: an application name, an id (none: a new notification), an icon (none), a summary,
/// a body, no actions, no hints, and how long it stays up.
pub type Args<'a> = (
    &'a str,
    u32,
    &'a str,
    &'a str,
    &'a str,
    Vec<&'a str>,
    HashMap<&'a str, Value<'a>>,
    i32,
);

/// What a balloon message becomes.
pub fn notify_args<'a>(app: &'a str, summary: &'a str, body: &'a str, timeout: i32) -> Args<'a> {
    (
        app,
        0,
        "",
        summary,
        body,
        Vec::new(),
        HashMap::new(),
        timeout,
    )
}

/// Sends notifications, all on one connection.
pub struct Notifier {
    /// The bus (`None`: the session's own).
    address: Option<String>,
    /// Opened for the first notification, and again when the bus closed it.
    conn: Mutex<Option<Connection>>,
}

impl Notifier {
    fn new(address: Option<String>) -> Notifier {
        Notifier {
            address,
            conn: Mutex::new(None),
        }
    }

    /// The notifier of the bus at `address`. The session bus (`None`) has one for the whole process: it
    /// outlives the tray, which ends and starts again with the agent.
    pub fn of(address: Option<String>) -> Arc<Notifier> {
        static SESSION: OnceLock<Arc<Notifier>> = OnceLock::new();
        match address {
            None => SESSION
                .get_or_init(|| Arc::new(Notifier::new(None)))
                .clone(),
            Some(_) => Arc::new(Notifier::new(address)),
        }
    }

    /// The connection, if the bus has not closed it.
    fn connection(&self) -> zbus::Result<Connection> {
        let mut held = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(conn) = held.as_ref().filter(|c| !c.is_closed()) {
            return Ok(conn.clone());
        }
        let builder = match &self.address {
            Some(a) => zbus::blocking::connection::Builder::address(a.as_str())?,
            None => zbus::blocking::connection::Builder::session()?,
        };
        let conn = builder.method_timeout(TIMEOUT).build()?;
        Ok(held.insert(conn).clone())
    }

    /// Shows a balloon as a notification.
    pub fn send(&self, app: &str, summary: &str, body: &str, timeout: i32) -> zbus::Result<Shown> {
        let conn = self.connection()?;
        let reply = conn.call_method(
            Some(NOTIFICATIONS),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS),
            "Notify",
            &notify_args(app, summary, body, timeout),
        )?;
        let id = reply.body().deserialize()?;
        let server = reply.header().sender().map(|s| s.to_string());
        Ok(Shown {
            conn,
            server: server.unwrap_or_else(|| NOTIFICATIONS.to_string()),
            id,
        })
    }
}

/// A notification that was sent, and where it is taken back.
#[allow(dead_code)]
pub struct Shown {
    /// The connection it was sent on: GNOME lets no other one close it.
    conn: Connection,
    /// The server that gave the id (its unique name: the ids of another one are not ours).
    server: String,
    id: u32,
}

impl Shown {
    /// Takes the notification off the desktop. Nothing happens if it is gone already.
    #[allow(dead_code)]
    pub fn close(&self) -> zbus::Result<()> {
        self.conn.call_method(
            Some(self.server.as_str()),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS),
            "CloseNotification",
            &(self.id,),
        )?;
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::util::testbus::{TestBus, bus};

    /// What a notification server was asked, and by which connection.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Call {
        Notify {
            sender: String,
            id: u32,
            body: String,
        },
        Close {
            sender: String,
            id: u32,
        },
    }

    impl Call {
        pub fn sender(&self) -> &str {
            match self {
                Call::Notify { sender, .. } | Call::Close { sender, .. } => sender,
            }
        }
    }

    pub type Calls = Arc<Mutex<Vec<Call>>>;

    /// A notification server that shows nothing: its first notification is 101.
    struct FakeServer {
        calls: Calls,
        last: u32,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeServer {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &mut self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            _app: &str,
            _replaces: u32,
            _icon: &str,
            _summary: &str,
            body: String,
            _actions: Vec<String>,
            _hints: HashMap<String, zbus::zvariant::OwnedValue>,
            _timeout: i32,
        ) -> u32 {
            self.last += 1;
            let (sender, id) = (header.sender().unwrap().to_string(), self.last);
            let call = Call::Notify { sender, id, body };
            self.calls.lock().unwrap().push(call);
            id
        }

        fn close_notification(&self, #[zbus(header)] header: zbus::message::Header<'_>, id: u32) {
            let sender = header.sender().unwrap().to_string();
            self.calls.lock().unwrap().push(Call::Close { sender, id });
        }
    }

    /// Serves notifications on `bus` for as long as the connection is kept.
    pub fn serve_notifications(bus: &TestBus) -> (Connection, Calls) {
        let calls = Calls::default();
        let server = FakeServer {
            calls: calls.clone(),
            last: 100,
        };
        let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .serve_at(NOTIFICATIONS_PATH, server)
            .unwrap()
            .name(NOTIFICATIONS)
            .unwrap()
            .build()
            .unwrap();
        (conn, calls)
    }

    /// GNOME Shell takes an app's notifications away when their sender leaves the bus.
    #[test]
    fn the_sender_of_a_notification_stays_on_the_bus() {
        let Some(bus) = bus() else { return };
        let (server, calls) = serve_notifications(&bus);
        let on_the_bus = |name: &str| {
            let dbus = zbus::blocking::fdo::DBusProxy::new(&server).unwrap();
            dbus.name_has_owner(name.try_into().unwrap()).unwrap()
        };
        let notifier = Notifier::of(Some(bus.address.clone()));
        let first = notifier.send("App", "App", "one", 0).unwrap();
        notifier.send("App", "App", "two", 0).unwrap();
        first.close().unwrap();
        let asked = calls.lock().unwrap().clone();
        let sender = asked[0].sender().to_string();
        let senders: Vec<&str> = asked.iter().map(Call::sender).collect();
        assert_eq!(senders, [sender.as_str(); 3], "one connection: {asked:?}");
        assert_eq!(first.id, 101);
        assert!(
            matches!(&asked[2], Call::Close { id: 101, .. }),
            "{asked:?}"
        );
        assert!(on_the_bus(&sender), "{sender} has left the bus");
        drop(notifier);
    }

    #[test]
    fn a_connection_the_bus_closed_is_opened_again() {
        let Some(bus) = bus() else { return };
        let (_server, calls) = serve_notifications(&bus);
        let notifier = Notifier::of(Some(bus.address.clone()));
        let before = notifier.send("App", "App", "before", 0).unwrap();
        before.conn.clone().close().unwrap();
        let after = notifier.send("App", "App", "after", 0).unwrap();
        after.close().unwrap();
        // (the first one can't be closed any more)
        assert!(before.close().is_err());
        let asked = calls.lock().unwrap().clone();
        assert_eq!(asked.len(), 3, "{asked:?}");
        assert_ne!(asked[0].sender(), asked[1].sender());
        assert_eq!(asked[1].sender(), asked[2].sender());
    }

    #[test]
    fn the_session_bus_has_one_notifier() {
        assert!(Arc::ptr_eq(&Notifier::of(None), &Notifier::of(None)));
    }

    #[test]
    fn a_balloon_is_a_notification() {
        let (app, id, icon, summary, body, actions, hints, timeout) =
            notify_args("Gtk icon", "Gtk icon", "Hello, tray", 3000);
        assert_eq!((app, id, icon), ("Gtk icon", 0, ""));
        assert_eq!((summary, body), ("Gtk icon", "Hello, tray"));
        assert!(actions.is_empty() && hints.is_empty());
        assert_eq!(timeout, 3000);
    }
}
