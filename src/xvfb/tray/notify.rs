//! Notifications: the balloon messages of X tray icons, on the desktop.
//!
//! An X tray icon shows a balloon with `SYSTEM_TRAY_BEGIN_MESSAGE` and `_NET_SYSTEM_TRAY_MESSAGE_DATA`
//! (reassembled by [`super::balloons`]); the desktop shows notifications from
//! `org.freedesktop.Notifications`. The icon's title is the notification's summary, the message its body, the
//! balloon's timeout its expiry, and the icon's app ([`App`]) the app it is from. (X apps that notify through
//! the session bus themselves need nothing from the tray: they reach GNOME's notification server directly.)
//!
//! # One connection that stays
//!
//! GNOME Shell takes an app's notifications off the desktop as soon as the connection that sent them leaves
//! the bus (50.1, js/ui/notificationDaemon.js, `FdoNotificationDaemonSource._onNameVanished`). So the bridge
//! has one connection for its notifications ([`Notifier`]), which stays open until the bridge ends.
//!
//! # Whose notification it is
//!
//! GNOME Shell looks for the app by the sender's process before it reads what the notification says of it
//! (the same file, `_getApp`), and every shown X window is the bridge's: a balloon sent from the bridge's
//! process has the name and the icon of one of the shown X apps, whichever comes first. The bus knows the
//! process of a connection by who called `connect`. So a child of the bridge does that for this one
//! connection, and ends at once ([`connect_apart`]): the bridge has the connection, the process it counts for
//! has no window, and the notification's own `desktop-entry` and application name decide. The ended child is
//! kept (as a "defunct" process, which takes a number and no memory) for as long as the connection: the bus
//! does not say whose it is once the number is free (dbus-daemon 1.16), and GNOME then refuses the
//! notification. Nothing is left of either when the bridge ends.
//!
//! # A click
//!
//! A click on a notification brings its app up. GNOME Shell does that by itself for an app it knows, if the
//! notification has no action of its own: it activates the app's window, leaves the overview and closes the
//! calendar with its message list (the same file, `openApp`). So the balloon of an app with a desktop entry and
//! a shown window has none ([`App::shown`]). Without a window GNOME would start the app once more, and
//! without an entry it would do nothing: those have a `default` action, which comes back to the tray until
//! the app ends ([`Shown`]).

use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::mem::offset_of;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use zbus::address::transport::{Transport, UnixSocket};
use zbus::blocking::connection::Builder;
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::Value;

use super::pixels::Pixmap;
use crate::xvfb::identity::DesktopIndex;
use crate::xvfb::pngout;

/// The notification server.
pub const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
pub const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

/// How long the server has to answer. The first notification may have to start it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The app a balloon is from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct App {
    /// Its own name, which heads the notification when the desktop has no entry of it.
    pub name: String,
    /// The desktop id of its entry (no `.desktop`): the desktop has the name and the icon from there.
    pub entry: Option<String>,
    /// The desktop shows a window of that entry, and has had the time to read the entry.
    pub shown: bool,
}

impl App {
    /// The app behind a tray icon: `classes` are the `WM_CLASS`es (instance, class) of its X client's
    /// windows, those that tell most first (`shown` of them are of shown windows), and `title` is the
    /// icon's. The entry is the one GNOME finds for a window with that class, so that the app of a balloon is
    /// the app of its windows.
    pub fn of(apps: &DesktopIndex, classes: &[(String, String)], shown: usize, title: &str) -> App {
        let known = classes
            .iter()
            .enumerate()
            .find_map(|(at, (i, c))| Some((at, apps.desktop_id(i, c)?)));
        let shown = known.as_ref().is_some_and(|(at, _)| *at < shown) && apps.is_settled();
        let (at, entry) = known.map_or((0, None), |(at, id)| (at, Some(id)));
        let name = classes[at..]
            .iter()
            .flat_map(|(instance, class)| [class.as_str(), instance.as_str()])
            .chain([title])
            .find(|name| !name.trim().is_empty())
            .unwrap_or_default();
        App {
            name: name.to_string(),
            entry,
            shown,
        }
    }
}

/// `Notify`'s arguments: an application name, an id (none: a new notification), an icon, a summary, a body,
/// the actions (what a click does), the hints, and how long it stays up.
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

/// What a balloon message becomes. GNOME shows `picture` beside the app's name if it knows no entry of it.
/// `opens`: the server brings up an app's shown window itself.
pub fn notify_args<'a>(
    app: &'a App,
    opens: bool,
    picture: &'a str,
    summary: &'a str,
    body: &'a str,
    timeout: i32,
) -> Args<'a> {
    let entry = app.entry.as_deref();
    (
        &app.name,
        0,
        picture,
        summary,
        body,
        if opens && app.shown {
            Vec::new()
        } else {
            vec!["default", "Open"]
        },
        HashMap::from_iter(entry.map(|id| ("desktop-entry", Value::from(id)))),
        timeout,
    )
}

/// What is told of a click on a notification, with the desktop's activation token (or an empty one). Kept
/// until the server says that the notification is closed, or its [`Shown`] is dropped.
type Clicked = Box<dyn Fn(&str) + Send>;
type AllUp = Arc<Mutex<HashMap<u32, Clicked>>>;

/// The tray icons' pictures, in files that the notification server reads. The same picture is always the same
/// file: GNOME has one icon for all notifications of an app, which it takes from the last one, and keeps what
/// it has read of a file until it ends.
#[derive(Default)]
struct Pictures {
    /// The one used last first.
    files: VecDeque<PathBuf>,
    /// The bridge ends: there are no more.
    closed: bool,
}

impl Pictures {
    /// How many there are at most: an app may draw something new for every message.
    const MOST: usize = 64;

    /// The file with `picture`, in `dir`.
    fn file(&mut self, dir: &Path, picture: &Pixmap) -> Option<PathBuf> {
        if self.closed {
            return None;
        }
        let (width, height, argb) = picture;
        let mut hash = DefaultHasher::new();
        picture.hash(&mut hash);
        let (pid, hash) = (std::process::id(), hash.finish());
        let path = dir.join(format!("xwlbridge-balloon-{pid}-{hash:016x}.png"));
        self.files.retain(|f| *f != path);
        if !path.exists() {
            let rgba: Vec<u8> = argb
                .chunks_exact(4)
                .flat_map(|p| [p[1], p[2], p[3], p[0]])
                .collect();
            let png = pngout::encode_rgba(*width as u32, *height as u32, &rgba);
            std::fs::write(&path, png).ok()?;
        }
        self.files.push_front(path.clone());
        for old in self.files.drain(Self::MOST.min(self.files.len())..) {
            let _ = std::fs::remove_file(old);
        }
        Some(path)
    }

    fn remove(&mut self) {
        for file in self.files.drain(..) {
            let _ = std::fs::remove_file(file);
        }
    }
}

impl Drop for Pictures {
    fn drop(&mut self) {
        self.remove();
    }
}

/// The bridge ends: the pictures of the session's notifications go with it.
pub fn end() {
    if let Some(notifier) = SESSION.get() {
        let mut pictures = lock(&notifier.pictures);
        pictures.closed = true;
        pictures.remove();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A child that has ended and keeps its process number until this is dropped.
pub(super) struct Ended(libc::pid_t);

impl Drop for Ended {
    fn drop(&mut self) {
        // SAFETY: our own child, which nothing else waits for
        unsafe { libc::waitpid(self.0, std::ptr::null_mut(), 0) };
    }
}

/// A connection to `socket` that a child of this process made (see the module comment).
pub(super) fn connect_apart(socket: &UnixSocket) -> io::Result<(UnixStream, Ended)> {
    // (a path ends with a NUL, an abstract name starts with one)
    let (at, name, end) = match socket {
        UnixSocket::File(path) => (0, path.as_os_str().as_bytes(), 1),
        UnixSocket::Abstract(name) => (1, name.as_bytes(), 0),
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    // SAFETY: a sockaddr_un of zeroes is a valid (empty) one
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if at + name.len() + end > addr.sun_path.len() {
        return Err(io::ErrorKind::InvalidFilename.into());
    }
    for (to, from) in addr.sun_path[at..].iter_mut().zip(name) {
        *to = *from as libc::c_char;
    }
    let len = offset_of!(libc::sockaddr_un, sun_path) + at + name.len() + end;
    // SAFETY: a new descriptor, owned from here on
    let stream = unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        UnixStream::from_raw_fd(fd)
    };
    let fd = stream.as_raw_fd();
    // SAFETY: the child makes two async-signal-safe calls and is gone: it runs none of our code
    let child = unsafe {
        let child = libc::fork();
        if child == 0 {
            libc::connect(fd, (&raw const addr).cast(), len as libc::socklen_t);
            libc::_exit(0);
        }
        child
    };
    if child < 0 {
        return Err(io::Error::last_os_error());
    }
    let child = Ended(child);
    // SAFETY: `info` is a valid siginfo_t to write to. WNOWAIT: the child keeps its number
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let how = libc::WEXITED | libc::WNOWAIT;
        while libc::waitid(libc::P_PID, child.0 as libc::id_t, &mut info, how) < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
    stream.peer_addr()?; // (not connected: the child could not)
    Ok((stream, child))
}

/// The connection the notifications go out on.
struct Line {
    conn: Connection,
    /// The process it counts for (none on a bus that is no local socket, and knows no processes).
    _child: Option<Ended>,
    up: AllUp,
    /// The server is GNOME Shell, which brings up the app of a notification without an action.
    gnome: bool,
}

impl Line {
    fn open(address: zbus::Address) -> zbus::Result<Line> {
        let mut child = None;
        let builder = match address.transport() {
            Transport::Unix(unix) => {
                let (stream, ended) = connect_apart(unix.path())?;
                child = Some(ended);
                Builder::async_io_unix_stream(stream)
            }
            _ => Builder::address(address)?,
        };
        let conn = builder.method_timeout(TIMEOUT).build()?;
        let up = AllUp::default();
        hear(&conn, up.clone())?;
        let server = conn.call_method(
            Some(NOTIFICATIONS),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS),
            "GetServerInformation",
            &(),
        );
        let name = server.and_then(|s| s.body().deserialize::<(String, String, String, String)>());
        Ok(Line {
            conn,
            _child: child,
            up,
            gnome: name.is_ok_and(|(name, ..)| name == "gnome-shell"),
        })
    }
}

/// Reads what the server says of the notifications in `up`, until the connection ends.
fn hear(conn: &Connection, up: AllUp) -> zbus::Result<()> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(NOTIFICATIONS)?
        .path(NOTIFICATIONS_PATH)?
        .build();
    let signals = MessageIterator::for_match_rule(rule, conn, Some(64))?;
    let hear = move || {
        let up = || lock(&up);
        let mut token = (0u32, String::new());
        for message in signals.filter_map(Result::ok) {
            let body = message.body();
            match message.header().member().map(|m| m.as_str()) {
                // (comes just before the click it is for)
                Some("ActivationToken") => token = body.deserialize().unwrap_or_default(),
                Some("ActionInvoked") => {
                    if let Ok((id, "default")) = body.deserialize::<(u32, &str)>()
                        && let Some(clicked) = up().get(&id)
                    {
                        clicked(if token.0 == id { &token.1 } else { "" });
                    }
                }
                Some("NotificationClosed") => {
                    if let Ok((id, _)) = body.deserialize::<(u32, u32)>() {
                        up().remove(&id);
                    }
                }
                _ => {}
            }
        }
    };
    std::thread::Builder::new()
        .name("tray-clicks".into())
        .spawn(hear)?;
    Ok(())
}

/// Sends notifications, all on one connection.
pub struct Notifier {
    /// The bus (`None`: the session's own).
    address: Option<String>,
    /// Opened for the first notification, and again when the bus closed it.
    line: Mutex<Option<Line>>,
    pictures: Mutex<Pictures>,
}

static SESSION: OnceLock<Arc<Notifier>> = OnceLock::new();

impl Notifier {
    fn new(address: Option<String>) -> Notifier {
        Notifier {
            address,
            line: Mutex::new(None),
            pictures: Mutex::default(),
        }
    }

    /// The notifier of the bus at `address`. The session bus (`None`) has one for the whole process: it
    /// outlives the tray, which ends and starts again with the agent.
    pub fn of(address: Option<String>) -> Arc<Notifier> {
        match address {
            None => SESSION
                .get_or_init(|| Arc::new(Notifier::new(None)))
                .clone(),
            Some(_) => Arc::new(Notifier::new(address)),
        }
    }

    /// The connection, what is up on it, and whether its server is GNOME Shell.
    fn connection(&self) -> zbus::Result<(Connection, AllUp, bool)> {
        let mut held = lock(&self.line);
        let line = match held.take().filter(|l| !l.conn.is_closed()) {
            Some(line) => line,
            None => Line::open(match &self.address {
                Some(a) => a.parse()?,
                None => zbus::Address::session()?,
            })?,
        };
        let line = held.insert(line);
        Ok((line.conn.clone(), line.up.clone(), line.gnome))
    }

    /// Shows a balloon of `app` as a notification, with the tray icon's `picture`. `clicked` is told of a
    /// click on it.
    pub fn send(
        &self,
        app: &App,
        picture: Option<&Pixmap>,
        summary: &str,
        body: &str,
        timeout: i32,
        clicked: impl Fn(&str) + Send + 'static,
    ) -> zbus::Result<Shown> {
        let (conn, all, gnome) = self.connection()?;
        let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| Path::new(d).is_absolute());
        let file = dir.and_then(|dir| lock(&self.pictures).file(Path::new(&dir), picture?));
        let file = file.as_deref().and_then(Path::to_str).unwrap_or_default();
        // (held until the id is there: a click may come at once)
        let mut up = lock(&all);
        let reply = conn.call_method(
            Some(NOTIFICATIONS),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS),
            "Notify",
            &notify_args(app, gnome, file, summary, body, timeout),
        )?;
        let id = reply.body().deserialize()?;
        up.insert(id, Box::new(clicked));
        drop(up);
        let server = reply.header().sender().map(|s| s.to_string());
        Ok(Shown {
            up: all,
            conn,
            server: server.unwrap_or_else(|| NOTIFICATIONS.to_string()),
            id,
        })
    }
}

/// A notification that was sent, and where it is taken back. A click on it is told of for as long as this is
/// kept: the notification can stay on the desktop when its app has ended, and names that by a number which the
/// X server gives to another app.
pub struct Shown {
    up: AllUp,
    /// The connection it was sent on: GNOME lets no other one close it.
    conn: Connection,
    /// The server that gave the id (its unique name: the ids of another one are not ours).
    server: String,
    id: u32,
}

impl Shown {
    /// Takes the notification off the desktop. Nothing happens if it is gone already.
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

impl Drop for Shown {
    fn drop(&mut self) {
        lock(&self.up).remove(&self.id);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::util::testbus::{TestBus, bus};
    use std::sync::mpsc::channel;

    /// What a notification server was asked, and by which connection.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Call {
        Notify {
            sender: String,
            app: String,
            icon: String,
            id: u32,
            body: String,
            actions: Vec<String>,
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
        name: &'static str,
        calls: Calls,
        last: u32,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeServer {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &mut self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            app: String,
            _replaces: u32,
            icon: String,
            _summary: &str,
            body: String,
            actions: Vec<String>,
            _hints: HashMap<String, zbus::zvariant::OwnedValue>,
            _timeout: i32,
        ) -> u32 {
            self.last += 1;
            let (sender, id) = (header.sender().unwrap().to_string(), self.last);
            let call = Call::Notify {
                sender,
                app,
                icon,
                id,
                body,
                actions,
            };
            self.calls.lock().unwrap().push(call);
            id
        }

        fn get_server_information(&self) -> (&str, &str, &str, &str) {
            (self.name, "", "", "1.2")
        }

        fn close_notification(&self, #[zbus(header)] header: zbus::message::Header<'_>, id: u32) {
            let sender = header.sender().unwrap().to_string();
            self.calls.lock().unwrap().push(Call::Close { sender, id });
        }
    }

    /// Serves notifications on `bus` for as long as the connection is kept.
    pub fn serve_notifications(bus: &TestBus) -> (Connection, Calls) {
        serve_as(bus, "a test")
    }

    fn serve_as(bus: &TestBus, name: &'static str) -> (Connection, Calls) {
        let calls = Calls::default();
        let server = FakeServer {
            name,
            calls: calls.clone(),
            last: 100,
        };
        let conn = Builder::address(bus.address.as_str())
            .unwrap()
            .serve_at(NOTIFICATIONS_PATH, server)
            .unwrap()
            .name(NOTIFICATIONS)
            .unwrap()
            .build()
            .unwrap();
        (conn, calls)
    }

    /// The server tells `to` something of a notification.
    pub fn tell<B>(server: &Connection, to: &str, signal: &str, body: &B)
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    {
        server
            .emit_signal(Some(to), NOTIFICATIONS_PATH, NOTIFICATIONS, signal, body)
            .unwrap();
    }

    fn show(notifier: &Notifier, body: &str) -> Shown {
        let app = App::default();
        notifier.send(&app, None, "App", body, 0, |_| {}).unwrap()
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
        let first = show(&notifier, "one");
        show(&notifier, "two");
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
        let before = show(&notifier, "before");
        before.conn.clone().close().unwrap();
        let after = show(&notifier, "after");
        after.close().unwrap();
        // (the first one can't be closed any more)
        assert!(before.close().is_err());
        let asked = calls.lock().unwrap().clone();
        assert_eq!(asked.len(), 3, "{asked:?}");
        assert_ne!(asked[0].sender(), asked[1].sender());
        assert_eq!(asked[1].sender(), asked[2].sender());
    }

    /// GNOME Shell takes a notification for one of the app whose window has the sender's process, and all
    /// shown X windows have the bridge's.
    #[test]
    fn the_sender_of_a_notification_is_a_process_that_has_ended() {
        let Some(bus) = bus() else { return };
        let (server, calls) = serve_notifications(&bus);
        let dbus = zbus::blocking::fdo::DBusProxy::new(&server).unwrap();
        let notifier = Notifier::of(Some(bus.address.clone()));
        let shown = show(&notifier, "one");
        let sender = calls.lock().unwrap()[0].sender().to_string();
        let pid = dbus
            .get_connection_unix_process_id(sender.as_str().try_into().unwrap())
            .expect("the bus knows the process");
        assert_ne!(pid, std::process::id());
        let stat = || std::fs::read_to_string(format!("/proc/{pid}/stat"));
        assert!(stat().unwrap().contains(") Z "), "{:?} runs", stat());
        // it goes when the connection does
        shown.conn.clone().close().unwrap();
        show(&notifier, "two");
        assert!(stat().is_err(), "{:?} is still there", stat());
    }

    #[test]
    fn the_session_bus_has_one_notifier() {
        assert!(Arc::ptr_eq(&Notifier::of(None), &Notifier::of(None)));
    }

    /// The server tells of a click by the notification's id.
    #[test]
    fn a_click_is_told_to_the_balloon_it_was_on() {
        let Some(bus) = bus() else { return };
        let (server, calls) = serve_notifications(&bus);
        let notifier = Notifier::of(Some(bus.address.clone()));
        let (tx, clicks) = channel();
        let _shown = ["one", "two"].map(|body| {
            let tx = tx.clone();
            let clicked = move |token: &str| tx.send(format!("{body}: {token}")).unwrap();
            let app = App::default();
            notifier.send(&app, None, "App", body, 0, clicked).unwrap()
        });
        let sender = calls.lock().unwrap()[0].sender().to_string();
        let say = |signal, id: u32, what| tell(&server, &sender, signal, &(id, what));
        let told = || clicks.recv_timeout(Duration::from_secs(20)).unwrap();
        say("ActionInvoked", 7, "default");
        say("ActionInvoked", 101, "another action");
        say("ActivationToken", 102, "the token");
        say("ActionInvoked", 102, "default");
        assert_eq!(told(), "two: the token");
        say("ActionInvoked", 101, "default");
        assert_eq!(told(), "one: ", "a token is for one notification");

        let up = lock(&notifier.line).as_ref().unwrap().up.clone();
        tell(&server, &sender, "NotificationClosed", &(101u32, 2u32));
        let since = std::time::Instant::now();
        while lock(&up).contains_key(&101) {
            assert!(since.elapsed().as_secs() < 20, "it is still kept");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(up.lock().unwrap().keys().collect::<Vec<_>>(), [&102]);
    }

    /// GNOME Shell is left to bring up the window of an app it knows: it also leaves the overview.
    #[test]
    fn gnome_opens_the_app_of_a_balloon_that_has_a_window_itself() {
        for (server, shown, action) in [
            ("gnome-shell", true, false),
            ("gnome-shell", false, true),
            ("Plasma", true, true),
        ] {
            let Some(bus) = bus() else { return };
            let (_server, calls) = serve_as(&bus, server);
            let notifier = Notifier::of(Some(bus.address.clone()));
            let app = App {
                name: "Mail".into(),
                entry: Some("org.example.Mail".into()),
                shown,
            };
            let _shown = notifier.send(&app, None, "", "", 0, |_| {}).unwrap();
            let Call::Notify { actions, .. } = calls.lock().unwrap()[0].clone() else {
                panic!("no notification");
            };
            let has = actions.first().map(String::as_str) == Some("default");
            assert_eq!(has, action, "{server}, shown: {shown}: {actions:?}");
        }
    }

    /// GNOME Shell reads a file once, and has one picture for all messages of an app: the last one's.
    #[test]
    fn a_picture_is_one_file_until_the_bridge_ends() {
        let dir = std::env::temp_dir().join(format!("xwlbridge-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let there = || std::fs::read_dir(&dir).unwrap().count();
        let picture = |n: u8| (1, 1, vec![255, 1, 2, n]);
        let mut pictures = Pictures::default();
        let first = pictures.file(&dir, &picture(0)).unwrap();
        assert!(std::fs::read(&first).unwrap().starts_with(b"\x89PNG"));
        assert_ne!(pictures.file(&dir, &picture(1)).unwrap(), first);
        assert_eq!(pictures.file(&dir, &picture(0)).unwrap(), first);
        assert_eq!(there(), 2);
        // the one that was not used for longest makes room
        for n in 2..=Pictures::MOST as u8 {
            pictures.file(&dir, &picture(n)).unwrap();
        }
        assert_eq!(there(), Pictures::MOST);
        assert!(first.exists());
        pictures.file(&dir, &picture(100)).unwrap();
        assert!(!first.exists());
        assert_eq!(there(), Pictures::MOST);
        drop(pictures);
        assert_eq!(there(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The app of a balloon: its desktop entry by the rule for its windows, else its own name.
    #[test]
    fn a_balloon_is_of_its_own_app() {
        let dir = std::env::temp_dir().join(format!("xwlbridge-notify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = "[Desktop Entry]\nType=Application\nName=Mail\nStartupWMClass=mail\n";
        std::fs::write(dir.join("org.example.Mail.desktop"), entry).unwrap();
        let index = || DesktopIndex::new(vec![dir.clone()], vec![], vec![]);
        let new = index();
        let then = std::time::SystemTime::now() - Duration::from_secs(60);
        let opened = std::fs::File::open(&dir).unwrap();
        opened.set_modified(then).unwrap();
        let apps = index();
        std::fs::remove_dir_all(&dir).unwrap();
        let of = |apps: &DesktopIndex, classes: &[(&str, &str)], shown, title| {
            let own = |(a, b): &(&str, &str)| (a.to_string(), b.to_string());
            let classes: Vec<_> = classes.iter().map(own).collect();
            App::of(apps, &classes, shown, title)
        };
        let app = |classes: &[(&str, &str)], title| {
            let app = of(&apps, classes, 0, title);
            (app.name, app.entry)
        };
        let mail = || Some("org.example.Mail".to_string());
        assert_eq!(app(&[("mail", "Mail")], "3 new"), ("Mail".into(), mail()));
        // the window that has an entry says whose it is
        let classes = [("helper", "Helper"), ("mail", "Mail")];
        assert_eq!(app(&classes, ""), ("Mail".into(), mail()));
        assert_eq!(app(&[("tool", "Tool")], "3 new"), ("Tool".into(), None));
        assert_eq!(app(&[("tool", "")], "3 new"), ("tool".into(), None));
        assert_eq!(app(&[], "Icon"), ("Icon".into(), None));

        // the window that has the entry is shown, and GNOME has read the entry
        assert!(!of(&apps, &classes, 1, "").shown);
        assert!(of(&apps, &classes, 2, "").shown);
        assert!(!of(&apps, &[("tool", "Tool")], 1, "").shown);
        assert!(!of(&new, &classes, 2, "").shown, "a new entry");
    }

    #[test]
    fn a_balloon_is_a_notification() {
        let mut app = App {
            name: "Mail".into(),
            ..App::default()
        };
        let (name, id, icon, summary, body, actions, hints, timeout) =
            notify_args(&app, true, "/run/icon.png", "3 new", "Hello, tray", 3000);
        assert_eq!((name, id, icon), ("Mail", 0, "/run/icon.png"));
        assert_eq!((summary, body), ("3 new", "Hello, tray"));
        // (a click on it is told to us, and starts nothing)
        assert_eq!(actions, ["default", "Open"]);
        assert!(hints.is_empty());
        assert_eq!(timeout, 3000);
        app.entry = Some("org.example.Mail".into());
        let hints = notify_args(&app, true, "", "", "", 0).6;
        let entry = Value::from("org.example.Mail");
        assert_eq!(hints, HashMap::from([("desktop-entry", entry)]));
    }
}
