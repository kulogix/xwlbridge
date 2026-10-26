//! A private D-Bus session bus for the tests: a `dbus-daemon` run with a
//! configuration of its own that lists no service directories, so nothing is
//! ever D-Bus-activated on it. A name on it is owned only by what a test
//! serves itself, and a call to any other name fails at once
//! (`ServiceUnknown`). The stock session configuration (`--session`) reads
//! the machine's service directories: there an auto-start call such as
//! `org.gnome.ScreenSaver.GetActive` launches gnome-shell's own service (gjs)
//! wherever GNOME is installed, with the environment of whoever runs the
//! tests, and the test then depends on what that service does.

use std::io::{BufRead, BufReader, ErrorKind};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

/// The session bus's own configuration less its service directories (and
/// the includes, limits and policies of a machine's `session.conf`): the
/// stock listen address and authentication, everything allowed.
const CONFIG: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#;

/// The running bus; stopped (and its files removed) when dropped.
pub struct TestBus {
    child: Child,
    dir: PathBuf,
    /// Its D-Bus address, as `dbus-daemon --print-address` gives it.
    pub address: String,
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A new bus. `None` (said on stderr) where `dbus-daemon` is not installed;
/// one that is installed but does not come up fails the test.
pub fn bus() -> Option<TestBus> {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "xwlbridge-testbus-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("the test bus's directory");
    let config = dir.join("bus.conf");
    let log = dir.join("bus.log");
    std::fs::write(&config, CONFIG).expect("the test bus's configuration");
    let spawned = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--nopidfile", "--print-address"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&log).expect("the test bus's log"))
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            if e.kind() == ErrorKind::NotFound {
                eprintln!("no dbus-daemon: skipped");
                return None;
            }
            panic!("can't start dbus-daemon: {e}");
        }
    };
    // the daemon prints its address once it listens, and exits on an error
    // (end of file, no address)
    let mut line = String::new();
    let read = match child.stdout.take() {
        Some(out) => BufReader::new(out).read_line(&mut line).map(|_| ()),
        None => Err(ErrorKind::BrokenPipe.into()),
    };
    let address = line.trim().to_string();
    if read.is_err() || address.is_empty() {
        let _ = child.kill();
        let _ = child.wait();
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        panic!("dbus-daemon gave no address ({read:?}): {}", said.trim());
    }
    Some(TestBus {
        child,
        dir,
        address,
    })
}

#[cfg(test)]
mod tests {
    use super::bus;

    /// Nothing is activatable on the bus: an auto-start call to a name
    /// nobody owns is refused as unknown (not activated), and no owner
    /// appears.
    #[test]
    fn nothing_is_activated_on_a_test_bus() {
        let Some(bus) = bus() else { return };
        let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .method_timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).unwrap();
        let activatable = dbus.list_activatable_names().unwrap();
        assert!(
            activatable
                .iter()
                .all(|n| n.as_str() == "org.freedesktop.DBus"),
            "{activatable:?}"
        );
        let r = conn.call_method(
            Some("org.gnome.ScreenSaver"),
            "/org/gnome/ScreenSaver",
            Some("org.gnome.ScreenSaver"),
            "GetActive",
            &(),
        );
        match r {
            Err(zbus::Error::MethodError(name, _, _)) => {
                assert_eq!(name.as_str(), "org.freedesktop.DBus.Error.ServiceUnknown")
            }
            other => panic!("not refused as unknown: {other:?}"),
        }
        assert!(
            !dbus
                .name_has_owner("org.gnome.ScreenSaver".try_into().unwrap())
                .unwrap()
        );
    }
}
