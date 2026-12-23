//! The session bus side of the tray: one item and one menu per icon, and the tray's names.
//!
//! One thread owns the tray's connection (the pattern of [`crate::xvfb::winsync::bus`]): it keeps what is
//! exported in step with the tray ([`Event`]). What the desktop does with an icon arrives as a call on that
//! icon's item or menu, which turns it into a [`Command`] for the tray thread, at the position the call
//! carried.
//!
//! # One connection per icon
//!
//! Each icon is exported on a connection of its own, which owns the icon's well-known name
//! (`org.kde.StatusNotifierItem-<pid>-<n>`, [`candidates`]) and serves the objects [`ITEM_PATH`] and
//! [`MENU_PATH`]. The StatusNotifierWatcher knows an item by its owner's *unique* bus name plus the object
//! path, so a connection per icon is what makes an item go away: dropping the connection (the icon undocked)
//! is a `NameOwnerChanged` the desktop sees, and GNOME's AppIndicator extension destroys the icon with it.
//! (The watcher has no `UnregisterStatusNotifierItem`, and releasing a well-known name does not change the
//! unique name's owner, so one connection for all icons would leave every exited icon in the top bar.)
//!
//! Each item is registered with the StatusNotifierWatcher — again whenever the watcher's owner changes, and
//! once it appears (the watcher is looked for every tick). Without a watcher (GNOME without the AppIndicator
//! extension) the items are exported all the same, and one log line says that nothing shows them.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use zbus::blocking::Connection;
use zbus::names::BusName;

use super::clicks::Command;
use super::item::{self, Shared};
use super::manager::Event;
use super::menu::Menu;
use super::notify::{App, Notifier, Shown};
use crate::xvfb::identity::DesktopIndex;
use crate::xvfb::tray::Look;

pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";
pub const WATCHER_PATH: &str = "/StatusNotifierWatcher";
pub const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";

/// How long the bus thread waits for the tray before it looks at the watcher again.
pub const TICK: Duration = Duration::from_millis(500);

/// The object every icon is exported at (each on its own connection, see the module comment).
pub const ITEM_PATH: &str = "/StatusNotifierItem";

/// The object of every icon's menu.
pub const MENU_PATH: &str = "/StatusNotifierItem/Menu";

/// How many of an app's balloons are remembered, for a click, its cancel and the app's end. An app cancels the
/// message it has just replaced or no longer means, not one from long ago, and GNOME keeps ten of an app.
const REMEMBERED: usize = 32;

/// The names an item may take, in order (the first free one is used per icon).
pub fn candidates(pid: u32) -> impl Iterator<Item = String> {
    (1..).map(move |n| format!("org.kde.StatusNotifierItem-{pid}-{n}"))
}

/// A running bus thread, which ends with the tray's events (or when dropped).
pub struct Session {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // the thread is waiting on the tray: it hears the next clock, sees the flag and lets go
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Starts the bus side: the tray's `events` (none: nothing to show, the thread ends at once) and its
/// `commands`, on the session bus at `address` (`None`: the session's own).
pub fn start(
    events: Option<Receiver<Event>>,
    address: Option<String>,
    commands: Sender<Command>,
) -> Session {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let thread = std::thread::Builder::new()
        .name("tray-bus".into())
        .spawn(move || {
            let Some(events) = events else { return };
            let conn = match connect(address.as_deref()) {
                Ok(c) => c,
                Err(e) => {
                    crate::warning!("-showwindows: tray icons: no session bus ({e})");
                    return;
                }
            };
            Bus::new(conn, address, commands).run(events, &stop_thread);
        })
        .ok();
    Session { stop, thread }
}

/// Connects to the session bus (or the one at `address`: the tests' private bus).
pub fn connect(address: Option<&str>) -> zbus::Result<Connection> {
    let b = match address {
        Some(a) => zbus::blocking::connection::Builder::address(a)?,
        None => zbus::blocking::connection::Builder::session()?,
    };
    b.method_timeout(Duration::from_secs(5)).build()
}

/// The unique name of the StatusNotifierWatcher's owner, if there is one.
#[allow(dead_code)]
pub fn watcher(conn: &Connection) -> Option<String> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn).ok()?;
    let name = BusName::try_from(WATCHER).ok()?;
    dbus.get_name_owner(name).ok().map(|o| o.to_string())
}

/// One exported icon.
struct Icon {
    /// The icon's own connection: it owns the icon's well-known name and its unique name is what the
    /// watcher knows the item by, so ending the connection takes the icon off the desktop.
    conn: Connection,
    shared: Arc<Shared>,
    /// The well-known name it owns (`org.kde.StatusNotifierItem-<pid>-<n>`).
    #[allow(dead_code)]
    name: String,
    /// The look the desktop has of it.
    #[allow(dead_code)]
    sent: Look,
}

/// A balloon that was sent as a notification.
struct Balloon {
    /// The icon it is from, for as long as that is docked, and the id the icon cancels it by.
    container: Option<u32>,
    id: u32,
    /// Its app has a desktop entry.
    known: bool,
    shown: Shown,
}

struct Bus {
    /// The tray's own connection: the watcher is looked for on it.
    conn: Connection,
    /// The bus the icons get connections of their own on (`None`: the session's own).
    address: Option<String>,
    items: HashMap<u32, Icon>,
    /// The watcher our items were registered with.
    registered: Option<String>,
    commands: Sender<Command>,
    reported: bool,
    /// Sends the balloons as notifications.
    notifier: Arc<Notifier>,
    /// The installed apps, read for the first balloon and again when they changed.
    apps: Option<DesktopIndex>,
    /// The last balloons of each X client ([`REMEMBERED`]), the newest first.
    balloons: HashMap<u32, VecDeque<Balloon>>,
}

impl Bus {
    fn new(conn: Connection, address: Option<String>, commands: Sender<Command>) -> Bus {
        Bus {
            conn,
            notifier: Notifier::of(address.clone()),
            address,
            items: HashMap::new(),
            registered: None,
            commands,
            reported: false,
            apps: None,
            balloons: HashMap::new(),
        }
    }

    fn run(mut self, events: Receiver<Event>, stop: &AtomicBool) {
        let mut watcher = session_watcher(&self.conn);
        if watcher.is_none() {
            self.no_watcher();
        }
        loop {
            self.register(watcher.as_deref());
            match events.recv_timeout(TICK) {
                Ok(event) => self.event(event),
                Err(RecvTimeoutError::Timeout) if stop.load(Ordering::SeqCst) => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            loop {
                match events.try_recv() {
                    Ok(event) => self.event(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
            // the watcher coming or going: the items register with the new one
            let now = session_watcher(&self.conn);
            if now != watcher {
                watcher = now;
                self.registered = None;
            }
        }
        self.items.clear();
    }

    fn no_watcher(&mut self) {
        if !self.reported {
            self.reported = true;
            crate::log!(
                "-showwindows: no StatusNotifierWatcher on the session bus: the tray icons of X apps are docked but nothing shows them (GNOME needs the AppIndicator extension, gnome-shell-extension-appindicator); they appear as soon as one is there"
            );
        }
    }

    /// Registers every item with the watcher, once per watcher.
    fn register(&mut self, watcher: Option<&str>) {
        let Some(watcher) = watcher else { return };
        if self.registered.as_deref() == Some(watcher) {
            return;
        }
        self.registered = Some(watcher.to_string());
        for (container, icon) in &self.items {
            register_one(*container, icon, watcher);
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Docked { container, look } => self.dock(container, look),
            Event::Look { container, look } => self.look(container, *look),
            Event::Undocked { container } => self.undock(container),
            Event::Notify {
                container,
                client,
                id,
                classes,
                shown,
                title,
                text,
                timeout,
            } => {
                let apps = match self.apps.take() {
                    Some(apps) if !apps.is_stale() => apps,
                    _ => DesktopIndex::from_env(),
                };
                let app = App::of(self.apps.insert(apps), &classes, shown, &title);
                self.notify(container, client, id, &app, &title, &text, timeout);
            }
            Event::Cancel { container, id } => self.cancel(container, id),
            Event::Ended { client } => self.ended(client),
        }
    }

    fn dock(&mut self, container: u32, look: Look) {
        // the icon's own connection: the watcher knows the item by its unique name, which goes with it
        let conn = match connect(self.address.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                crate::warning!(
                    "-showwindows: tray: can't export icon {container:#x}: no session bus ({e})"
                );
                return;
            }
        };
        let Some(name) = free_name(&conn) else {
            crate::warning!(
                "-showwindows: tray: no free org.kde.StatusNotifierItem-<pid>-<n> name for icon {container:#x}"
            );
            return;
        };
        let shared = Shared::new(container, look.clone(), self.commands.clone());
        {
            let server = conn.object_server();
            let _ = server.at(ITEM_PATH, item::Item::new(shared.clone()));
            let _ = server.at(MENU_PATH, Menu::new(shared.clone()));
        }
        self.items.insert(
            container,
            Icon {
                conn,
                shared,
                name: name.clone(),
                sent: look,
            },
        );
        crate::vlog!("-showwindows: tray icon {container:#x} exported as {name}");
        if let Some(watcher) = session_watcher(&self.conn)
            && let Some(icon) = self.items.get(&container)
        {
            register_one(container, icon, &watcher);
        }
    }

    fn look(&mut self, container: u32, look: Look) {
        let Some(icon) = self.items.get(&container) else {
            return;
        };
        let changed = icon.shared.set_look(look);
        if changed == item::Changed::default() {
            return;
        }
        let told = icon
            .conn
            .object_server()
            .interface::<_, item::Item>(ITEM_PATH)
            .and_then(|item| zbus::block_on(item::Item::tell(item.signal_emitter(), changed)));
        if let Err(e) = told {
            crate::vlog!(
                "-showwindows: tray: can't tell the desktop icon {container:#x} changed: {e}"
            );
        }
    }

    fn undock(&mut self, container: u32) {
        // (its notifications stay on the desktop, for as long as its app runs)
        for balloon in self.balloons.values_mut().flatten() {
            balloon.container.take_if(|c| *c == container);
        }
        // dropping the icon's connection ends its unique name: the watcher (and the desktop) drops the item
        if let Some(icon) = self.items.remove(&container) {
            crate::vlog!(
                "-showwindows: tray icon {container:#x} unexported ({})",
                icon.name
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &mut self,
        container: u32,
        client: u32,
        id: u32,
        app: &App,
        title: &str,
        text: &str,
        timeout: i32,
    ) {
        let summary = if title.is_empty() { &app.name } else { title };
        let icon = self.items.get(&container).map(|i| i.shared.clone());
        let picture = icon.as_ref().and_then(|i| i.look().pixmaps().pop());
        let clicked = move |token: &str| {
            if let Some(icon) = &icon {
                icon.provide_token(token);
                icon.send(Command::Open { container, client });
            }
        };
        let sent = self
            .notifier
            .send(app, picture.as_ref(), summary, text, timeout, clicked);
        match sent {
            Ok(shown) => {
                let last = self.balloons.entry(client).or_default();
                last.truncate(REMEMBERED - 1);
                last.push_front(Balloon {
                    container: Some(container),
                    id,
                    known: app.entry.is_some(),
                    shown,
                });
            }
            Err(e) => {
                crate::vlog!("-showwindows: tray: no notification ({e}): {title}: {text}");
            }
        }
    }

    /// The icon takes its balloon `id` back: that notification is closed, no other one.
    fn cancel(&mut self, container: u32, id: u32) {
        // (the newest of them, should a client count from the start again)
        let named = |b: &Balloon| b.container == Some(container) && b.id == id;
        let balloon = self
            .balloons
            .values_mut()
            .find_map(|last| last.remove(last.iter().position(named)?));
        if let Some(balloon) = balloon {
            balloon.close();
        }
    }

    /// The X client `client` has ended. GNOME Shell takes the notifications of an app it knows off the desktop
    /// when the app leaves the session bus, and leaves those of the others (js/ui/notificationDaemon.js,
    /// `_onNameVanished`). These are all sent by the bridge, so it does that for the app. A click on one that
    /// stays then only closes it.
    fn ended(&mut self, client: u32) {
        for balloon in self.balloons.remove(&client).unwrap_or_default() {
            if balloon.known {
                balloon.close();
            }
        }
    }
}

impl Balloon {
    fn close(&self) {
        if let Err(e) = self.shown.close() {
            crate::vlog!("-showwindows: tray: balloon {}: {e}", self.id);
        }
    }
}

/// The first free `org.kde.StatusNotifierItem-<pid>-<n>` on `conn`.
fn free_name(conn: &Connection) -> Option<String> {
    // no AllowReplacement/ReplaceExisting (the defaults of request_name): two icons would take the same
    // name from each other; DoNotQueue: a name that is taken is the next one's turn
    let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
    candidates(std::process::id())
        .find(|name| conn.request_name_with_flags(name.as_str(), flags).is_ok())
}

/// Registers one icon's item with `watcher` from the icon's own connection (which is the item's service).
fn register_one(container: u32, icon: &Icon, watcher: &str) {
    let Ok(proxy) = zbus::blocking::Proxy::new(&icon.conn, watcher, WATCHER_PATH, WATCHER_IFACE)
    else {
        return;
    };
    if let Err(e) = proxy.call::<_, _, ()>("RegisterStatusNotifierItem", &(ITEM_PATH,)) {
        crate::vlog!("-showwindows: tray: can't register icon {container:#x}, {e}");
    }
}

/// [`watcher`] (a free function here so that the names above read the same everywhere).
fn session_watcher(conn: &Connection) -> Option<String> {
    watcher(conn)
}

/// The tray's icons on a private bus, for the tests (`util::testbus`, on which nothing is activated): a
/// watcher and the icon of one tray.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testbus::bus;

    #[test]
    fn the_watcher_is_found_when_it_is_there() {
        let Some(bus) = bus() else { return };
        let conn = connect(Some(&bus.address)).unwrap();
        assert_eq!(watcher(&conn), None);
    }

    /// A fake StatusNotifierWatcher: it records every registration (its name is what the tray looks for).
    struct FakeWatcher {
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl FakeWatcher {
        fn register_status_notifier_item(&self, service: &str) {
            self.calls.lock().unwrap().push(service.to_string());
        }
    }

    fn serve_watcher(conn: &Connection, calls: Arc<std::sync::Mutex<Vec<String>>>) {
        conn.object_server()
            .at(WATCHER_PATH, FakeWatcher { calls })
            .unwrap();
        conn.request_name(WATCHER).unwrap();
        assert!(watcher(conn).is_some());
    }

    fn owner_of(conn: &Connection, name: &str) -> Option<String> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn).ok()?;
        dbus.get_name_owner(BusName::try_from(name).ok()?)
            .ok()
            .map(|o| o.to_string())
    }

    #[test]
    fn an_icon_is_registered_from_its_own_connection_that_ends_with_it() {
        let Some(bus) = bus() else { return };
        let watcher_conn = connect(Some(&bus.address)).unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        serve_watcher(&watcher_conn, calls.clone());
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut tray = Bus::new(
            connect(Some(&bus.address)).unwrap(),
            Some(bus.address.clone()),
            tx,
        );
        tray.dock(0x1234, Look::default());
        tray.dock(0x5678, Look::default());
        // each icon registers the same object path, from a connection of its own
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[ITEM_PATH.to_string(), ITEM_PATH.to_string()]
        );
        let names: Vec<String> = [&tray.items[&0x1234], &tray.items[&0x5678]]
            .iter()
            .map(|icon| icon.name.clone())
            .collect();
        assert_ne!(names[0], names[1]);
        for name in &names {
            assert!(owner_of(&watcher_conn, name).is_some(), "{name}");
        }
        let (first_name, first_owner) = (names[0].clone(), owner_of(&watcher_conn, &names[0]));
        // undocking ends the icon's connection: its name goes (the watcher then drops the item)
        tray.undock(0x1234);
        let mut gone = false;
        for _ in 0..150 {
            if owner_of(&watcher_conn, &first_name) != first_owner {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            gone,
            "the icon's connection is still on the bus as {first_name}"
        );
        assert!(owner_of(&watcher_conn, &names[1]).is_some());
    }

    /// The types are those of the protocol (org.kde.StatusNotifierItem.xml): GNOME's AppIndicator extension reads
    /// no property that has another.
    #[test]
    fn an_items_properties_have_the_types_of_the_protocol() {
        let Some(bus) = bus() else { return };
        let conn = connect(Some(&bus.address)).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut tray = Bus::new(conn.clone(), Some(bus.address.clone()), tx);
        tray.dock(0x1234, Look::default());
        let name = tray.items[&0x1234].name.clone();
        let properties = "org.freedesktop.DBus.Properties";
        let item = zbus::blocking::Proxy::new(&conn, name, ITEM_PATH, properties).unwrap();
        let all: HashMap<String, zbus::zvariant::OwnedValue> = item
            .call("GetAll", &("org.kde.StatusNotifierItem",))
            .unwrap();
        let types: std::collections::BTreeMap<&str, String> = all
            .iter()
            .map(|(name, value)| (name.as_str(), value.value_signature().to_string()))
            .collect();
        let want = [
            ("Category", "s"),
            ("IconName", "s"),
            ("IconPixmap", "a(iiay)"),
            ("IconThemePath", "s"),
            ("Id", "s"),
            ("ItemIsMenu", "b"),
            ("Menu", "o"),
            ("Status", "s"),
            ("Title", "s"),
            ("ToolTip", "(sa(iiay)ss)"),
            ("WindowId", "i"),
        ];
        assert_eq!(types, want.map(|(name, t)| (name, t.to_string())).into());
        assert_eq!(String::try_from(all["Status"].clone()).unwrap(), "Active");
    }

    /// A cancel names one message of one icon. (GNOME closes a notification only for the connection that
    /// sent it.)
    #[test]
    fn a_cancel_closes_the_balloon_it_names() {
        use crate::xvfb::tray::notify::tests::{Call, serve_notifications};
        let Some(bus) = bus() else { return };
        let (_server, calls) = serve_notifications(&bus);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut tray = Bus::new(
            connect(Some(&bus.address)).unwrap(),
            Some(bus.address.clone()),
            tx,
        );
        let balloon = |container, id, text: &str| Event::Notify {
            container,
            client: 0x1000,
            id,
            classes: Vec::new(),
            shown: 0,
            title: "Title".into(),
            text: text.into(),
            timeout: 0,
        };
        // every icon counts from 1
        tray.event(balloon(0x10, 1, "first"));
        tray.event(balloon(0x10, 2, "second"));
        tray.event(balloon(0x20, 1, "another icon's"));
        let shown = std::mem::take(&mut *calls.lock().unwrap());
        let sender = shown[0].sender().to_string();
        let ids: Vec<(u32, &str)> = shown
            .iter()
            .map(|c| match c {
                Call::Notify { id, body, .. } => (*id, body.as_str()),
                other => panic!("{other:?}"),
            })
            .collect();
        let want = [(101, "first"), (102, "second"), (103, "another icon's")];
        assert_eq!(ids, want);
        // the first icon's first one, once; a number it never used; and one of an icon that is gone
        for (container, id) in [(0x10, 1), (0x10, 1), (0x10, 3), (0x30, 1)] {
            tray.event(Event::Cancel { container, id });
        }
        let close = |id| Call::Close {
            sender: sender.clone(),
            id,
        };
        assert_eq!(*calls.lock().unwrap(), [close(101)]);
        tray.event(Event::Undocked { container: 0x10 });
        for container in [0x10, 0x20] {
            tray.event(Event::Cancel { container, id: 1 });
            tray.event(Event::Cancel { container, id: 2 });
        }
        assert_eq!(*calls.lock().unwrap(), [close(101), close(103)]);
    }

    /// The messages of an app that has ended go, as GNOME's own do: those of an app with a desktop entry.
    #[test]
    fn the_balloons_of_an_app_go_when_it_ends() {
        use crate::xvfb::tray::notify::tests::{Call, serve_notifications};
        let Some(bus) = bus() else { return };
        let (_server, calls) = serve_notifications(&bus);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut tray = Bus::new(
            connect(Some(&bus.address)).unwrap(),
            Some(bus.address.clone()),
            tx,
        );
        let dir = std::env::temp_dir().join(format!("xwlbridge-ended-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = "[Desktop Entry]\nType=Application\nName=Mail\nStartupWMClass=mail\n";
        std::fs::write(dir.join("mail.desktop"), entry).unwrap();
        tray.apps = Some(DesktopIndex::new(vec![dir.clone()], vec![], vec![]));
        // (client, icon, class): two icons of one app, another app with an entry, one without
        let sent = [
            (0x1000, 0x10, "mail"),
            (0x1000, 0x11, "mail"),
            (0x2000, 0x20, "mail"),
            (0x3000, 0x30, "tool"),
        ];
        for (client, container, class) in sent {
            tray.event(Event::Notify {
                container,
                client,
                id: 1,
                classes: vec![(class.into(), class.into())],
                shown: 0,
                title: String::new(),
                text: "text".into(),
                timeout: 0,
            });
        }
        std::fs::remove_dir_all(&dir).unwrap();
        let closed = || {
            let mut calls = calls.lock().unwrap();
            let ids = calls.drain(..).filter_map(|c| match c {
                Call::Close { id, .. } => Some(id),
                _ => None,
            });
            let mut ids: Vec<u32> = ids.collect();
            ids.sort();
            ids
        };
        for container in [0x10, 0x11, 0x20, 0x30] {
            tray.event(Event::Undocked { container });
        }
        assert_eq!(closed(), [], "an app may run on without its icon");
        for client in [0x1000, 0x1000, 0x3000, 0x4000] {
            tray.event(Event::Ended { client });
        }
        assert_eq!(closed(), [101, 102]);
    }

    /// A click on a balloon: the desktop's activation token is kept for the icon's client, and the tray is
    /// asked to bring its app up. The balloon says which app that is, and has the icon's picture.
    #[test]
    fn a_click_on_a_balloon_opens_its_icons_app() {
        use crate::xvfb::tray::notify::tests::{Call, serve_notifications, tell};
        let Some(bus) = bus() else { return };
        let (server, calls) = serve_notifications(&bus);
        let (tx, asked) = std::sync::mpsc::channel();
        let mut tray = Bus::new(
            connect(Some(&bus.address)).unwrap(),
            Some(bus.address.clone()),
            tx,
        );
        // (a client number of its own: the store is the process's)
        let client = 0x7abc_0000;
        let look = Look {
            client,
            ..Look::default()
        };
        tray.dock(0x10, look);
        tray.event(Event::Notify {
            container: 0x10,
            client,
            id: 1,
            classes: vec![("a-balloon-app".into(), "A-balloon-app".into())],
            shown: 0,
            title: String::new(),
            text: "text".into(),
            timeout: 0,
        });
        let Call::Notify {
            sender, app, id, ..
        } = calls.lock().unwrap()[0].clone()
        else {
            panic!("no notification");
        };
        assert_eq!(app, "A-balloon-app");
        // (it does so for an icon that is gone, too: the app may have a window)
        tray.event(Event::Undocked { container: 0x10 });
        tell(&server, &sender, "ActivationToken", &(id, "a token"));
        tell(&server, &sender, "ActionInvoked", &(id, "default"));
        let open = asked.recv_timeout(Duration::from_secs(20));
        let container = 0x10;
        assert_eq!(open, Ok(Command::Open { container, client }));
        let token = crate::xvfb::tray::tokens::Store::global().take(client);
        assert_eq!(token.as_deref(), Some("a token"));
    }

    /// The message of an app without an entry stays when the app ends, and the X server gives the app's number to
    /// another one: a click on the message is not that one's. Nor is it anybody's when the tray has ended.
    #[test]
    fn a_click_on_a_balloon_opens_nothing_once_its_app_has_ended() {
        use crate::xvfb::tray::notify::tests::{serve_notifications, tell};
        use crate::xvfb::tray::tokens::Store;
        let Some(bus) = bus() else { return };
        let (server, calls) = serve_notifications(&bus);
        let (tx, asked) = std::sync::mpsc::channel();
        let mut tray = Bus::new(
            connect(Some(&bus.address)).unwrap(),
            Some(bus.address.clone()),
            tx,
        );
        // (the session's notifier outlives the tray)
        let notifier = tray.notifier.clone();
        let (runs, ends) = (0x7abd_0000, 0x7abe_0000);
        for (container, client) in [(0x10, runs), (0x20, ends)] {
            let look = Look {
                client,
                ..Look::default()
            };
            tray.dock(container, look);
            tray.event(Event::Notify {
                container,
                client,
                id: 1,
                classes: Vec::new(),
                shown: 0,
                title: String::new(),
                text: "text".into(),
                timeout: 0,
            });
            tray.event(Event::Undocked { container });
        }
        tray.event(Event::Ended { client: ends });
        let sent = calls.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "both stay: {sent:?}");
        let click = |id: u32| {
            tell(&server, sent[0].sender(), "ActivationToken", &(id, "token"));
            tell(&server, sent[0].sender(), "ActionInvoked", &(id, "default"));
        };
        let token = |client| Store::global().take(client);
        let patience = Duration::from_secs(20);
        // (they are heard one after the other)
        click(102);
        click(101);
        let open = Command::Open {
            container: 0x10,
            client: runs,
        };
        assert_eq!(asked.recv_timeout(patience), Ok(open));
        assert_eq!((token(ends), token(runs)), (None, Some("token".into())));

        drop(tray);
        let (tx, heard) = std::sync::mpsc::channel();
        let clicked = move |_: &str| tx.send(()).unwrap();
        let app = App::default();
        let _last = notifier.send(&app, None, "", "", 0, clicked).unwrap();
        click(101);
        click(103);
        assert_eq!(heard.recv_timeout(patience), Ok(()));
        assert_eq!(token(runs), None);
        assert!(asked.try_recv().is_err());
    }

    /// What a StatusNotifier host sees of an X icon that only draws itself again: `NewIcon`, and then the
    /// new pixels (GNOME's AppIndicator extension reads `IconPixmap` again at that signal alone).
    #[test]
    fn the_desktop_is_told_when_an_icon_redraws_itself() {
        use crate::xvfb::tests::TestXvfb;
        use crate::xvfb::tray::manager::tests::{PATIENCE, TestIcon, Tray, solid};
        use zbus::zvariant::OwnedValue;
        let (Some(bus), Some(xvfb)) = (bus(), TestXvfb::start()) else {
            return;
        };
        let host = connect(Some(&bus.address)).unwrap();
        let mut tray = Tray::start(&xvfb);
        let (tx, _commands) = std::sync::mpsc::channel();
        let _session = start(tray.events.take(), Some(bus.address.clone()), tx);
        let icon = TestIcon::dock(&xvfb);
        let name = candidates(std::process::id()).next().unwrap();
        let since = std::time::Instant::now();
        while owner_of(&host, &name).is_none() {
            assert!(since.elapsed() < PATIENCE, "the icon is not exported");
            std::thread::sleep(Duration::from_millis(20));
        }
        let item = |iface| {
            zbus::blocking::Proxy::new(&host, name.clone(), ITEM_PATH, iface)
                .expect("a proxy of the item")
        };
        let signals = item("org.kde.StatusNotifierItem")
            .receive_signal("NewIcon")
            .unwrap();
        let (tx, new_icon) = std::sync::mpsc::channel();
        std::thread::spawn(move || signals.for_each(|_| tx.send(()).unwrap_or(())));
        let properties = item("org.freedesktop.DBus.Properties");
        let pixmaps = || {
            let args = ("org.kde.StatusNotifierItem", "IconPixmap");
            let value: OwnedValue = properties.call("Get", &args).unwrap();
            item::Pixmaps::try_from(value).unwrap()
        };
        for rgb in [0xff_0000, 0x00_00ff] {
            icon.paint(rgb);
            // the signal, then the property: a host reads nothing it is not told of
            loop {
                let told = new_icon.recv_timeout(PATIENCE);
                told.unwrap_or_else(|e| panic!("no NewIcon for {rgb:06x}: {e}"));
                if pixmaps() == [solid(rgb)] {
                    break;
                }
            }
        }
        // the app hides the icon: a host has no place for a passive one
        let statuses = item("org.kde.StatusNotifierItem")
            .receive_signal("NewStatus")
            .unwrap();
        let (tx, new_status) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            statuses.for_each(|m| {
                tx.send(m.body().deserialize::<String>().unwrap())
                    .unwrap_or(())
            })
        });
        for (flags, status) in [(0, "Passive"), (1, "Active")] {
            icon.info("_XEMBED_INFO", &[1, flags]);
            assert_eq!(new_status.recv_timeout(PATIENCE).as_deref(), Ok(status));
            let args = ("org.kde.StatusNotifierItem", "Status");
            let now: OwnedValue = properties.call("Get", &args).unwrap();
            assert_eq!(String::try_from(now).unwrap(), status);
        }
    }
}
