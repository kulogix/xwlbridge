//! `XScreenSaverSuspend` as a GNOME idle inhibitor.
//!
//! On Xorg, a client's suspend keeps the screen saver from turning On, for
//! as long as it says so: the server keeps a count per client, one Suspend
//! (a non-zero value) adds one and one that ends it subtracts one, and the
//! client's own end drops whatever it still held. The stock engines expose
//! MIT-SCREEN-SAVER, so an X video player (mpv's `--vo=x11`, VLC, Kodi's X11
//! path) takes that path instead of D-Bus. Their requests reach the
//! -showwindows thread as facts (`wmfacts`); this maps them to what GNOME
//! understands, a global `org.freedesktop.ScreenSaver.Inhibit` on the
//! bridge's session bus, one cookie per suspending client, and releases it
//! when that client's count reaches zero or the client goes.
//!
//! The count table and the cookie map are [`Suspenders`], which a test
//! drives with a recording [`Inhibitor`]. The production one is [`Dbus`] on
//! a small worker thread (the `gnome` feature); without it the requests are
//! logged as unsupported and nothing is inhibited.

use std::collections::HashMap;
use std::sync::OnceLock;
#[cfg(feature = "gnome")]
use std::sync::mpsc;
use std::sync::mpsc::Sender;

/// What a suspend is turned into on the session bus.
pub trait Inhibitor {
    fn inhibit(&mut self, app: &str) -> Result<u32, String>;
    fn uninhibit(&mut self, cookie: u32) -> Result<(), String>;
}

#[derive(Default)]
struct Client {
    /// The client's XScreenSaverSuspend count, as the X server keeps it.
    suspends: u32,
    /// Its one inhibit cookie, once `inhibit` answered.
    cookie: Option<u32>,
}

/// XScreenSaverSuspend's per-client counts and the inhibit cookie each
/// client holds. The first suspend of a client inhibits; its last unsuspend
/// (or its death, or a lost RECORD connection, [`clear`](Self::clear))
/// releases the cookie exactly once.
pub struct Suspenders<I: Inhibitor> {
    inhibitor: I,
    clients: HashMap<u32, Client>,
}

#[cfg_attr(not(any(test, feature = "gnome")), allow(dead_code))] // the worker that calls these is the `gnome` feature's
impl<I: Inhibitor> Suspenders<I> {
    pub fn new(inhibitor: I) -> Suspenders<I> {
        Suspenders {
            inhibitor,
            clients: HashMap::new(),
        }
    }

    /// One `XScreenSaverSuspend` with a non-zero value from `client`.
    pub fn suspend(&mut self, client: u32, app: &str) {
        let c = self.clients.entry(client).or_default();
        if c.suspends == u32::MAX {
            return;
        }
        c.suspends += 1;
        if c.suspends != 1 || c.cookie.is_some() {
            return;
        }
        match self.inhibitor.inhibit(app) {
            Ok(cookie) => {
                crate::vlog!(
                    "xvfb: XScreenSaverSuspend by client {client:#x} ({app}): GNOME idle inhibitor {cookie}"
                );
                c.cookie = Some(cookie);
            }
            Err(e) => crate::warning!(
                "xvfb: can't inhibit GNOME's idle screen saver for X client {client:#x} ({app}): {e}"
            ),
        }
    }

    /// One `XScreenSaverSuspend` with a zero value from `client`: the end of
    /// one of its suspends. One more than it made changes nothing, as in the
    /// X server.
    pub fn unsuspend(&mut self, client: u32) {
        let Some(c) = self.clients.get_mut(&client) else {
            return;
        };
        if c.suspends == 0 {
            return;
        }
        c.suspends -= 1;
        if c.suspends == 0 {
            self.release(client);
        }
    }

    /// The client is gone (`wmfacts`' ClientGone): its suspends go with it.
    pub fn gone(&mut self, client: u32) {
        self.release(client);
    }

    /// RECORD stopped: what clients asked before is unknown, so no inhibitor
    /// is left behind for a client whose end may never be reported.
    pub fn clear(&mut self) {
        let clients: Vec<u32> = self.clients.keys().copied().collect();
        for client in clients {
            self.release(client);
        }
    }

    fn release(&mut self, client: u32) {
        let Some(c) = self.clients.remove(&client) else {
            return;
        };
        let Some(cookie) = c.cookie else {
            return;
        };
        if let Err(e) = self.inhibitor.uninhibit(cookie) {
            crate::warning!(
                "xvfb: can't release GNOME's idle inhibitor {cookie} of X client {client:#x}: {e}"
            );
        }
    }
}

#[cfg(feature = "gnome")]
struct Dbus {
    proxy: zbus::blocking::Proxy<'static>,
}

#[cfg(feature = "gnome")]
impl Dbus {
    fn connect() -> Result<Dbus, String> {
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        let proxy = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        )
        .map_err(|e| e.to_string())?;
        Ok(Dbus { proxy })
    }
}

#[cfg(feature = "gnome")]
impl Inhibitor for Dbus {
    fn inhibit(&mut self, app: &str) -> Result<u32, String> {
        self.proxy
            .call("Inhibit", &(app, "XScreenSaverSuspend"))
            .map_err(|e| e.to_string())
    }

    fn uninhibit(&mut self, cookie: u32) -> Result<(), String> {
        self.proxy
            .call::<_, _, ()>("UnInhibit", &(cookie,))
            .map_err(|e| e.to_string())
    }
}

/// What the -showwindows thread tells the inhibit worker. Only the worker
/// thread reads it, and that is the `gnome` feature's: without it a command
/// is built, sent to no one (`worker()` is `None`) and dropped.
#[cfg_attr(not(feature = "gnome"), allow(dead_code))]
enum Command {
    Suspend { client: u32, app: String },
    Unsuspend(u32),
    Gone(u32),
    Clear,
}

static WORKER: OnceLock<Option<Sender<Command>>> = OnceLock::new();

fn worker() -> Option<&'static Sender<Command>> {
    WORKER
        .get_or_init(|| {
            #[cfg(feature = "gnome")]
            {
                let (tx, rx) = mpsc::channel();
                let spawned = std::thread::Builder::new()
                    .name("xwlbridge-idle".into())
                    .spawn(move || {
                        let mut suspenders = match Dbus::connect() {
                            Ok(bus) => Suspenders::new(bus),
                            Err(e) => {
                                crate::warning!(
                                    "xvfb: XScreenSaverSuspend: no session bus for GNOME's idle \
                                     inhibitor ({e}); X clients' suspends will not keep the screen on"
                                );
                                return;
                            }
                        };
                        while let Ok(command) = rx.recv() {
                            match command {
                                Command::Suspend { client, app } => {
                                    suspenders.suspend(client, &app)
                                }
                                Command::Unsuspend(client) => suspenders.unsuspend(client),
                                Command::Gone(client) => suspenders.gone(client),
                                Command::Clear => suspenders.clear(),
                            }
                        }
                    });
                match spawned {
                    Ok(_) => Some(tx),
                    Err(e) => {
                        crate::warning!(
                            "xvfb: XScreenSaverSuspend: can't start the idle inhibitor thread ({e})"
                        );
                        None
                    }
                }
            }
            #[cfg(not(feature = "gnome"))]
            {
                crate::warning!(
                    "xvfb: XScreenSaverSuspend is unsupported without the gnome feature: X clients' \
                     suspends will not keep GNOME's screen on"
                );
                None
            }
        })
        .as_ref()
}

fn send(command: Command) {
    if let Some(tx) = worker() {
        let _ = tx.send(command);
    }
}

/// For a command that follows some suspend: no worker is started for it
/// alone (nothing can be held when none ever suspended).
fn send_existing(command: Command) {
    if let Some(tx) = WORKER.get().and_then(Option::as_ref) {
        let _ = tx.send(command);
    }
}

/// A client suspended the X screen saver (a non-zero `XScreenSaverSuspend`).
/// `app` names it in GNOME's inhibitor list; it is asked only when this may
/// start an inhibit.
pub fn suspend(client: u32, app: impl FnOnce() -> String) {
    send(Command::Suspend { client, app: app() });
}

/// A client's `XScreenSaverSuspend` ended one of its suspends.
pub fn unsuspend(client: u32) {
    send_existing(Command::Unsuspend(client));
}

/// The client left: what it still suspended goes with it.
pub fn gone(client: u32) {
    send_existing(Command::Gone(client));
}

/// RECORD stopped, so no client's end may arrive: release everything.
pub fn clear() {
    send_existing(Command::Clear);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mock {
        next: u32,
        calls: Vec<Call>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Inhibit(String),
        UnInhibit(u32),
    }

    impl Inhibitor for Mock {
        fn inhibit(&mut self, app: &str) -> Result<u32, String> {
            self.next += 1;
            self.calls.push(Call::Inhibit(app.into()));
            Ok(self.next)
        }

        fn uninhibit(&mut self, cookie: u32) -> Result<(), String> {
            self.calls.push(Call::UnInhibit(cookie));
            Ok(())
        }
    }

    fn calls(s: &Suspenders<Mock>) -> &[Call] {
        &s.inhibitor.calls
    }

    #[test]
    fn the_first_suspend_inhibits_and_the_last_unsuspend_releases_once() {
        let mut s = Suspenders::new(Mock::default());
        s.suspend(0x40_0001, "mpv");
        s.suspend(0x40_0001, "mpv");
        assert_eq!(calls(&s), [Call::Inhibit("mpv".into())]);
        // the first unsuspend is no end: the inhibit stays
        s.unsuspend(0x40_0001);
        assert_eq!(calls(&s), [Call::Inhibit("mpv".into())]);
        // the second ends it, and its cookie is released exactly once
        s.unsuspend(0x40_0001);
        assert_eq!(calls(&s), [Call::Inhibit("mpv".into()), Call::UnInhibit(1)]);
        // one more than it made changes nothing
        s.unsuspend(0x40_0001);
        assert_eq!(calls(&s), [Call::Inhibit("mpv".into()), Call::UnInhibit(1)]);
    }

    #[test]
    fn a_client_that_dies_while_suspended_is_released_and_not_again() {
        let mut s = Suspenders::new(Mock::default());
        s.suspend(0x40_0002, "vlc");
        s.suspend(0x40_0002, "vlc");
        s.gone(0x40_0002);
        assert_eq!(calls(&s), [Call::Inhibit("vlc".into()), Call::UnInhibit(1)]);
        // its end cannot come after its ClientGone, but if it did: no second
        // UnInhibit
        s.unsuspend(0x40_0002);
        s.gone(0x40_0002);
        assert_eq!(calls(&s), [Call::Inhibit("vlc".into()), Call::UnInhibit(1)]);
    }

    #[test]
    fn each_client_holds_its_own_cookie() {
        let mut s = Suspenders::new(Mock::default());
        s.suspend(0x40_0001, "mpv");
        s.suspend(0x40_0002, "kodi");
        assert_eq!(
            calls(&s),
            [Call::Inhibit("mpv".into()), Call::Inhibit("kodi".into())]
        );
        s.unsuspend(0x40_0001);
        assert_eq!(
            calls(&s),
            [
                Call::Inhibit("mpv".into()),
                Call::Inhibit("kodi".into()),
                Call::UnInhibit(1)
            ]
        );
        s.unsuspend(0x40_0002);
        assert_eq!(
            calls(&s),
            [
                Call::Inhibit("mpv".into()),
                Call::Inhibit("kodi".into()),
                Call::UnInhibit(1),
                Call::UnInhibit(2)
            ]
        );
    }

    #[test]
    fn a_lost_record_connection_releases_every_inhibitor() {
        let mut s = Suspenders::new(Mock::default());
        s.suspend(0x40_0001, "mpv");
        s.suspend(0x40_0002, "kodi");
        s.clear();
        let got = calls(&s);
        assert_eq!(
            got[..2],
            [Call::Inhibit("mpv".into()), Call::Inhibit("kodi".into())]
        );
        // the map's order, not the clients' order: both are released once
        let mut released: Vec<u32> = got[2..]
            .iter()
            .map(|c| match c {
                Call::UnInhibit(cookie) => *cookie,
                Call::Inhibit(_) => panic!("no second inhibit"),
            })
            .collect();
        released.sort_unstable();
        assert_eq!(released, [1, 2]);
        s.clear();
        assert_eq!(calls(&s).len(), 4);
    }

    #[test]
    fn a_failed_inhibit_leaves_no_cookie_to_release() {
        struct Failing {
            attempts: u32,
        }
        impl Inhibitor for Failing {
            fn inhibit(&mut self, _app: &str) -> Result<u32, String> {
                self.attempts += 1;
                Err("no session bus".into())
            }
            fn uninhibit(&mut self, _cookie: u32) -> Result<(), String> {
                panic!("nothing was inhibited");
            }
        }
        let mut s = Suspenders::new(Failing { attempts: 0 });
        s.suspend(0x40_0001, "mpv");
        s.suspend(0x40_0001, "mpv");
        // the first suspend is the one that tried to inhibit (the second is
        // nested and makes no second call), and its failure left no cookie
        assert_eq!(s.inhibitor.attempts, 1);
        s.unsuspend(0x40_0001);
        s.unsuspend(0x40_0001);
        s.gone(0x40_0001);
    }
}
