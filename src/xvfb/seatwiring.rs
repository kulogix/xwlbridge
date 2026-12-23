//! -engine xwayland with -showwindows: the wlhost seat's devices
//! (`xwayland-pointer:N` and its siblings) on the reverse master, and the
//! agent's echo guard for them.
//!
//! GNOME's own Xwayland leaves those devices on the virtual core pointer,
//! which is the user's pointer. Here the core pointer is the agent's (it
//! grabs it, and forwards what XTest clients inject on it to the desktop),
//! and a client with a shown window has the reverse master as its
//! ClientPointer. So the seat's devices, which carry the desktop's own input
//! to this display, go on the reverse master pointer (XIChangeHierarchy
//! AttachSlave), and are put back there on every hierarchy change: Xwayland
//! makes them on the core pointer, and when it re-enables one (a capability
//! change, on 24.1) the X server's EnableDevice puts it back on the core
//! pointer with no XISlaveAttached, only XIDeviceEnabled (dix/devices.c).
//!
//! The seat is made before Xwayland starts (`xvfb::start`), and its input is
//! held in wlhost until the reverse thread has wired every enabled device of
//! it (`wlhost::Seat::set_wired`). Nothing routes pointer input through the
//! seat yet (that is the input router), so nothing is held now. The agent
//! drops the seat's raw events (`agent_drops`) whatever their master: one
//! from a device still on the core pointer would otherwise reach the
//! desktop again.

use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::Window;

use super::AnyError;

type RustConnection = x11rb::rust_connection::RustConnection;

/// The device names Xwayland gives a seat's devices (`add_device`,
/// xwayland-input.c): `<driver>:<the wl_seat global's registry name>`.
pub(super) const DRIVERS: [&str; 8] = [
    "xwayland-pointer",
    "xwayland-relative-pointer",
    "xwayland-pointer-gestures",
    "xwayland-touch",
    "xwayland-tablet stylus",
    "xwayland-tablet eraser",
    "xwayland-tablet cursor",
    "xwayland-tablet-pad",
];

/// Whether `name` is Xwayland's name for a seat device of the seat whose
/// `wl_seat` global is registry name `n`, made by `driver` (one of
/// [`DRIVERS`]): the driver, a colon, and exactly `n`.
fn seat_device(driver: &str, name: &[u8], n: u32) -> bool {
    let suffix = format!(":{n}");
    name.len() == driver.len() + suffix.len()
        && name.starts_with(driver.as_bytes())
        && &name[driver.len()..] == suffix.as_bytes()
}

/// The engine's slave devices of the seat: the devices of [`DRIVERS`] whose
/// name ends in `:n`, where `n` is the registry name `Seat::create_seat`
/// returned (0: no seat, so none), attached or floating (a client can float
/// one; it is put back). Keys stay on XTest, so no `xwayland-keyboard:n` is
/// one.
pub(super) fn seat_slaves(infos: &[xinput::XIDeviceInfo], n: u32) -> Vec<u16> {
    if n == 0 {
        return Vec::new();
    }
    infos
        .iter()
        .filter(|d| {
            d.type_ == xinput::DeviceType::SLAVE_POINTER
                || d.type_ == xinput::DeviceType::FLOATING_SLAVE
        })
        .filter(|d| DRIVERS.iter().any(|driver| seat_device(driver, &d.name, n)))
        .map(|d| d.deviceid)
        .collect()
}

/// Whether the agent must drop a raw event from `sourceid` because the seat
/// feeds that device: the desktop's own input on a shown window, never the
/// desktop's again. The seat's other devices (a keyboard, were there one) are
/// never dropped, and neither is any XTest device (injected input).
pub(super) fn agent_drops(sourceid: u16, seat_devices: &[u16]) -> bool {
    seat_devices.contains(&sourceid)
}

/// The seat's slave devices on `conn`'s server now (see [`seat_slaves`]).
pub(super) fn query_slaves(conn: &RustConnection, n: u32) -> Result<Vec<u16>, AnyError> {
    let infos = conn
        .xinput_xi_query_device(xinput::Device::ALL)?
        .reply()?
        .infos;
    Ok(seat_slaves(&infos, n))
}

/// Selects XI_HierarchyChanged on `root` for `conn` (allowed for
/// XIAllDevices only, Xi/xiselectev.c), which [`on_hierarchy`] answers.
pub(super) fn select_hierarchy(conn: &RustConnection, root: Window) -> Result<(), AnyError> {
    conn.xinput_xi_select_events(
        root,
        &[xinput::EventMask {
            deviceid: xinput::Device::ALL.into(),
            mask: vec![xinput::XIEventMask::HIERARCHY],
        }],
    )?
    .check()?;
    Ok(())
}

/// XIAttachSlave's length in 4-byte units: the 4-byte change header and the
/// device and master ids (XI2proto.h `xXIAttachSlaveInfo`, "length 2"; the
/// X server refuses any other with BadLength).
const ATTACH_SLAVE_LEN: u16 = 2;

/// Puts every slave device of the seat `n` (see [`seat_slaves`]) that is
/// not on `master` there, one XIChangeHierarchy each (a failed change ends
/// the X server's loop for the rest of its request), and returns how many of
/// the seat's enabled devices are still not on `master` afterwards (none:
/// wired; `u32::MAX`: the devices could not be listed). A device that went
/// between the query and its attach (BadDevice) is logged and skipped.
pub(super) fn wire(conn: &RustConnection, n: u32, master: u16) -> u32 {
    let list = |conn: &RustConnection| -> Result<Vec<xinput::XIDeviceInfo>, AnyError> {
        let infos = conn
            .xinput_xi_query_device(xinput::Device::ALL)?
            .reply()?
            .infos;
        let ids = seat_slaves(&infos, n);
        Ok(infos
            .into_iter()
            .filter(|d| ids.contains(&d.deviceid))
            .collect())
    };
    let devices = match list(conn) {
        Ok(d) => d,
        Err(e) => {
            crate::vlog!("xwayland: can't list the seat's devices: {e}");
            return u32::MAX;
        }
    };
    let mut attached = 0;
    for d in devices.iter().filter(|d| d.attachment != master) {
        let change = xinput::HierarchyChange {
            len: ATTACH_SLAVE_LEN,
            data: xinput::HierarchyChangeData::AttachSlave(
                xinput::HierarchyChangeDataAttachSlave {
                    deviceid: d.deviceid,
                    master,
                },
            ),
        };
        let done = conn
            .xinput_xi_change_hierarchy(&[change])
            .map_err(AnyError::from)
            .and_then(|c| c.check().map_err(AnyError::from));
        match done {
            Ok(()) => attached += 1,
            Err(e) => crate::vlog!(
                "xwayland: can't attach {} ({}) to the reverse master {master}: {e}",
                String::from_utf8_lossy(&d.name),
                d.deviceid
            ),
        }
    }
    // (listed again only when something moved: one round trip less on
    // the reverse thread for each hierarchy event that needs nothing)
    let devices = if attached == 0 {
        devices
    } else {
        match list(conn) {
            Ok(d) => d,
            Err(e) => {
                crate::vlog!("xwayland: can't list the seat's devices: {e}");
                return u32::MAX;
            }
        }
    };
    let missing = devices
        .iter()
        .filter(|d| d.enabled && d.attachment != master)
        .count() as u32;
    if attached > 0 || missing > 0 {
        let listing: Vec<String> = devices
            .iter()
            .map(|d| {
                format!(
                    "{} ({}{}) on {}",
                    String::from_utf8_lossy(&d.name),
                    d.deviceid,
                    if d.enabled { "" } else { ", disabled" },
                    d.attachment
                )
            })
            .collect();
        crate::vlog!(
            "xwayland: the seat's devices: {} (reverse master {master}; {missing} enabled one(s) not on it)",
            listing.join(", ")
        );
    }
    missing
}

/// What the reverse thread does on every XI_HierarchyChanged (whatever its
/// `flags`: a re-enabled device is back on the core pointer with only
/// XIDeviceEnabled): wires the seat's devices again ([`wire`]).
pub(super) fn on_hierarchy(
    conn: &RustConnection,
    n: u32,
    master: u16,
    flags: xinput::HierarchyMask,
) -> u32 {
    let missing = wire(conn, n, master);
    if missing != 0 {
        crate::vlog!(
            "xwayland: after a hierarchy change ({flags:?}) {missing} seat device(s) are not on the reverse master"
        );
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xinput::{DeviceClass, DeviceType, HierarchyMask, XIDeviceInfo};

    /// A device as XIQueryDevice lists it (only the fields the wiring reads).
    fn dev(id: u16, name: &str, type_: DeviceType, attachment: u16) -> XIDeviceInfo {
        XIDeviceInfo {
            deviceid: id,
            type_,
            attachment,
            enabled: true,
            name: name.as_bytes().to_vec(),
            classes: Vec::<DeviceClass>::new(),
        }
    }

    /// The R list of GNOME 50.1's Xwayland (audit section 2.1) with its seat
    /// at registry name 16, another Xwayland's devices of its own seat (name
    /// 7) in the same server, and names that only look like seat devices.
    fn r_list() -> Vec<XIDeviceInfo> {
        vec![
            dev(2, "Virtual core pointer", DeviceType::MASTER_POINTER, 3),
            dev(3, "Virtual core keyboard", DeviceType::MASTER_KEYBOARD, 2),
            dev(
                4,
                "Virtual core XTEST pointer",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(
                5,
                "Virtual core XTEST keyboard",
                DeviceType::SLAVE_KEYBOARD,
                3,
            ),
            dev(6, "xwayland-pointer:16", DeviceType::SLAVE_POINTER, 2),
            dev(
                7,
                "xwayland-relative-pointer:16",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(
                8,
                "xwayland-pointer-gestures:16",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(9, "xwayland-touch:16", DeviceType::SLAVE_POINTER, 2),
            dev(
                10,
                "xwayland-tablet stylus:16",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(
                11,
                "xwayland-tablet eraser:16",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(
                12,
                "xwayland-tablet cursor:16",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(13, "xwayland-tablet-pad:16", DeviceType::SLAVE_POINTER, 2),
            dev(14, "xwayland-keyboard:16", DeviceType::SLAVE_KEYBOARD, 3),
            // another Xwayland's
            dev(15, "xwayland-pointer:7", DeviceType::SLAVE_POINTER, 2),
            dev(
                16,
                "xwayland-relative-pointer:7",
                DeviceType::SLAVE_POINTER,
                2,
            ),
            dev(17, "xwayland-tablet stylus:7", DeviceType::SLAVE_POINTER, 2),
            // and names that are not this seat's devices
            dev(18, "xwayland-pointer", DeviceType::SLAVE_POINTER, 2),
            dev(19, "xwayland-pointer:6", DeviceType::SLAVE_POINTER, 2),
            dev(20, "xwayland-pointer:168", DeviceType::SLAVE_POINTER, 2),
            dev(21, "xwayland-pointer:16x", DeviceType::SLAVE_POINTER, 2),
            dev(22, "xwayland-pointer :16", DeviceType::SLAVE_POINTER, 2),
            dev(23, "Xwayland-pointer:16", DeviceType::SLAVE_POINTER, 2),
            // a seat device a client floated (it must be put back)
            dev(24, "xwayland-pointer:16", DeviceType::FLOATING_SLAVE, 0),
            // a keyboard of that name is never one
            dev(25, "xwayland-pointer:16", DeviceType::SLAVE_KEYBOARD, 3),
        ]
    }

    #[test]
    fn seat_slaves_are_the_slaves_of_that_seat() {
        assert_eq!(
            seat_slaves(&r_list(), 16),
            vec![6, 7, 8, 9, 10, 11, 12, 13, 24],
            "the seat's four pointer devices, its four tablet ones and the floated one"
        );
        // another Xwayland's devices are not this seat's: a foreign
        // xwayland-pointer:7 must not match, nor a prefix of 16 nor 16 inside
        // a longer number
        assert!(!seat_slaves(&r_list(), 16).contains(&15));
        assert_eq!(seat_slaves(&r_list(), 7), vec![15, 16, 17]);
        let foreign = [dev(15, "xwayland-pointer:7", DeviceType::SLAVE_POINTER, 2)];
        assert!(seat_slaves(&foreign, 16).is_empty());
        assert_eq!(seat_slaves(&foreign, 7), vec![15]);
        // keys stay on XTest; no seat, no device
        assert!(!seat_slaves(&r_list(), 16).contains(&14));
        assert!(seat_slaves(&r_list(), 0).is_empty());
        assert!(seat_slaves(&[], 16).is_empty());
    }

    #[test]
    fn agent_drops_the_seats_devices_only() {
        let seat = seat_slaves(&r_list(), 16);
        // a seat slave on the core pointer (before Xwayland's or our attach),
        // on the reverse master, and on another master: all dropped
        for id in &seat {
            assert!(agent_drops(*id, &seat), "seat device {id}");
        }
        // XTest slaves are injected input: attributed as always
        for id in [4u16, 5] {
            assert!(!agent_drops(id, &seat), "XTest device {id}");
        }
        // another Xwayland's seat devices are not dropped ...
        for id in [15u16, 16, 17] {
            assert!(!agent_drops(id, &seat), "another Xwayland's {id}");
        }
        // ... nor a master, a device that is no seat's, or any without a seat
        for id in [2u16, 3, 6, 0] {
            assert!(!agent_drops(id, &[]), "no seat: {id}");
            if !seat.contains(&id) {
                assert!(!agent_drops(id, &[6]), "only 6 is the seat's: {id}");
            }
        }
        // the touch and tablet devices too
        for id in [9u16, 10, 13] {
            assert!(agent_drops(id, &seat));
        }
    }

    // ---- with a real Xwayland on wlhost's seat ----

    use crate::xvfb::tests::TestXvfb;
    use crate::xvfb::wlhost;
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;

    /// Whether an Xwayland is on PATH: the real-Xwayland tests are skipped
    /// where none is (bare CI), as wlhost's test (f) is; an installed one
    /// must start.
    fn xwayland_installed() -> bool {
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("Xwayland").is_file()))
    }

    fn query(conn: &RustConnection) -> Vec<XIDeviceInfo> {
        conn.xinput_xi_query_device(xinput::Device::ALL)
            .unwrap()
            .reply()
            .unwrap()
            .infos
    }

    fn name(d: &XIDeviceInfo) -> String {
        String::from_utf8_lossy(&d.name).into_owned()
    }

    fn named<'a>(infos: &'a [XIDeviceInfo], wanted: &str) -> Option<&'a XIDeviceInfo> {
        infos.iter().find(|d| name(d) == wanted)
    }

    fn kind(c: &DeviceClass) -> String {
        match &c.data {
            xinput::DeviceClassData::Key(_) => "key".to_string(),
            xinput::DeviceClassData::Button(_) => "button".to_string(),
            xinput::DeviceClassData::Valuator(_) => "valuator".to_string(),
            xinput::DeviceClassData::Scroll(_) => "scroll".to_string(),
            xinput::DeviceClassData::Touch(t) => {
                format!("touch(mode {:?}, {} touches)", t.mode, t.num_touches)
            }
            xinput::DeviceClassData::Gesture(g) => format!("gesture({} touches)", g.num_touches),
            other => format!("{other:?}"),
        }
    }

    /// Prints the pointer masters and the seat's devices, with their
    /// attachment and classes (for the report).
    fn print_devices(when: &str, infos: &[XIDeviceInfo], n: u32) {
        println!("-- {when}:");
        let seat = seat_slaves(infos, n);
        for d in infos
            .iter()
            .filter(|d| seat.contains(&d.deviceid) || d.type_ == DeviceType::MASTER_POINTER)
        {
            let classes: Vec<String> = d.classes.iter().map(kind).collect();
            println!(
                "   {} (id {}, {:?}, attachment {}, {}): {classes:?}",
                name(d),
                d.deviceid,
                d.type_,
                d.attachment,
                if d.enabled { "enabled" } else { "disabled" }
            );
        }
    }

    /// The devices of `wanted` that are not listed, or not enabled on `master`.
    fn off_master(infos: &[XIDeviceInfo], wanted: &[String], master: u16) -> Vec<String> {
        wanted
            .iter()
            .filter(|w| !named(infos, w).is_some_and(|d| d.enabled && d.attachment == master))
            .cloned()
            .collect()
    }

    /// Lists the devices until every one of `wanted` is there and enabled
    /// (`limit` at most): Xwayland makes them once it has the wl_seat's
    /// capabilities.
    fn wait_listed(conn: &RustConnection, wanted: &[String], limit: Duration) -> Vec<XIDeviceInfo> {
        let start = Instant::now();
        loop {
            let infos = query(conn);
            let all = wanted
                .iter()
                .all(|w| named(&infos, w).is_some_and(|d| d.enabled));
            if all || start.elapsed() > limit {
                return infos;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until Xwayland has read the enter of `seat`'s pointer, once its
    /// devices are listed. It makes them as it asks for the wl_pointer, and
    /// the compositor answers that with the enter: an X client may see the
    /// devices, and move the pointer, before the enter is there. Until it is,
    /// no window is found under the pointer, and it puts the pointer back
    /// where the seat entered. (The bridge has no such gap: its input is on
    /// the seat, behind the enter.) The first pong comes after the request
    /// for the wl_pointer, so the enter is out by then; the second after
    /// Xwayland read it.
    fn enter_read(seat: &wlhost::Seat) {
        // (a held seat answers no barrier; this one holds no input yet)
        seat.set_wired(true);
        for _ in 0..2 {
            assert!(seat.barrier(Duration::from_secs(10)), "Xwayland answers");
        }
        seat.set_wired(false);
    }

    /// The hierarchy events on `conn` so far, answered as the reverse
    /// thread answers them (`State::rewire`: [`on_hierarchy`], then the seat
    /// told whether all its devices are wired); each device's flags go in
    /// `seen`, with how long the answer took.
    fn pump(
        conn: &RustConnection,
        n: u32,
        master: u16,
        seat: &wlhost::Seat,
        seen: &mut Vec<(u16, HierarchyMask)>,
    ) {
        while let Some(ev) = conn.poll_for_event().unwrap() {
            if let Event::XinputHierarchy(e) = ev {
                seen.extend(
                    e.infos
                        .iter()
                        .filter(|i| u32::from(i.flags) != 0)
                        .map(|i| (i.deviceid, i.flags)),
                );
                let t0 = Instant::now();
                let missing = on_hierarchy(conn, n, master, e.flags);
                seat.set_wired(missing == 0);
                println!(
                    "   hierarchy {:?}: answered in {:?}, {missing} seat device(s) off the reverse master",
                    e.flags,
                    t0.elapsed()
                );
            }
        }
    }

    /// [`pump`]s until `done(seen)` or `limit`: whether it was done.
    fn pump_until(
        conn: &RustConnection,
        n: u32,
        master: u16,
        seat: &wlhost::Seat,
        seen: &mut Vec<(u16, HierarchyMask)>,
        limit: Duration,
        mut done: impl FnMut(&[(u16, HierarchyMask)]) -> bool,
    ) -> bool {
        let start = Instant::now();
        loop {
            pump(conn, n, master, seat, seen);
            if done(seen) {
                return true;
            }
            if start.elapsed() > limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The flags seen, by device name where it is still listed.
    fn flags_seen(infos: &[XIDeviceInfo], seen: &[(u16, HierarchyMask)]) -> Vec<String> {
        seen.iter()
            .map(|(id, f)| {
                let who = infos
                    .iter()
                    .find(|d| d.deviceid == *id)
                    .map_or_else(|| format!("device {id}"), name);
                format!("{who}: {f:?}")
            })
            .collect()
    }

    /// Item 2 and item 18 T1, with a REAL Xwayland on wlhost's seat
    /// (pointer only, made before Xwayland starts, as -showwindows makes
    /// it): every xwayland-*:N device goes on the reverse master pointer,
    /// and is back there within 100 ms of Xwayland's change in two real
    /// hotplugs through the compositor: capabilities 1 -> 0 -> 1 (Xwayland
    /// 24.1 disables and re-enables the three pointer devices, and the X
    /// server's EnableDevice puts them back on the core pointer with only
    /// XIDeviceEnabled) and 1 -> 1|4 (a new xwayland-touch:N, made on the
    /// core pointer). The clock starts only once the hierarchy events show
    /// Xwayland's change, so the check cannot pass before it.
    #[test]
    fn real_xwayland_seat_devices_stay_on_the_reverse_master() {
        if !xwayland_installed() {
            eprintln!("skipped Xwayland: not installed here");
            return;
        }
        let (x, n) = TestXvfb::start_xwayland_with_seat(1).expect("an installed Xwayland starts");
        let seat = x.seat().expect("the test Xwayland's seat");
        assert_eq!(seat.name(), Some(n), "Seat::name is the wl_seat's");
        let conn = x.connect();
        // gesture classes are listed only to a client of XI 2.4 or later
        conn.xinput_xi_query_version(2, 4).unwrap().reply().unwrap();
        let master = crate::xvfb::reverse::create_master(&conn)
            .expect("the reverse master")
            .pointer;
        let root = conn.setup().roots[0].root;
        select_hierarchy(&conn, root).expect("XI_HierarchyChanged selected");
        let pointers: Vec<String> = [
            "xwayland-pointer",
            "xwayland-relative-pointer",
            "xwayland-pointer-gestures",
        ]
        .iter()
        .map(|d| format!("{d}:{n}"))
        .collect();
        let before = wait_listed(&conn, &pointers, Duration::from_secs(10));
        println!("reverse master pointer {master}, wl_seat {n}");
        print_devices("before wiring", &before, n);
        for p in &pointers {
            let d = named(&before, p).unwrap_or_else(|| panic!("{p} is listed"));
            assert!(d.enabled && d.attachment != master, "{p} starts elsewhere");
        }
        assert_eq!(wire(&conn, n, master), 0, "every seat device wired");
        let wired = query(&conn);
        print_devices("wired", &wired, n);
        assert_eq!(off_master(&wired, &pointers, master), Vec::<String>::new());
        let mut seen = Vec::new();
        // the attaches' own events
        pump(&conn, n, master, &seat, &mut seen);
        seen.clear();

        // hotplug (1): capabilities 1 -> 0 -> 1
        let ids: Vec<u16> = pointers
            .iter()
            .map(|p| named(&wired, p).unwrap().deviceid)
            .collect();
        seat.set_caps(0);
        let gone = pump_until(
            &conn,
            n,
            master,
            &seat,
            &mut seen,
            Duration::from_secs(5),
            |seen| {
                ids.iter().all(|id| {
                    seen.iter().any(|(d, f)| {
                        d == id
                            && f.intersects(
                                HierarchyMask::DEVICE_DISABLED | HierarchyMask::SLAVE_REMOVED,
                            )
                    })
                })
            },
        );
        assert!(
            gone,
            "Xwayland disabled the seat's pointer devices (capabilities 0): seen {:?} (is XI_HierarchyChanged selected?)",
            flags_seen(&query(&conn), &seen)
        );
        let disabled = seen.len();
        seat.set_caps(1);
        let back = pump_until(
            &conn,
            n,
            master,
            &seat,
            &mut seen,
            Duration::from_secs(5),
            |seen| {
                let infos = query(&conn);
                pointers.iter().all(|p| {
                    named(&infos, p).is_some_and(|d| {
                        d.enabled
                            && seen[disabled..].iter().any(|(id, f)| {
                                *id == d.deviceid && f.contains(HierarchyMask::DEVICE_ENABLED)
                            })
                    })
                })
            },
        );
        assert!(
            back,
            "Xwayland re-enabled the seat's pointer devices (capabilities 1): seen {:?}",
            flags_seen(&query(&conn), &seen)
        );
        let t0 = Instant::now();
        let rewired = pump_until(
            &conn,
            n,
            master,
            &seat,
            &mut seen,
            Duration::from_millis(100),
            |_| off_master(&query(&conn), &pointers, master).is_empty(),
        );
        let took = t0.elapsed();
        let after1 = query(&conn);
        println!(
            "hotplug 1 flags (R-measured): {:?}",
            flags_seen(&after1, &seen)
        );
        print_devices("after hotplug 1 (capabilities 1 -> 0 -> 1)", &after1, n);
        assert!(
            rewired,
            "within 100 ms of Xwayland's re-enable the pointer devices are on the reverse master \
             again: {:?} are not",
            off_master(&after1, &pointers, master)
        );
        println!("   on the reverse master {took:?} after the last re-enable was seen");

        // hotplug (2): capabilities 1 -> 1|4, a new xwayland-touch:N
        seen.clear();
        let touch = format!("xwayland-touch:{n}");
        seat.set_caps(1 | 4);
        let added = pump_until(
            &conn,
            n,
            master,
            &seat,
            &mut seen,
            Duration::from_secs(5),
            |seen| {
                let infos = query(&conn);
                named(&infos, &touch).is_some_and(|d| {
                    d.enabled
                        && seen.iter().any(|(id, f)| {
                            *id == d.deviceid && f.contains(HierarchyMask::DEVICE_ENABLED)
                        })
                })
            },
        );
        assert!(
            added,
            "Xwayland made {touch} (capabilities 5): seen {:?}",
            flags_seen(&query(&conn), &seen)
        );
        let all: Vec<String> = pointers.iter().cloned().chain([touch.clone()]).collect();
        let t0 = Instant::now();
        let rewired = pump_until(
            &conn,
            n,
            master,
            &seat,
            &mut seen,
            Duration::from_millis(100),
            |_| off_master(&query(&conn), &all, master).is_empty(),
        );
        let took = t0.elapsed();
        let after2 = query(&conn);
        println!(
            "hotplug 2 flags (R-measured): {:?}",
            flags_seen(&after2, &seen)
        );
        print_devices("after hotplug 2 (capabilities 1 -> 5)", &after2, n);
        assert!(
            rewired,
            "within 100 ms of Xwayland's new {touch} every seat device is on the reverse master: \
             {:?} are not",
            off_master(&after2, &all, master)
        );
        println!("   on the reverse master {took:?} after the new device was seen");
        drop(x);
    }

    /// Raw button releases the agent was fed: from the seat's devices, and
    /// of button 1 from an XTest device.
    #[derive(Default, Debug)]
    struct Releases {
        seat: u32,
        xtest_button1: u32,
    }

    /// Feeds the agent the events on its connection, as its loop does (each
    /// pass of events, then the pointer's position if it is to go), until
    /// `limit`, or until `enough` raw button releases came from `seat`
    /// devices and nothing came for 300 ms.
    fn feed(
        agent: &mut super::super::Agent,
        seat: &[u16],
        enough: u32,
        limit: Duration,
    ) -> Releases {
        let start = Instant::now();
        let mut r = Releases::default();
        let mut last = Instant::now();
        loop {
            while let Some(ev) = agent.conn.poll_for_event().unwrap() {
                if let Event::XinputRawButtonRelease(e) = &ev {
                    if seat.contains(&e.sourceid) {
                        r.seat += 1;
                    } else if e.detail == 1 && agent.target.xtest_devices.contains(&e.sourceid) {
                        r.xtest_button1 += 1;
                    }
                }
                agent.handle(ev);
                last = Instant::now();
            }
            // what the agent's loop does after each pass of events
            agent.flush_motion();
            agent.conn.flush().unwrap();
            if (r.seat >= enough && last.elapsed() > Duration::from_millis(300))
                || start.elapsed() > limit
            {
                return r;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Feeds the agent until the recorder has `line` (5 s at most); what
    /// it recorded.
    fn feed_until(
        agent: &mut super::super::Agent,
        log: &crate::bridge::input::recorder::Log,
        line: &str,
    ) -> Vec<String> {
        let start = Instant::now();
        let mut got = Vec::new();
        while !got.iter().any(|l| l == line) && start.elapsed() < Duration::from_secs(5) {
            feed(agent, &[], 0, Duration::from_millis(50));
            got.extend(log.take());
        }
        got
    }

    /// Through wlhost's seat: 1000 wheel frames as mutter sends them (each
    /// one notch, which Xwayland makes a smooth scroll and the X server an
    /// emulated button 5 press and release, raw events from the seat's
    /// device), and a motion.
    fn scroll_and_move(seat: &wlhost::Seat) {
        for t in 0..1000 {
            seat.axis_source(0);
            seat.axis_value120(0, 120);
            seat.axis(t, 0, 15.0);
            seat.frame();
        }
        seat.motion(1000, 300.0, 200.0);
        seat.frame();
        assert!(seat.sync(), "the compositor runs");
    }

    /// A click of BTN_LEFT (X button 1) through wlhost's seat.
    fn click(seat: &wlhost::Seat) {
        seat.button(2000, 0x110, true);
        seat.frame();
        seat.button(2001, 0x110, false);
        seat.frame();
        assert!(seat.sync(), "the compositor runs");
    }

    /// An X client of another process (one of this process would be the
    /// bridge's own, whose input stays here) that presses and releases
    /// button 1 through XTest when told to.
    struct XtestHolder {
        child: std::process::Child,
        tell: std::process::ChildStdin,
        said: std::io::BufReader<std::process::ChildStdout>,
    }

    impl XtestHolder {
        /// None where there is no python3.
        fn start(display: &str) -> Option<XtestHolder> {
            let child = std::process::Command::new("python3")
                .args(["-c", XTEST_HOLDER, display.trim_start_matches(':')])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn();
            let mut child = match child {
                Ok(c) => c,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => panic!("python3: {e}"),
            };
            let tell = child.stdin.take().unwrap();
            let said = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut h = XtestHolder { child, tell, said };
            assert_eq!(h.read(), "ready", "the XTest client");
            Some(h)
        }

        fn read(&mut self) -> String {
            use std::io::BufRead as _;
            let mut line = String::new();
            self.said.read_line(&mut line).unwrap();
            line.trim().to_string()
        }

        /// Sends `what` ("press" or "release") and waits until the X server
        /// has handled it.
        fn button1(&mut self, what: &str) {
            use std::io::Write as _;
            writeln!(self.tell, "{what}").unwrap();
            let done = if what == "press" {
                "pressed"
            } else {
                "released"
            };
            assert_eq!(self.read(), done, "the XTest client");
        }
    }

    impl Drop for XtestHolder {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Item 18 T7 (the echo test), agent level, with a REAL Xwayland on
    /// wlhost's seat: the desktop's own input, coming back through the
    /// seat's devices, does not reach the desktop. An X client (another
    /// process) holds button 1 through XTest (forwarded: b272+).
    ///
    /// Before the devices are wired (on the core pointer: the window the
    /// agent's guard is for), the seat's enter (which Xwayland makes a warp:
    /// a core motion with no raw event), 1000 seat wheel frames and a motion
    /// forward nothing (no scroll notch, no motion, no release) and do not
    /// count as X clients' input (a departed client's lingering holds are
    /// timed from that). A seat click there: its release is dropped too, but the X
    /// server itself (XKB's ProcessPointerEvent, measured on Xwayland
    /// 24.1.10) then releases the core pointer's XTest device's button 1,
    /// which ends the X client's hold in the X server; the agent forwards
    /// that release as it forwards every XTest one, which keeps the desktop
    /// as the X server is (that release is the server's, not the seat's).
    ///
    /// After wiring (on the reverse master, whose own XTest device XKB then
    /// looks at), with the X client holding button 1 again, the same wheel
    /// frames, motion and click forward nothing at all: the hold stays.
    /// The X client's own release still goes through.
    #[test]
    fn real_xwayland_seat_input_never_echoes_to_the_desktop() {
        use crate::bridge::input::recorder;
        if !xwayland_installed() {
            eprintln!("skipped Xwayland: not installed here");
            return;
        }
        let _turn = super::super::AGENT_BASE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (x, n) = TestXvfb::start_xwayland_with_seat(1).expect("an installed Xwayland starts");
        let seat = x.seat().expect("the test Xwayland's seat");
        let client = x.connect();
        client
            .xinput_xi_query_version(2, 2)
            .unwrap()
            .reply()
            .unwrap();
        let pointers: Vec<String> = [
            "xwayland-pointer",
            "xwayland-relative-pointer",
            "xwayland-pointer-gestures",
        ]
        .iter()
        .map(|d| format!("{d}:{n}"))
        .collect();
        let listed = wait_listed(&client, &pointers, Duration::from_secs(10));
        assert_eq!(
            off_master(&listed, &pointers, 2),
            Vec::<String>::new(),
            "the seat's devices start on the core pointer"
        );
        let Some(mut holder) = XtestHolder::start(&x.display) else {
            eprintln!("skipped: no python3 here for the XTest client");
            return;
        };
        let server = crate::bridge::Server::for_test(&["-engine", "xwayland", "-showwindows"]);
        let log = recorder::install(&server.input);
        let display: u32 = x.display.trim_start_matches(':').parse().unwrap();
        // the test X server has no -auth: any cookie is let in
        let auth = super::super::Auth {
            cookie: [0; 16],
            file: std::path::PathBuf::from("/nonexistent/Xauthority"),
        };
        let mut agent = super::super::Agent::new(server.clone(), display, auth)
            .unwrap_or_else(|e| panic!("Agent::new on the test Xwayland: {e}"));
        // (the engine's seat is not this test's: named here, as Agent::new
        // names it from engine_seat())
        agent.target.seat_name = Some(n);
        agent.refresh_seat_devices();
        let ids = seat_slaves(&listed, n);
        assert_eq!(agent.target.seat_devices, ids, "the agent's seat devices");
        assert_eq!(ids.len(), 3, "{pointers:?}");
        let reverse = agent
            .reverse
            .clone()
            .expect("-showwindows: the reverse master");
        feed(&mut agent, &ids, 0, Duration::from_millis(500));
        log.take();

        // the X client presses button 1 through XTest and holds it
        holder.button1("press");
        let held = feed_until(&mut agent, &log, "b272+");
        println!("the X client's XTest press: {held:?}");
        assert!(
            held.iter().any(|l| l == "b272+"),
            "the agent forwards an X client's XTest press of button 1: {held:?}"
        );

        // before wiring: wheel frames and a motion
        let input_ms = recorder::last_input_ms(&server.input);
        seat.enter(320.0, 240.0);
        seat.frame();
        scroll_and_move(&seat);
        let r = feed(&mut agent, &ids, 900, Duration::from_secs(10));
        let dropped = agent.target.seat_releases_dropped;
        let forwarded = log.take();
        println!(
            "before wiring, scroll: {r:?} raw releases, {dropped} seat releases dropped, forwarded {} entries: {:?}",
            forwarded.len(),
            &forwarded[..forwarded.len().min(8)]
        );
        assert!(r.seat >= 900, "the seat's scroll reached the agent: {r:?}");
        assert_eq!(
            forwarded,
            Vec::<String>::new(),
            "nothing of the seat's is forwarded"
        );
        let now_ms = recorder::last_input_ms(&server.input);
        assert!(
            dropped >= 900 && now_ms == input_ms,
            "the seat's releases are dropped ({dropped} of {}) and are not X clients' input \
             (last X client input at {input_ms} ms, now {now_ms} ms)",
            r.seat
        );

        // before wiring: a seat click
        click(&seat);
        let r = feed(&mut agent, &ids, 1, Duration::from_secs(5));
        let forwarded = log.take();
        println!(
            "before wiring, click: {r:?} raw releases, forwarded {forwarded:?} (the XTest release is XKB's)"
        );
        assert_eq!(r.seat, 1, "the seat's release reached the agent");
        assert_eq!(
            agent.target.seat_releases_dropped,
            dropped + 1,
            "the seat's release was dropped"
        );
        assert_eq!(
            r.xtest_button1, 1,
            "the X server released the XTest device's button 1 itself (XKB)"
        );
        assert_eq!(
            forwarded,
            ["b272-"],
            "only the X server's own XTest release is forwarded (no seat motion with it)"
        );

        // after wiring: the seat's devices are on the reverse master
        holder.button1("release");
        holder.button1("press");
        let held = feed_until(&mut agent, &log, "b272+");
        assert!(held.iter().any(|l| l == "b272+"), "held again: {held:?}");
        assert_eq!(wire(&client, n, reverse.pointer), 0, "wired");
        feed(&mut agent, &ids, 0, Duration::from_millis(300));
        let ignored = agent.reverse_ignored;
        scroll_and_move(&seat);
        click(&seat);
        let r = feed(&mut agent, &ids, 900, Duration::from_secs(10));
        let forwarded = log.take();
        println!(
            "after wiring: {r:?} raw releases, {} reverse-master events dropped, forwarded {forwarded:?}",
            agent.reverse_ignored - ignored
        );
        assert!(r.seat >= 900, "the seat's scroll reached the agent: {r:?}");
        assert_eq!(r.xtest_button1, 0, "XKB leaves the X client's hold alone");
        assert_eq!(
            forwarded,
            Vec::<String>::new(),
            "nothing of the seat's is forwarded"
        );

        // the X client's own release still goes through
        holder.button1("release");
        let up = feed_until(&mut agent, &log, "b272-");
        assert!(
            up.iter().any(|l| l == "b272-"),
            "the X client's release: {up:?}"
        );
        drop(holder);
        drop(agent);
        drop(x);
    }

    /// G6, measured on Xwayland 24.1.10: while a seat's pointer has never
    /// entered, Xwayland's XYToWindow gives the sprite of the master its
    /// devices are on the root window (sprite_check_lost_focus), so a click
    /// on that master reaches no X window: the core pointer before the
    /// wiring, the reverse master after it (run_buttons.sh xwayland got no
    /// button at all). `showwindows_seat` therefore enters the pointer on the
    /// X screen at the screen's centre, where the X server put it, so nothing
    /// moves. With the seat -showwindows makes: the pointer is still at the
    /// centre, an XTest move finds the window under it on the core pointer
    /// before the wiring and on the reverse master after it, and an XTest
    /// click on the reverse master reaches the window.
    #[test]
    fn real_xwayland_showwindows_seat_leaves_window_picking_alone() {
        use x11rb::protocol::xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, CreateWindowAux,
            EventMask, MOTION_NOTIFY_EVENT, WindowClass,
        };
        use x11rb::protocol::xtest::ConnectionExt as _;
        if !xwayland_installed() {
            eprintln!("skipped Xwayland: not installed here");
            return;
        }
        let (x, n) = TestXvfb::start_xwayland_showwindows().expect("an installed Xwayland starts");
        let c = x.connect();
        c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let pointers: Vec<String> = [
            "xwayland-pointer",
            "xwayland-relative-pointer",
            "xwayland-pointer-gestures",
        ]
        .iter()
        .map(|d| format!("{d}:{n}"))
        .collect();
        let listed = wait_listed(&c, &pointers, Duration::from_secs(10));
        assert_eq!(
            off_master(&listed, &pointers, 2),
            Vec::<String>::new(),
            "the seat's devices start on the core pointer"
        );
        enter_read(&x.seat().expect("its compositor's seat"));
        let root = c.setup().roots[0].root;
        let at = |cp: u16| {
            let q = c
                .xinput_xi_query_pointer(root, cp)
                .unwrap()
                .reply()
                .unwrap();
            ((q.root_x >> 16, q.root_y >> 16), q.child)
        };
        assert_eq!(at(2).0, (320, 240), "the enter moved nothing");
        let master = crate::xvfb::reverse::create_master(&c).unwrap().pointer;
        let w = c.generate_id().unwrap();
        c.create_window(
            0,
            w,
            root,
            100,
            100,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::BUTTON_PRESS),
        )
        .unwrap();
        c.map_window(w).unwrap();
        c.get_input_focus().unwrap().reply().unwrap();
        // an XTest move on master `cp` to (xy, xy): the window under it
        let under = |cp: u16, xy: i16| {
            c.xinput_xi_set_client_pointer(x11rb::NONE, cp)
                .unwrap()
                .check()
                .unwrap();
            c.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, xy, xy, 0)
                .unwrap();
            c.get_input_focus().unwrap().reply().unwrap();
            let (pos, child) = at(cp);
            println!("   master {cp} at {pos:?}: window {child:#x} under it (ours {w:#x})");
            child
        };
        assert_eq!(
            under(2, 150),
            w,
            "unwired: the core pointer finds the window"
        );
        assert_eq!(wire(&c, n, master), 0, "wired");
        assert_eq!(
            under(master, 170),
            w,
            "wired: the reverse master finds the window"
        );
        for type_ in [BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT] {
            c.xtest_fake_input(type_, 1, 0, root, 0, 0, 0).unwrap();
        }
        c.get_input_focus().unwrap().reply().unwrap();
        let start = Instant::now();
        let mut pressed = None;
        while pressed.is_none() && start.elapsed() < Duration::from_secs(2) {
            while let Some(ev) = c.poll_for_event().unwrap() {
                if let Event::ButtonPress(e) = ev {
                    pressed = Some(e.event);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            pressed,
            Some(w),
            "the reverse master's click reaches the window"
        );
        drop(x);
    }

    /// An X client of its own process: connects to display argv[1], says
    /// "ready", then for each "press" / "release" line on its stdin sends
    /// that XTest event for button 1, waits for the X server to have handled
    /// it, and says "pressed" / "released". The X protocol by hand (no
    /// library needed).
    const XTEST_HOLDER: &str = "\
import socket, struct, sys
s = socket.socket(socket.AF_UNIX)
s.connect('/tmp/.X11-unix/X' + sys.argv[1])
def recvn(n):
    b = b''
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c: sys.exit(1)
        b += c
    return b
s.sendall(struct.pack('<BxHHHHxx', ord('l'), 11, 0, 0, 0))
head = recvn(8)
body = recvn(struct.unpack('<H', head[6:8])[0] * 4)
vlen = struct.unpack('<H', body[16:18])[0]
off = 32 + (vlen + 3) // 4 * 4 + 8 * body[21]
root = struct.unpack('<I', body[off:off + 4])[0]
s.sendall(struct.pack('<BxHHxx', 98, 4, 5) + b'XTEST' + bytes(3))
major = recvn(32)[9]
def fake(type_):
    s.sendall(struct.pack('<BBHBBHIIIIhhIHBB', major, 2, 9, type_, 1, 0, 0, root, 0, 0, 0, 0, 0, 0, 0, 0))
    s.sendall(struct.pack('<BxH', 43, 1))
    recvn(32)
print('ready', flush=True)
for line in sys.stdin:
    what = line.strip()
    fake(4 if what == 'press' else 5)
    print('pressed' if what == 'press' else 'released', flush=True)
";
}
