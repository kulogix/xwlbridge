//! The desktop's keymap on the reverse keyboards: the layout shown windows type with.
//!
//! A client with a window is adopted onto the reverse master (at its first top-level, `adopt_at_create`), so its
//! core keyboard is that master's keyboard, and the desktop's keys reach it as XTest presses through the master's
//! XTest keyboard. Each X device has a keymap of its own. The agent's upload (`Agent::upload_keymap`: xkbcomp
//! without `-i`) reaches the core keyboard and its slaves only, so the reverse devices kept the X server's default
//! map (`us`): on a German desktop a shown window typed `y` for the Z key and Alt_R+q for AltGr+Q.
//!
//! Xwayland applies every `wl_keyboard.keymap` to its seat keyboard and to that keyboard's master
//! (`xwayland-input.c`, `keyboard_handle_keymap`), all of the keymap's layouts included. The reverse thread does
//! the same with the keymap the compositor sends its own `wl_keyboard` (at `get_keyboard` and on every change):
//! it loads it onto the reverse master keyboard and every keyboard attached to it. Which of its layouts is active
//! (the group), and the lock state, come in `wl_keyboard.modifiers` (`kbdstate`).
//!
//! How it loads: XkbGetKbdByName with the xkeyboard-config components the keymap names, which the X server
//! compiles from its own data (setxkbmap's way, one request per device and no process of ours). x11rb's
//! GetKbdByName lacks the component names (xcb-proto has no field for them), so the request is encoded here. A
//! keymap that names no components (mutter 46 wrote "(unnamed)"), names the request can't carry, or a load the
//! server refuses go to `xkbcomp -i <device>` instead, as the agent's upload does for the core keyboard.
//!
//! The core keyboard keeps the agent's map (the active layout alone, `kbdstate` tells the backend which).

use std::io::IoSlice;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::time::Instant;

use x11rb::connection::RequestConnection as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::State;
use crate::bridge::xkbdesc::component_name;
use crate::xvfb::AnyError;

/// The longest keymap the compositor may hand us (libxkbcommon's are about 60 KB; more than this is not a keymap).
const MAX_KEYMAP: u32 = 16 << 20;

/// The xkeyboard-config components a compositor keymap was built from, all of its layouts kept
/// (`pc+de+us:2+inet(evdev)`: GNOME puts every input source of a group, plus the locale's layout, into one
/// keymap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Components {
    pub keycodes: String,
    pub types: String,
    pub compat: String,
    pub symbols: String,
}

impl Components {
    /// The components `text` (a libxkbcommon keymap) names, or `None` if it doesn't name all four.
    pub fn of(text: &str) -> Option<Components> {
        let name = |section: &str| component_name(text, section);
        Some(Components {
            keycodes: name("xkb_keycodes")?,
            types: name("xkb_types")?,
            compat: name("xkb_compatibility")?,
            symbols: name("xkb_symbols")?,
        })
    }

    /// A keymap that includes them (xkbcomp's input; the agent's upload writes the same, with one layout).
    pub fn source(&self) -> String {
        format!(
            "xkb_keymap {{\n  xkb_keycodes {{ include \"{}\" }};\n  xkb_types {{ include \"{}\" }};\n  \
             xkb_compat {{ include \"{}\" }};\n  xkb_symbols {{ include \"{}\" }};\n}};\n",
            self.keycodes, self.types, self.compat, self.symbols
        )
    }

    /// Whether GetKbdByName carries them as they are: each name fits its one-byte length, and has only the
    /// characters the X server keeps (`componentExprLegal` in its xkb.c: it drops any other without an error,
    /// which would compile some other keymap).
    pub fn by_name(&self) -> bool {
        [&self.keycodes, &self.types, &self.compat, &self.symbols]
            .iter()
            .all(|n| !n.is_empty() && n.len() <= 255 && n.bytes().all(legal))
    }
}

/// A character XkbGetKbdByName keeps in a component expression.
fn legal(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"()*-/:?_+%|".contains(&b)
}

/// How a compositor keymap goes onto a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// XkbGetKbdByName with these components.
    ByName(Components),
    /// `xkbcomp -i <device>` with this keymap source.
    Source(String),
}

impl Plan {
    pub fn of(text: &str) -> Plan {
        match Components::of(text) {
            Some(c) if c.by_name() => Plan::ByName(c),
            Some(c) => Plan::Source(c.source()),
            None => Plan::Source(text.to_owned()),
        }
    }

    /// What the log calls it.
    fn describe(&self) -> &str {
        match self {
            Plan::ByName(c) => &c.symbols,
            Plan::Source(_) => "a keymap without component names",
        }
    }
}

/// XkbGetKbdByName's request for `device`: load (replace the device's keymap with) the keymap compiled from `c`,
/// and report nothing back. The X server requires the keymap name to be empty, and an empty geometry keeps the
/// device's own. `None` if the names can't go as they are (`Components::by_name`).
pub(super) fn get_kbd_by_name(major: u8, device: u16, c: &Components) -> Option<Vec<u8>> {
    if !c.by_name() {
        return None;
    }
    let mut out = vec![major, xkb::GET_KBD_BY_NAME_REQUEST, 0, 0];
    out.extend(device.to_ne_bytes());
    // need, want: nothing reported
    out.extend(0u16.to_ne_bytes());
    out.extend(0u16.to_ne_bytes());
    // load, pad
    out.extend([1, 0]);
    // keymaps, keycodes, types, compat map, symbols, geometry: counted strings
    for name in ["", &c.keycodes, &c.types, &c.compat, &c.symbols, ""] {
        out.push(u8::try_from(name.len()).ok()?);
        out.extend(name.as_bytes());
    }
    out.resize(out.len().div_ceil(4) * 4, 0);
    let length = u16::try_from(out.len() / 4).ok()?;
    out[2..4].copy_from_slice(&length.to_ne_bytes());
    Some(out)
}

/// From GetKbdByName's reply: the device it is about, and whether the server loaded the keymap.
pub(super) fn by_name_reply(reply: &[u8]) -> Option<(u8, bool)> {
    (reply.len() >= 32 && reply[0] == 1).then(|| (reply[1], reply[10] != 0))
}

/// The keyboards whose keymap shown windows type with: every keyboard attached to the reverse master (its XTest
/// keyboard), then the master keyboard itself. The master's keymap becomes a slave's whenever the master's last
/// slave changes (`CopyKeyClass` in Xi/exevents.c), so all of them get it. `infos` are (id, type, attachment).
pub(super) fn reverse_keyboards(infos: &[(u16, xinput::DeviceType, u16)], master: u16) -> Vec<u16> {
    let mut out: Vec<u16> = infos
        .iter()
        .filter(|(id, ty, at)| {
            *ty == xinput::DeviceType::SLAVE_KEYBOARD && *at == master && *id != master
        })
        .map(|(id, ..)| *id)
        .collect();
    out.sort_unstable();
    out.push(master);
    out
}

/// What the reverse thread knows about the reverse keyboards' keymap.
pub(super) struct Keymaps {
    /// The X server's XKB, initialised on our connection (else nothing is loaded).
    xkb: bool,
    /// For xkbcomp: the engine's authority file.
    xauthority: PathBuf,
    /// What is loaded, and onto which keyboards (a keymap the compositor sends again is not loaded again).
    loaded: Option<(Plan, Vec<u16>)>,
}

impl Keymaps {
    /// Initialises XKB on the reverse thread's X connection (XkbUseExtension: every other XKB request needs it).
    pub fn new(x: &RustConnection, xauthority: PathBuf) -> Keymaps {
        let xkb = match x.xkb_use_extension(1, 0).map(|c| c.reply()) {
            Ok(Ok(r)) if r.supported => Ok(()),
            Ok(Ok(r)) => Err(format!("it has XKB {}.{}", r.server_major, r.server_minor)),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = &xkb {
            crate::warning!(
                "-showwindows: no XKB 1.0 on the X server ({e}): shown windows type with its default keymap"
            );
        }
        Keymaps {
            xkb: xkb.is_ok(),
            xauthority,
            loaded: None,
        }
    }

    /// Whether XKB is initialised on the reverse thread's connection (every XKB request but XkbUseExtension is
    /// BadAccess without it).
    pub fn has_xkb(&self) -> bool {
        self.xkb
    }

    /// Whether `keyboards` already hold what `plan` would load (mutter sends the keymap again with every new
    /// wl_keyboard, as when the seat's last keyboard went and came back): each load makes the X server compile
    /// the keymap and every client read it again.
    fn holds(&self, plan: &Plan, keyboards: &[u16]) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|(p, k)| p == plan && k == keyboards)
    }
}

/// The keymap text in the compositor's fd. Read with pread, not mapped: from wl_seat v7 on the compositor may
/// hand out a read-only fd that must only be mapped MAP_PRIVATE, and pread reads any fd at any version.
fn read_keymap(fd: OwnedFd, size: u32) -> Option<String> {
    use std::os::unix::fs::FileExt;
    if size == 0 || size > MAX_KEYMAP {
        return None;
    }
    let file = std::fs::File::from(fd);
    let mut buf = vec![0u8; size as usize];
    file.read_exact_at(&mut buf, 0).ok()?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    buf.truncate(end);
    String::from_utf8(buf).ok()
}

impl State {
    /// `wl_keyboard.keymap` (xkb_v1): the desktop's keymap goes onto the reverse keyboards.
    pub(super) fn desktop_keymap(&mut self, fd: OwnedFd, size: u32) {
        if !self.keymap.xkb {
            return;
        }
        let Some(text) = read_keymap(fd, size) else {
            crate::warning!("-showwindows: can't read the desktop's keymap ({size} bytes)");
            return;
        };
        let plan = Plan::of(&text);
        let keyboards = match self.reverse_keyboards() {
            Ok(k) => k,
            Err(e) => {
                crate::warning!("-showwindows: can't list the reverse keyboards: {e}");
                return;
            }
        };
        if self.keymap.holds(&plan, &keyboards) {
            crate::vlog!(
                "-showwindows: the desktop sent the keymap the reverse keyboards already hold ({})",
                plan.describe()
            );
            return;
        }
        match &plan {
            Plan::ByName(c) => crate::vlog!("-showwindows: the desktop's keymap names {c:?}"),
            Plan::Source(s) => crate::vlog!(
                "-showwindows: the desktop's keymap names no components it can be loaded by ({} bytes)",
                s.len()
            ),
        }
        let t0 = Instant::now();
        let mut ways = Vec::new();
        // (a load may leave the X server's latches anywhere: the next state sets them again)
        self.kbd_state.reset();
        for &kbd in &keyboards {
            match self.load_keymap(kbd, &plan) {
                Ok(way) => ways.push(way),
                Err(e) => {
                    crate::warning!(
                        "-showwindows: can't load the desktop's keymap ({}) onto reverse keyboard {kbd}, so shown \
                         windows may type the X server's default layout: {e}",
                        plan.describe()
                    );
                    self.keymap.loaded = None;
                    return;
                }
            }
        }
        ways.dedup();
        crate::log!(
            "-showwindows: loaded the desktop's keymap ({}) into the reverse keyboards {keyboards:?} ({}, {} ms)",
            plan.describe(),
            ways.join(", "),
            t0.elapsed().as_millis()
        );
        self.keymap.loaded = Some((plan, keyboards));
    }

    /// The reverse master keyboard and the keyboards attached to it, as the X server lists them now.
    fn reverse_keyboards(&self) -> Result<Vec<u16>, AnyError> {
        let infos = self
            .x
            .xinput_xi_query_device(xinput::Device::ALL)?
            .reply()?
            .infos
            .into_iter()
            .map(|i| (i.deviceid, i.type_, i.attachment))
            .collect::<Vec<_>>();
        Ok(reverse_keyboards(&infos, self.devs.keyboard))
    }

    /// Loads `plan` onto keyboard `kbd`; says how it went on.
    fn load_keymap(&self, kbd: u16, plan: &Plan) -> Result<&'static str, AnyError> {
        let source = match plan {
            Plan::ByName(c) => match load_by_name(&self.x, kbd, c) {
                Ok(()) => return Ok("by component names"),
                Err(e) => {
                    crate::vlog!(
                        "-showwindows: XkbGetKbdByName on keyboard {kbd} failed ({e}); compiling it with xkbcomp"
                    );
                    c.source()
                }
            },
            Plan::Source(s) => s.clone(),
        };
        super::super::run_xkbcomp(&source, self.display, &self.keymap.xauthority, Some(kbd))?;
        Ok("with xkbcomp")
    }
}

/// XkbGetKbdByName on keyboard `kbd` over `x` (which has done XkbUseExtension): the X server compiles the keymap
/// `c` names and makes it the device's. Waits for the reply, so keys sent after it are read with the new keymap.
pub(super) fn load_by_name(x: &RustConnection, kbd: u16, c: &Components) -> Result<(), AnyError> {
    let major = x
        .extension_information(xkb::X11_EXTENSION_NAME)?
        .ok_or("no XKB")?
        .major_opcode;
    let request = get_kbd_by_name(major, kbd, c).ok_or("names it can't carry")?;
    let reply = x
        .send_request_with_reply::<xkb::GetKbdByNameReply>(&[IoSlice::new(&request)], Vec::new())?
        .raw_reply()?;
    match by_name_reply(&reply) {
        Some((device, true)) if u16::from(device) == kbd => Ok(()),
        Some((device, true)) => Err(format!("the X server loaded keyboard {device}").into()),
        Some((_, false)) => Err("the X server could not compile it".into()),
        None => Err("a short reply".into()),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A libxkbcommon keymap's header lines, as mutter 50 writes them (the top-level separators as `_`, a
    /// layout's group number as `_N`).
    fn keymap(symbols: &str) -> String {
        format!(
            "xkb_keymap {{\nxkb_keycodes \"evdev_aliases(qwertz)\" {{\n}};\nxkb_types \"complete\" {{\n}};\n\
             xkb_compatibility \"complete\" {{\n}};\nxkb_symbols \"{symbols}\" {{\n}};\n}};"
        )
    }

    #[test]
    fn every_layout_of_the_desktops_keymap_is_kept() {
        let c = Components::of(&keymap("pc_us_ru_2_us_3_inet(evdev)")).unwrap();
        assert_eq!(c.symbols, "pc+us+ru:2+us:3+inet(evdev)");
        assert_eq!(c.keycodes, "evdev+aliases(qwertz)");
        assert_eq!(
            (c.types.as_str(), c.compat.as_str()),
            ("complete", "complete")
        );
        // GNOME's one input source plus the locale's layout
        let c = Components::of(&keymap("pc_de_us_2_inet(evdev)")).unwrap();
        assert_eq!(c.symbols, "pc+de+us:2+inet(evdev)");
        assert_eq!(
            Plan::of(&keymap("pc_de_us_2_inet(evdev)")),
            Plan::ByName(c.clone())
        );
        let s = c.source();
        assert!(
            s.contains("xkb_symbols { include \"pc+de+us:2+inet(evdev)\" };"),
            "{s}"
        );
        assert!(
            s.contains("xkb_keycodes { include \"evdev+aliases(qwertz)\" };"),
            "{s}"
        );
    }

    #[test]
    fn a_keymap_without_component_names_is_compiled_as_it_is() {
        let text = "xkb_keymap {\nxkb_keycodes \"(unnamed)\" {\n};\nxkb_types \"(unnamed)\" {\n};\n\
                    xkb_compatibility \"(unnamed)\" {\n};\nxkb_symbols \"(unnamed)\" {\n};\n};";
        assert_eq!(Components::of(text), None);
        assert_eq!(Plan::of(text), Plan::Source(text.to_owned()));
    }

    #[test]
    fn names_the_x_server_would_change_go_to_xkbcomp() {
        // the X server drops a '.' or a space in silence, so the request would load another keymap
        for symbols in [
            "pc_de.x_inet(evdev)",
            "pc_de x_inet(evdev)",
            "pc_dé_inet(evdev)",
        ] {
            let text = keymap(symbols);
            let c = Components::of(&text).unwrap();
            assert!(!c.by_name(), "{symbols}");
            assert_eq!(Plan::of(&text), Plan::Source(c.source()), "{symbols}");
            assert_eq!(get_kbd_by_name(135, 9, &c), None);
        }
        // a name past its one-byte length
        let long = Components {
            symbols: "a".repeat(256),
            ..Components::of(&keymap("pc_de_inet(evdev)")).unwrap()
        };
        assert!(!long.by_name());
        assert_eq!(get_kbd_by_name(135, 9, &long), None);
        // variants with dashes, underscores and options are carried
        let c = Components::of(&keymap(
            "pc_us(alt-intl)_de(nodeadkeys)_2_inet(evdev)_compose(ralt)",
        ))
        .unwrap();
        assert_eq!(
            c.symbols,
            "pc+us(alt-intl)+de(nodeadkeys):2+inet(evdev)+compose(ralt)"
        );
        assert!(c.by_name());
    }

    #[test]
    fn get_kbd_by_name_carries_the_component_names() {
        let c = Components::of(&keymap("pc_de_us_2_inet(evdev)")).unwrap();
        let r = get_kbd_by_name(135, 9, &c).unwrap();
        // the header: XKB's opcode, GetKbdByName, the length in 4-byte units (x11rb asserts it)
        assert_eq!(&r[..2], &[135, 23]);
        assert_eq!(r.len() % 4, 0);
        assert_eq!(usize::from(u16::from_ne_bytes([r[2], r[3]])) * 4, r.len());
        // device, need 0, want 0, load, pad
        assert_eq!(u16::from_ne_bytes([r[4], r[5]]), 9);
        assert_eq!(&r[6..12], &[0, 0, 0, 0, 1, 0]);
        // six counted strings: no keymap name, the four components, no geometry
        let mut at = 12;
        let mut names = Vec::new();
        for _ in 0..6 {
            let n = usize::from(r[at]);
            names.push(String::from_utf8(r[at + 1..at + 1 + n].to_vec()).unwrap());
            at += 1 + n;
        }
        assert_eq!(
            names,
            [
                "",
                "evdev+aliases(qwertz)",
                "complete",
                "complete",
                "pc+de+us:2+inet(evdev)",
                ""
            ]
        );
        // then only padding
        assert!(r[at..].iter().all(|&b| b == 0) && r.len() - at < 4);
    }

    #[test]
    fn the_reply_says_whether_the_server_loaded_it() {
        let mut reply = [0u8; 32];
        reply[0] = 1;
        reply[1] = 9;
        assert_eq!(by_name_reply(&reply), Some((9, false)));
        reply[10] = 1;
        assert_eq!(by_name_reply(&reply), Some((9, true)));
        assert_eq!(by_name_reply(&reply[..20]), None);
        reply[0] = 0;
        assert_eq!(by_name_reply(&reply), None);
    }

    #[test]
    fn the_reverse_master_and_every_keyboard_attached_to_it_get_the_keymap() {
        use xinput::DeviceType as T;
        let infos = [
            (2, T::MASTER_POINTER, 3),
            (3, T::MASTER_KEYBOARD, 2),
            (4, T::SLAVE_POINTER, 2),
            (5, T::SLAVE_KEYBOARD, 3),
            (8, T::MASTER_POINTER, 9),
            (9, T::MASTER_KEYBOARD, 8),
            (10, T::SLAVE_POINTER, 8),
            (11, T::SLAVE_KEYBOARD, 9),
            // a keyboard re-attached to the reverse master later, and a floating one
            (13, T::SLAVE_KEYBOARD, 9),
            (14, T::FLOATING_SLAVE, 9),
        ];
        assert_eq!(reverse_keyboards(&infos, 9), [11, 13, 9]);
        // the core keyboard and its XTest keyboard are never touched (the forward path)
        assert!(
            !reverse_keyboards(&infos, 9)
                .iter()
                .any(|k| [3, 5].contains(k))
        );
        // a master without slaves: itself
        assert_eq!(reverse_keyboards(&infos[..8], 21), [21]);
    }
    #[test]
    fn a_keymap_is_loaded_again_only_when_it_or_the_keyboards_changed() {
        let mut k = Keymaps {
            xkb: true,
            xauthority: PathBuf::new(),
            loaded: None,
        };
        let de = Plan::of(&keymap("pc_de_us_2_inet(evdev)"));
        let fr = Plan::of(&keymap("pc_fr_us_2_inet(evdev)"));
        // nothing loaded yet (or the last load failed)
        assert!(!k.holds(&de, &[11, 9]));
        k.loaded = Some((de.clone(), vec![11, 9]));
        // the same keymap again (a new wl_keyboard): nothing to do
        assert!(k.holds(&Plan::of(&keymap("pc_de_us_2_inet(evdev)")), &[11, 9]));
        // another layout, or a keyboard attached since
        assert!(!k.holds(&fr, &[11, 9]));
        assert!(!k.holds(&de, &[11, 13, 9]));
        // the same components through xkbcomp are another load
        let Plan::ByName(c) = &de else { unreachable!() };
        assert!(!k.holds(&Plan::Source(c.source()), &[11, 9]));
    }

    /// What the X server says keyboard `kbd`'s keymap was compiled from (its symbols name).
    fn symbols_of(x: &RustConnection, kbd: u16) -> String {
        use x11rb::protocol::xproto::ConnectionExt as _;
        let atom = x
            .xkb_get_names(kbd, xkb::NameDetail::SYMBOLS)
            .unwrap()
            .reply()
            .unwrap()
            .value_list
            .symbols_name
            .unwrap();
        String::from_utf8(x.get_atom_name(atom).unwrap().reply().unwrap().name).unwrap()
    }

    /// The keysym a client's core keyboard gives `keycode` (unshifted, first group).
    fn keysym(c: &RustConnection, keycode: u8) -> u32 {
        use x11rb::protocol::xproto::ConnectionExt as _;
        c.get_keyboard_mapping(keycode, 1)
            .unwrap()
            .reply()
            .unwrap()
            .keysyms[0]
    }

    const KEY_Y: u8 = 21 + 8;
    const KEY_Q: u8 = 16 + 8;
    const XK_Y: u32 = 0x79;
    const XK_Z: u32 = 0x7a;
    const XK_Q: u32 = 0x71;
    const XK_A: u32 = 0x61;

    pub(in crate::xvfb::reverse) fn components(symbols: &str) -> Components {
        Components {
            keycodes: "evdev+aliases(qwertz)".into(),
            types: "complete".into(),
            compat: "complete".into(),
            symbols: symbols.into(),
        }
    }

    /// The reverse master as the agent makes it, a client adopted onto it as `adopt_client` does, and a
    /// connection like the reverse thread's (XTest through the reverse master, XKB on).
    pub(in crate::xvfb::reverse) struct Bed {
        _xvfb: crate::xvfb::tests::TestXvfb,
        display: u32,
        pub(in crate::xvfb::reverse) agent: RustConnection,
        pub(in crate::xvfb::reverse) reverse: RustConnection,
        pub(in crate::xvfb::reverse) shown: RustConnection,
        plain: RustConnection,
        window: u32,
        /// The reverse master's keyboards: the attached ones, then the master.
        pub(in crate::xvfb::reverse) keyboards: Vec<u16>,
        pub(in crate::xvfb::reverse) core: u16,
    }

    impl Bed {
        pub(in crate::xvfb::reverse) fn new() -> Option<Bed> {
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
            let xvfb = crate::xvfb::tests::TestXvfb::start()?;
            let display = xvfb.display.trim_start_matches(':').parse().ok()?;
            let agent = xvfb.connect();
            agent
                .xinput_xi_query_version(2, 2)
                .unwrap()
                .reply()
                .unwrap();
            // (every XKB request but this one is BadAccess before it)
            assert!(
                agent
                    .xkb_use_extension(1, 0)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .supported
            );
            let devs = crate::xvfb::reverse::create_master(&agent).unwrap();
            let reverse = xvfb.connect();
            reverse
                .xinput_xi_query_version(2, 2)
                .unwrap()
                .reply()
                .unwrap();
            reverse
                .xinput_xi_set_client_pointer(x11rb::NONE, devs.pointer)
                .unwrap()
                .check()
                .unwrap();
            assert!(
                reverse
                    .xkb_use_extension(1, 0)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .supported
            );
            let shown = xvfb.connect();
            let window = shown.generate_id().unwrap();
            let root = shown.setup().roots[0].root;
            shown
                .create_window(
                    0,
                    window,
                    root,
                    0,
                    0,
                    100,
                    100,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new(),
                )
                .unwrap();
            shown.map_window(window).unwrap();
            shown.get_input_focus().unwrap().reply().unwrap();
            agent
                .xinput_xi_set_client_pointer(window, devs.pointer)
                .unwrap()
                .check()
                .unwrap();
            let plain = xvfb.connect();
            let infos: Vec<_> = agent
                .xinput_xi_query_device(xinput::Device::ALL)
                .unwrap()
                .reply()
                .unwrap()
                .infos
                .into_iter()
                .map(|i| (i.deviceid, i.type_, i.attachment))
                .collect();
            let keyboards = reverse_keyboards(&infos, devs.keyboard);
            let core = infos
                .iter()
                .find(|(_, ty, _)| *ty == xinput::DeviceType::MASTER_KEYBOARD)
                .map(|(id, ..)| *id)
                .unwrap();
            Some(Bed {
                _xvfb: xvfb,
                display,
                agent,
                reverse,
                shown,
                plain,
                window,
                keyboards,
                core,
            })
        }

        /// A key pressed and released the way the reverse thread types (XTest through the reverse master's XTest
        /// keyboard, the shown window focused on the reverse keyboard): the keycode the shown client's KeyPress has.
        fn type_key(&self, keycode: u8) -> u8 {
            self.type_key_state(keycode).0
        }

        /// The same, with the KeyPress's state (the modifiers and, for a client using XKB, the group).
        pub(in crate::xvfb::reverse) fn type_key_state(&self, keycode: u8) -> (u8, u16) {
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{
                ChangeWindowAttributesAux, ConnectionExt as _, EventMask,
            };
            use x11rb::protocol::{Event, xtest};
            let master = *self.keyboards.last().unwrap();
            self.shown
                .change_window_attributes(
                    self.window,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::KEY_PRESS),
                )
                .unwrap();
            self.shown.get_input_focus().unwrap().reply().unwrap();
            self.reverse
                .xinput_xi_set_focus(self.window, x11rb::CURRENT_TIME, master)
                .unwrap()
                .check()
                .unwrap();
            for ty in [
                crate::bridge::input::KEY_PRESS,
                crate::bridge::input::KEY_RELEASE,
            ] {
                xtest::fake_input(&self.reverse, ty, keycode, 0, x11rb::NONE, 0, 0, 0).unwrap();
            }
            self.reverse.get_input_focus().unwrap().reply().unwrap();
            self.shown.get_input_focus().unwrap().reply().unwrap();
            let mut got = (0, 0);
            while let Some(ev) = self.shown.poll_for_event().unwrap() {
                if let Event::KeyPress(e) = ev {
                    got = (e.detail, u16::from(e.state));
                }
            }
            got
        }
    }

    #[test]
    fn a_real_x_server_loads_the_desktops_keymap_onto_the_reverse_keyboards_only() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        // the reverse master keyboard and its XTest keyboard; before: the X server's default, as everywhere
        assert_eq!(bed.keyboards.len(), 2, "{:?}", bed.keyboards);
        let default = symbols_of(&bed.agent, bed.core);
        for &k in &bed.keyboards {
            assert_eq!(symbols_of(&bed.agent, k), default);
        }
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Y);
        // a German desktop (GNOME adds the locale's us as the second layout)
        let de = components("pc+de+us:2+inet(evdev)");
        for &k in &bed.keyboards {
            let t0 = Instant::now();
            load_by_name(&bed.reverse, k, &de).unwrap();
            eprintln!(
                "keyboard {k}: GetKbdByName took {} ms",
                t0.elapsed().as_millis()
            );
        }
        for &k in &bed.keyboards {
            assert_eq!(symbols_of(&bed.agent, k), "pc+de+us:2+inet(evdev)");
        }
        // the shown window's client: its core keyboard is the reverse master's, now German
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        // a key typed through the XTest keyboard (the master takes its slave's keymap then): still German
        assert_eq!(bed.type_key(KEY_Y), KEY_Y);
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        for &k in &bed.keyboards {
            assert_eq!(symbols_of(&bed.agent, k), "pc+de+us:2+inet(evdev)");
        }
        // the core keyboard (the forward path, the agent's own upload) is untouched
        assert_eq!(symbols_of(&bed.agent, bed.core), default);
        assert_eq!(keysym(&bed.plain, KEY_Y), XK_Y);
        // a variant with a dash and an option is loaded as named
        let intl = components("pc+us(alt-intl)+inet(evdev)+compose(ralt)");
        load_by_name(&bed.reverse, bed.keyboards[0], &intl).unwrap();
        assert_eq!(symbols_of(&bed.agent, bed.keyboards[0]), intl.symbols);
    }

    #[test]
    fn a_real_x_server_refuses_a_layout_it_has_not_and_xkbcomp_loads_one_device() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let before: Vec<_> = bed
            .keyboards
            .iter()
            .map(|&k| symbols_of(&bed.agent, k))
            .collect();
        // a layout the X server's data lacks: refused, nothing changed (so the reverse thread goes to xkbcomp)
        assert!(
            load_by_name(
                &bed.reverse,
                bed.keyboards[0],
                &components("pc+nosuchlayout+inet(evdev)")
            )
            .is_err()
        );
        let after: Vec<_> = bed
            .keyboards
            .iter()
            .map(|&k| symbols_of(&bed.agent, k))
            .collect();
        assert_eq!(before, after);
        // the fallback: xkbcomp -i onto the XTest keyboard alone (XkbSetMap on a device id touches no other)
        let _turn = crate::xvfb::XKBCOMP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fr = components("pc+fr+us:2+inet(evdev)");
        let missing = std::path::Path::new("/nonexistent/Xauthority");
        match crate::xvfb::run_xkbcomp(&fr.source(), bed.display, missing, Some(bed.keyboards[0])) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipped the xkbcomp part: {e}");
                return;
            }
            Err(e) => panic!("{e}"),
        }
        assert_eq!(
            symbols_of(&bed.agent, bed.keyboards[0]),
            "pc+fr+us:2+inet(evdev)"
        );
        assert_eq!(symbols_of(&bed.agent, bed.keyboards[1]), before[1]);
        assert_eq!(symbols_of(&bed.agent, bed.core), before[1]);
        // the master takes its XTest keyboard's keymap with the next key (Q is a on fr)
        assert_eq!(bed.type_key(KEY_Q), KEY_Q);
        assert_eq!(keysym(&bed.shown, KEY_Q), XK_A);
        assert_eq!(keysym(&bed.plain, KEY_Q), XK_Q);
    }
}
