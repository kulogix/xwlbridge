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
//! How it loads ([`Plan`], [`load`]): XkbGetKbdByName with the xkeyboard-config components the keymap names,
//! which the X server compiles from its own data (setxkbmap's way, one request per device and no process of
//! ours). x11rb's GetKbdByName lacks the component names (xcb-proto has no field for them), so the request is
//! encoded here. Names the request can't carry, or a load the server refuses, go to `xkbcomp -i <device>` with the
//! components' include form, and then with the keymap's own text, which is what GNOME's own Xwayland compiles: it
//! has everything resolved, so it also loads a layout the X server's data lacks (one only libxkbcommon finds, in
//! `~/.config/xkb`). A keymap that names no components (GNOME 46's libxkbcommon 1.6 writes "(unnamed)") goes
//! from its text alone. A text gets as many key types as the device holds ([`pad_types`]).
//!
//! The core keyboard keeps the agent's map (the active layout alone, `kbdstate` tells the backend which): the
//! forward path is unchanged. Under `-reverseinput` without `-showwindows` there is no reverse thread, and the agent
//! does the same on the reverse keyboards ([`ReverseInput`]): the desktop's whole keymap with [`load`], and its
//! active layout as their locked group, which it knows from the backend.

use std::borrow::Cow;
use std::io::IoSlice;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
pub(in crate::xvfb) struct Components {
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

/// How a compositor keymap goes onto a device: the ways [`load`] tries, in order, until one works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The symbols it names (for the log), if it names its components.
    symbols: Option<String>,
    /// XkbGetKbdByName with these components, when the request can carry them.
    by_name: Option<Components>,
    /// Then `xkbcomp -i <device>` with each of these.
    sources: Vec<Source>,
}

/// What xkbcomp compiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A keymap that includes the components by name, from the xkb data xkbcomp finds (the X server's).
    Include(String),
    /// A keymap text as the compositor wrote it.
    Text(String),
}

impl Plan {
    /// The desktop's keymap `text`, every layout of it (the reverse thread's).
    pub fn of(text: &str) -> Plan {
        let c = Components::of(text);
        Plan {
            symbols: c.as_ref().map(|c| c.symbols.clone()),
            by_name: c.clone().filter(Components::by_name),
            sources: c
                .map(|c| Source::Include(c.source()))
                .into_iter()
                .chain([Source::Text(text.to_owned())])
                .collect(),
        }
    }

    /// What the log calls it.
    pub fn describe(&self) -> &str {
        self.symbols
            .as_deref()
            .unwrap_or("a keymap without component names")
    }
}

impl Source {
    fn describe(&self) -> &'static str {
        match self {
            Source::Include(_) => "its components' include form",
            Source::Text(_) => "its text",
        }
    }
}

/// Loads `plan` onto keyboard `kbd` of X display `display`: by name over `x` (which has done XkbUseExtension), else
/// with xkbcomp (connecting with the engine's authority file `xauthority`), one way after the other until one
/// works. Says which did; `flag` names the mode in the log.
pub(crate) fn load(
    x: &RustConnection,
    display: u32,
    xauthority: &Path,
    kbd: u16,
    plan: &Plan,
    flag: &str,
) -> Result<&'static str, AnyError> {
    let mut failed = Vec::new();
    if let Some(c) = &plan.by_name {
        match load_by_name(x, kbd, c) {
            Ok(()) => return Ok("by component names"),
            Err(e) => failed.push(format!("XkbGetKbdByName: {e}")),
        }
    }
    for source in &plan.sources {
        let (keymap, way) = match source {
            Source::Include(s) => (Cow::Borrowed(s.as_str()), "with xkbcomp"),
            Source::Text(t) => (
                pad_types(t, keyboard_types(x, kbd)),
                "from its text with xkbcomp",
            ),
        };
        match crate::xvfb::run_xkbcomp(&keymap, display, xauthority, Some(kbd)) {
            Ok(()) => {
                if !failed.is_empty() {
                    crate::vlog!(
                        "{flag}: keyboard {kbd}: {} failed, so the keymap went {way}",
                        failed.join("; ")
                    );
                }
                return Ok(way);
            }
            Err(e) => failed.push(format!("xkbcomp of {}: {e}", source.describe())),
        }
    }
    Err(failed.join("; ").into())
}

/// The first wait before [`ReverseInput`] tries again after a failure, doubled at each one after it up to
/// [`RETRY_MAX`] (the agent's back-off for the core keyboard's upload).
const RETRY: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// `-reverseinput` without `-showwindows` (the agent's): the desktop's keymap on the reverse keyboards, as GNOME's own
/// Xwayland holds it. The accessibility proxy (tools/x11-a11y-proxy) makes the reverse master the ClientPointer of
/// every client it types into, so that client reads its keys with the reverse master's keymap, and it gets the
/// person's keys as the keycodes GNOME read them with.
///
/// Xwayland holds every layout of the keymap (the set's input sources, plus the locale's layout GNOME adds, `us` for
/// C and en_US), with the active one as the locked group: under a non-Latin source (ru) a client still finds the
/// Latin layout's c and v for Ctrl+C and Ctrl+V (GTK 3 and Qt look in the keymap's other layouts). So the reverse
/// keyboards get the whole keymap ([`Plan::of`], loaded again only when it changes), and the layout the backend
/// says is active (`Server::keymap_group`) as their locked group, a switch being one XkbLatchLockState, as on
/// Xwayland, where a switch changes only the group (`kbdstate::lock_group`; the modifiers are left alone). The core
/// keyboard keeps the active layout alone (the forward path).
///
/// This is apart from the core keyboard's upload, with a back-off of its own: a failure here neither holds back the
/// forward path's table nor uploads the core keyboard's keymap again.
#[derive(Debug, Default)]
pub(crate) struct ReverseInput {
    /// The keymap text the reverse keyboards hold, whole.
    loaded: Option<String>,
    /// The layout locked on them since that load.
    group: Option<u32>,
    /// After a failure: when to try again, and the wait used.
    retry: Option<(Instant, Duration)>,
    /// A failure was warned about since the last success (the next ones are told with -verbose only).
    warned: bool,
}

/// What [`ReverseInput`] does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The desktop's keymap onto the reverse keyboards.
    Load,
    /// Its layout (mutter's index) as their locked group.
    Lock(u32),
}

impl ReverseInput {
    /// What is due for the desktop's keymap `text` with its layout `group` active, at `now`: nothing while a retry
    /// waits, else a load of a keymap the keyboards do not hold, then the group's lock.
    pub fn due(&self, text: &str, group: u32, now: Instant) -> Option<Step> {
        if self.retry.is_some_and(|(at, _)| now < at) {
            return None;
        }
        if self.loaded.as_deref() != Some(text) {
            return Some(Step::Load);
        }
        (self.group != Some(group)).then_some(Step::Lock(group))
    }

    /// The keyboards hold `text` now (a load resets their group: it is locked again).
    pub fn loaded(&mut self, text: &str) {
        self.loaded = Some(text.to_owned());
        self.group = None;
        (self.retry, self.warned) = (None, false);
    }

    /// Layout `group` is locked on them now.
    pub fn locked(&mut self, group: u32) {
        self.group = Some(group);
        (self.retry, self.warned) = (None, false);
    }

    /// The step failed at `now`: it is tried again after the back-off. Whether this is the first failure since the
    /// last success (warn about it).
    pub fn failed(&mut self, now: Instant) -> bool {
        let wait = self.retry.map_or(RETRY, |(_, d)| (d * 2).min(RETRY_MAX));
        self.retry = Some((now + wait, wait));
        !std::mem::replace(&mut self.warned, true)
    }

    /// Does what is due on the reverse master keyboard `master` and the keyboards attached to it, over the agent's
    /// connection `x` (XKB on) to display `display` (xkbcomp with the engine's authority file `xauthority`): a load,
    /// then the lock it calls for.
    pub fn sync(
        &mut self,
        x: &RustConnection,
        display: u32,
        xauthority: &Path,
        master: u16,
        text: &str,
        group: u32,
    ) {
        for _ in 0..2 {
            match self.due(text, group, Instant::now()) {
                None => return,
                Some(Step::Load) => {
                    let plan = Plan::of(text);
                    let t0 = Instant::now();
                    let loaded = keyboards_of(x, master).and_then(|keyboards| {
                        let mut ways = Vec::new();
                        for &k in &keyboards {
                            ways.push(load(x, display, xauthority, k, &plan, "-reverseinput")?);
                        }
                        ways.dedup();
                        Ok((keyboards, ways))
                    });
                    match loaded {
                        Ok((keyboards, ways)) => {
                            crate::log!(
                                "xvfb: -reverseinput: loaded the desktop's keymap ({}) into the reverse keyboards \
                                 {keyboards:?} ({}, {} ms)",
                                plan.describe(),
                                ways.join(", "),
                                t0.elapsed().as_millis()
                            );
                            self.loaded(text);
                        }
                        Err(e) => {
                            if self.failed(Instant::now()) {
                                crate::warning!(
                                    "xvfb: -reverseinput: can't load the desktop's keymap ({}) onto the reverse \
                                     keyboards, so what the proxy types may come out in another layout (retrying): {e}",
                                    plan.describe()
                                );
                            } else {
                                crate::vlog!("xvfb: -reverseinput: keymap load failed again: {e}");
                            }
                            return;
                        }
                    }
                }
                Some(Step::Lock(g)) => match super::kbdstate::lock_group(x, master, g) {
                    Ok(()) => {
                        crate::log!(
                            "xvfb: -reverseinput: keyboard layout {g} of the desktop's keymap is active on the \
                             reverse keyboards"
                        );
                        self.locked(g);
                    }
                    Err(e) => {
                        if self.failed(Instant::now()) {
                            crate::warning!(
                                "xvfb: -reverseinput: can't make layout {g} of the desktop's keymap the reverse \
                                 keyboards' (retrying): {e}"
                            );
                        } else {
                            crate::vlog!("xvfb: -reverseinput: layout lock failed again: {e}");
                        }
                        return;
                    }
                },
            }
        }
    }
}

/// How many key types keyboard `kbd` (or `xkb::ID::USE_CORE_KBD`) holds now, or 0 if that can't be read.
pub(crate) fn keyboard_types(x: &RustConnection, kbd: u16) -> usize {
    x.xkb_get_map(
        kbd,
        0u16.into(),
        0u16.into(),
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0u16.into(),
        0,
        0,
        0,
        0,
        0,
        0,
    )
    .ok()
    .and_then(|c| c.reply().ok())
    .map_or(0, |r| usize::from(r.total_types))
}

/// Keymap `text` with unused one-level key types added at the end of its `xkb_types` section, until it has
/// `at_least`; as it is if it has as many, or names its types by an include.
///
/// XkbSetMap checks the keys a device has now against the new keymap's number of types, before it replaces those
/// keys (the X server refuses with BadValue, error value 0x13: a key, a group and the type it uses). So a keymap
/// with fewer types than the highest one the device's keys use is refused. libxkbcommon 1.13 (GNOME 50) writes
/// only the types its keys use: 12 for `de,us` and 11 for `fr,us`, where the X server compiles 26 from its own data
/// and libxkbcommon 1.6 (GNOME 46) writes 24. So a switch from de to fr through the text was refused, and so was
/// any text after a keymap the X server compiled. The X server keeps the types past a smaller keymap's anyway, so
/// the padded keymap leaves the device with as many types as before, and no key uses the added ones.
pub(crate) fn pad_types(text: &str, at_least: usize) -> Cow<'_, str> {
    let Some((close, have)) = types_section(text) else {
        return Cow::Borrowed(text);
    };
    if have >= at_least {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + (at_least - have) * 80);
    out.push_str(&text[..close]);
    for n in have..at_least {
        out.push_str(&format!(
            "\ttype \"XWLBRIDGE_UNUSED_{n}\" {{\n\t\tmodifiers= none;\n\t\tlevel_name[1]= \"Any\";\n\t}};\n"
        ));
    }
    out.push_str(&text[close..]);
    Cow::Owned(out)
}

/// In keymap `text`: where its `xkb_types` section ends (the index of its closing brace) and how many types it
/// defines, or `None` without such a section or with an `include` in it.
fn types_section(text: &str) -> Option<(usize, usize)> {
    let start = text.match_indices("xkb_types").map(|(i, _)| i).find(|&i| {
        text[..i]
            .rsplit('\n')
            .next()
            .is_some_and(|l| l.trim().is_empty())
    })?;
    let open = start + text[start..].find('{')?;
    let b = text.as_bytes();
    let word = |i: usize, w: &str| {
        text[i..].starts_with(w)
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
            && text[i + w.len()..].starts_with(|c: char| c.is_whitespace() || c == '"')
    };
    let (mut depth, mut types, mut quoted, mut i) = (0usize, 0usize, false, open);
    while i < b.len() {
        match b[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            _ if quoted => {}
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some((i, types));
                }
            }
            b'i' if depth == 1 && word(i, "include") => return None,
            b't' if depth == 1 && word(i, "type") => types += 1,
            _ => {}
        }
        i += 1;
    }
    None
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

/// The keyboards of master keyboard `master` ([`reverse_keyboards`]), as the X server lists them now.
pub(crate) fn keyboards_of(x: &RustConnection, master: u16) -> Result<Vec<u16>, AnyError> {
    let infos = x
        .xinput_xi_query_device(xinput::Device::ALL)?
        .reply()?
        .infos
        .into_iter()
        .map(|i| (i.deviceid, i.type_, i.attachment))
        .collect::<Vec<_>>();
    Ok(reverse_keyboards(&infos, master))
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
    /// From then on the X server tells it of a changed modifier map, with the core MappingNotify too
    /// (`State::refresh_modmap`), only if it asks for that part, so it does.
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
        } else if let Ok(c) = x.xkb_select_events(
            xkb::ID::USE_CORE_KBD.into(),
            xkb::EventType::from(0u16),
            xkb::EventType::MAP_NOTIFY,
            xkb::MapPart::MODIFIER_MAP,
            xkb::MapPart::MODIFIER_MAP,
            &xkb::SelectEventsAux::new(),
        ) {
            c.ignore_error();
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
        match &plan.by_name {
            Some(c) => crate::vlog!("-showwindows: the desktop's keymap names {c:?}"),
            None => crate::vlog!(
                "-showwindows: the desktop's keymap names no components it can be loaded by ({} bytes, {})",
                text.len(),
                plan.describe()
            ),
        }
        let t0 = Instant::now();
        let mut ways = Vec::new();
        // (a load may leave the X server's latches anywhere: the next state sets them again)
        self.kbd_state.reset();
        // (and its groups: the core crossings the bridge sends wrap the group into them)
        self.crossing.keyboard_changed();
        for &kbd in &keyboards {
            match load(
                &self.x,
                self.display,
                &self.keymap.xauthority,
                kbd,
                &plan,
                "-showwindows",
            ) {
                Ok(way) => ways.push(way),
                Err(e) => {
                    crate::warning!(
                        "-showwindows: can't load the desktop's keymap ({}) onto reverse keyboard {kbd}, so shown \
                         windows keep typing the layout they had (the X server's default, US, until a keymap \
                         loaded): {e}",
                        plan.describe()
                    );
                    self.keymap.loaded = None;
                    // the keyboards loaded before this one have the new map
                    self.refresh_modmap();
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
        // a keymap load resets the keyboard's controls: GNOME's repeat rate and delay go on again
        self.reapply_repeat();
        // the reverse keyboard's modifier map changed: cache it for the DnD
        // mirror (no XKB round trip per key or button)
        self.refresh_modmap();
    }

    /// The reverse master keyboard and the keyboards attached to it, as the X server lists them now.
    fn reverse_keyboards(&self) -> Result<Vec<u16>, AnyError> {
        keyboards_of(&self.x, self.devs.keyboard)
    }
}

/// XkbGetKbdByName on keyboard `kbd` over `x` (which has done XkbUseExtension): the X server compiles the keymap
/// `c` names and makes it the device's. Waits for the reply, so keys sent after it are read with the new keymap.
pub(in crate::xvfb) fn load_by_name(
    x: &RustConnection,
    kbd: u16,
    c: &Components,
) -> Result<(), AnyError> {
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
pub(in crate::xvfb) mod tests {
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
        let text = keymap("pc_de_us_2_inet(evdev)");
        let c = Components::of(&text).unwrap();
        assert_eq!(c.symbols, "pc+de+us:2+inet(evdev)");
        // by name, then xkbcomp with the include form, then with the text itself
        assert_eq!(
            Plan::of(&text),
            Plan {
                symbols: Some(c.symbols.clone()),
                by_name: Some(c.clone()),
                sources: vec![Source::Include(c.source()), Source::Text(text.clone())],
            }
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
        let plan = Plan::of(text);
        assert_eq!(plan.by_name, None);
        assert_eq!(plan.sources, [Source::Text(text.to_owned())]);
        assert_eq!(plan.describe(), "a keymap without component names");
    }

    #[test]
    fn reverse_input_loads_the_whole_keymap_then_locks_its_layout_and_retries_on_its_own() {
        // -reverseinput: GNOME's [us, ru] keymap with its locale's us (`pc+us+ru:2+us:3`), as Xwayland holds it
        let text = keymap("pc_us_ru_2_us_3_inet(evdev)");
        let t0 = Instant::now();
        let mut r = ReverseInput::default();
        assert_eq!(r.due(&text, 1, t0), Some(Step::Load));
        assert_eq!(
            Plan::of(&text).describe(),
            "pc+us+ru:2+us:3+inet(evdev)",
            "every layout"
        );
        r.loaded(&text);
        assert_eq!(r.due(&text, 1, t0), Some(Step::Lock(1)));
        r.locked(1);
        assert_eq!(r.due(&text, 1, t0), None);
        // a switch (Super+Space) is a lock, not a load
        assert_eq!(r.due(&text, 0, t0), Some(Step::Lock(0)));
        r.locked(0);
        // a new set of input sources is a load, and its layout is locked after it
        let other = keymap("pc_de_us_2_inet(evdev)");
        assert_eq!(r.due(&other, 0, t0), Some(Step::Load));
        // it fails: warned once, then tried again after 2 s, 4 s, ... 60 s, quietly; the core keyboard's upload
        // is not this job's (the agent keeps its own generation and back-off)
        assert!(r.failed(t0), "the first failure is told");
        assert_eq!(r.due(&other, 0, t0 + Duration::from_millis(1999)), None);
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(r.due(&other, 0, t1), Some(Step::Load));
        assert!(!r.failed(t1), "and the next ones quietly");
        assert_eq!(r.due(&other, 0, t1 + Duration::from_millis(3999)), None);
        let mut t = t1 + Duration::from_secs(4);
        assert_eq!(r.due(&other, 0, t), Some(Step::Load));
        for _ in 0..10 {
            r.failed(t);
            t += Duration::from_secs(60);
        }
        assert_eq!(
            r.retry.map(|(_, d)| d),
            Some(Duration::from_secs(60)),
            "at most a minute"
        );
        // it works: no wait left, and a failure after it is told again
        r.loaded(&other);
        assert_eq!(r.due(&other, 0, t), Some(Step::Lock(0)));
        assert!(r.failed(t));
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
            let plan = Plan::of(&text);
            assert_eq!(plan.by_name, None, "{symbols}");
            assert_eq!(
                plan.sources,
                [Source::Include(c.source()), Source::Text(text.clone())],
                "{symbols}"
            );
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
        // the same components from another text (a file of a layout changed) are another load
        let other = Plan::of(&keymap("pc_de_us_2_inet(evdev)").replace("};\n};", "};\n};\n"));
        assert!(!k.holds(&other, &[11, 9]));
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
    const KEY_MINUS: u8 = 12 + 8;
    const KEY_ALTGR: u8 = 100 + 8;
    const XK_Y: u32 = 0x79;
    const XK_Z: u32 = 0x7a;
    const XK_Q: u32 = 0x71;
    const XK_A: u32 = 0x61;
    const XK_MINUS: u32 = 0x2d;
    const XK_SSHARP: u32 = 0xdf;

    /// GNOME 46's keymap for the input source de (plus its locale's us): libxkbcommon 1.6.0 (Ubuntu 24.04,
    /// xkb-data 2.41), rules evdev, model pc105+inet, layouts "de,us", as mutter makes it and sends it to every
    /// wl_keyboard (`xkb_keymap_new_from_names`, `xkb_keymap_get_as_string`). Every section is "(unnamed)", and it
    /// writes all 24 key types.
    const XKBCOMMON_1_6_DE: &str = include_str!("testdata/xkbcommon-1.6-de-us.xkb");
    /// GNOME 50's for the same: libxkbcommon 1.13.1 (xkb-data 2.46). It names its components, and writes only the
    /// 12 key types its keys use.
    const XKBCOMMON_1_13_DE: &str = include_str!("testdata/xkbcommon-1.13-de-us.xkb");

    /// The number of `type` statements in a keymap text's `xkb_types` section.
    fn types_in(text: &str) -> usize {
        types_section(text).unwrap().1
    }

    #[test]
    fn a_keymap_text_gets_as_many_key_types_as_the_keyboard_holds() {
        assert_eq!(types_in(XKBCOMMON_1_6_DE), 24);
        assert_eq!(types_in(XKBCOMMON_1_13_DE), 12);
        // the X server's own compile holds 26: the text gets two (1.6) or 14 (1.13) more, at the section's end
        for text in [XKBCOMMON_1_6_DE, XKBCOMMON_1_13_DE] {
            let padded = pad_types(text, 26);
            assert_eq!(types_in(&padded), 26);
            let (close, _) = types_section(text).unwrap();
            assert_eq!(&padded[..close], &text[..close]);
            assert!(padded.ends_with(&text[close..]));
            assert!(
                padded[close..].starts_with("\ttype \"XWLBRIDGE_UNUSED_"),
                "{}",
                &padded[close..close + 40]
            );
            // as it is when it has enough
            assert!(matches!(pad_types(text, types_in(text)), Cow::Borrowed(_)));
            assert!(matches!(pad_types(text, 0), Cow::Borrowed(_)));
        }
        // a text whose types come from an include (the include form), or one without types: as it is
        let include = Components::of(XKBCOMMON_1_13_DE).unwrap().source();
        assert_eq!(types_section(&include), None);
        assert!(matches!(pad_types(&include, 26), Cow::Borrowed(_)));
        assert!(matches!(
            pad_types("xkb_keymap {\n};", 26),
            Cow::Borrowed(_)
        ));
        // braces and the word type inside strings, and a nested type's own statements, are not counted
        let text = "xkb_keymap {\nxkb_types \"t\" {\n\ttype \"A{\" {\n\t\tlevel_name[1]= \"type }\";\n\t};\n\
                    \ttype \"B\" { modifiers= none; };\n};\nxkb_symbols \"s\" {\n\ttype \"x\";\n};\n};";
        assert_eq!(types_in(text), 2);
        let padded = pad_types(text, 3);
        assert_eq!(types_in(&padded), 3);
        assert!(padded.contains("XWLBRIDGE_UNUSED_2\" {\n\t\tmodifiers= none;\n\t\tlevel_name[1]= \"Any\";\n\t};\n};\nxkb_symbols"));
    }

    /// `load`, skipping the test where there is no xkbcomp.
    fn load_or_skip(bed: &Bed, kbd: u16, plan: &Plan) -> Option<&'static str> {
        match load(
            &bed.reverse,
            bed.display,
            Path::new("/nonexistent/Xauthority"),
            kbd,
            plan,
            "test",
        ) {
            Ok(way) => Some(way),
            Err(e) if e.to_string().contains("can't run xkbcomp") => {
                eprintln!("skipped: {e}");
                None
            }
            Err(e) => panic!("keyboard {kbd}: {e}"),
        }
    }

    /// The keysym of `keycode` at `index` in a client's core keyboard mapping.
    fn keysym_at(c: &RustConnection, keycode: u8, index: usize) -> u32 {
        use x11rb::protocol::xproto::ConnectionExt as _;
        let m = c.get_keyboard_mapping(keycode, 1).unwrap().reply().unwrap();
        m.keysyms.get(index).copied().unwrap_or(0)
    }

    #[test]
    fn a_real_x_server_loads_gnome_46s_keymap_onto_the_reverse_keyboards_from_its_text() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let _turn = crate::xvfb::XKBCOMP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // no names: the text is all there is
        let plan = Plan::of(XKBCOMMON_1_6_DE);
        assert_eq!(plan.by_name, None);
        assert_eq!(plan.sources, [Source::Text(XKBCOMMON_1_6_DE.into())]);
        for &k in &bed.keyboards {
            let t0 = Instant::now();
            let Some(way) = load_or_skip(&bed, k, &plan) else {
                return;
            };
            assert_eq!(way, "from its text with xkbcomp");
            eprintln!("keyboard {k}: {way} in {} ms", t0.elapsed().as_millis());
            assert_eq!(symbols_of(&bed.agent, k), "(unnamed)");
        }
        // the shown client types German: Z and Y swapped, sharp s on the minus key
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        assert_eq!(keysym(&bed.shown, KEY_MINUS), XK_SSHARP);
        assert_eq!(keysym(&bed.shown, KEY_Q), XK_Q);
        // and still after a key through the XTest keyboard (the master takes its slave's keymap)
        assert_eq!(bed.type_key(KEY_Y), KEY_Y);
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        // the core keyboard is untouched
        assert_eq!(keysym(&bed.plain, KEY_Y), XK_Y);
        assert_eq!(keysym(&bed.plain, KEY_MINUS), XK_MINUS);
    }

    #[test]
    fn a_real_x_server_takes_a_keymap_text_with_fewer_key_types_than_the_keyboard_holds() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let _turn = crate::xvfb::XKBCOMP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let kbd = bed.keyboards[0];
        let text = |t: &str| Plan {
            symbols: None,
            by_name: None,
            sources: vec![Source::Text(t.into())],
        };
        // GNOME 46's text first: its keys use types up to the 17th (FOUR_LEVEL_PLUS_LOCK for sharp s)
        let Some(_) = load_or_skip(&bed, kbd, &text(XKBCOMMON_1_6_DE)) else {
            return;
        };
        assert_eq!(symbols_of(&bed.agent, kbd), "(unnamed)");
        let held = keyboard_types(&bed.reverse, kbd);
        assert!(held >= 24, "{held}");
        // a 12-type text as it is: the X server checks the keys the device has now against 12 types
        let missing = Path::new("/nonexistent/Xauthority");
        match crate::xvfb::run_xkbcomp(XKBCOMMON_1_13_DE, bed.display, missing, Some(kbd)) {
            Err(e) => assert!(e.to_string().contains("BadValue"), "{e}"),
            Ok(()) => eprintln!("(this X server takes a keymap with fewer types: nothing to pad)"),
        }
        assert_eq!(symbols_of(&bed.agent, kbd), "(unnamed)");
        // padded to the types the device holds, it loads
        assert_eq!(
            load_or_skip(&bed, kbd, &text(XKBCOMMON_1_13_DE)),
            Some("from its text with xkbcomp")
        );
        assert_eq!(symbols_of(&bed.agent, kbd), "pc_de_us_2_inet(evdev)");
        assert_eq!(keyboard_types(&bed.reverse, kbd), held);
        assert_eq!(bed.type_key(KEY_MINUS), KEY_MINUS);
        assert_eq!(keysym(&bed.shown, KEY_MINUS), XK_SSHARP);
    }

    #[test]
    fn a_real_x_server_loads_a_layout_its_xkb_data_lacks_from_the_keymap_text() {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let _turn = crate::xvfb::XKBCOMP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // a layout only the compositor's libxkbcommon finds (in ~/.config/xkb): GNOME 50's de keymap under a symbols
        // name the X server's data does not have, so neither the server nor xkbcomp can compile it by name
        let text = XKBCOMMON_1_13_DE.replace(
            "xkb_symbols \"pc_de_us_2_inet(evdev)\"",
            "xkb_symbols \"pc_xwlbtest_us_2_inet(evdev)\"",
        );
        assert_ne!(text, XKBCOMMON_1_13_DE);
        let plan = Plan::of(&text);
        assert_eq!(plan.describe(), "pc+xwlbtest+us:2+inet(evdev)");
        assert!(plan.by_name.is_some());
        for &k in &bed.keyboards {
            assert_eq!(
                load_or_skip(&bed, k, &plan),
                Some("from its text with xkbcomp"),
                "keyboard {k}"
            );
        }
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        assert_eq!(bed.type_key(KEY_Y), KEY_Y);
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        assert_eq!(keysym(&bed.plain, KEY_Y), XK_Y);
    }

    #[test]
    fn a_real_x_server_gives_the_reverse_keyboards_the_desktops_keymap_and_layout_for_reverseinput()
    {
        let Some(bed) = Bed::new() else {
            eprintln!("skipped: no Xvfb here");
            return;
        };
        let _turn = crate::xvfb::XKBCOMP_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // the agent's upload to the core keyboard: GNOME 50's de keymap, its active layout (de) alone
        let missing = Path::new("/nonexistent/Xauthority");
        let core = crate::xvfb::include_keymap(XKBCOMMON_1_13_DE, 0).unwrap();
        match crate::xvfb::run_xkbcomp(&core, bed.display, missing, None) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipped: {e}");
                return;
            }
            Err(e) => panic!("{e}"),
        }
        assert_eq!(symbols_of(&bed.agent, bed.core), "pc+de+inet(evdev)");
        // before: the reverse keyboards keep the X server's default, so AltGr is Alt there (Mod1, not Mod5)
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Y);
        // the agent's work under -reverseinput: the desktop's keymap whole (de and the locale's us), as GNOME's
        // Xwayland holds it, and de, its active layout, as the group
        let master = *bed.keyboards.last().unwrap();
        let mut r = ReverseInput::default();
        r.sync(
            &bed.agent,
            bed.display,
            missing,
            master,
            XKBCOMMON_1_13_DE,
            0,
        );
        assert_eq!(r.due(XKBCOMMON_1_13_DE, 0, Instant::now()), None);
        for &k in &bed.keyboards {
            assert_eq!(symbols_of(&bed.agent, k), "pc+de+us:2+inet(evdev)");
        }
        // a client the proxy types into (on the reverse master) reads German keys, AltGr+Q is @ (level 3: Mod5),
        // and the locale's us is its second layout (y on the Z key's place: Latin shortcuts under any source)
        assert_eq!(keysym(&bed.shown, KEY_Y), XK_Z);
        assert_eq!(keysym_at(&bed.shown, KEY_Y, 2), XK_Y);
        assert_eq!(keysym_at(&bed.shown, KEY_Q, 4), 0x40);
        let pressed = bed.type_keys(&[KEY_ALTGR, KEY_Q]);
        assert_eq!(pressed, [(KEY_ALTGR, 0), (KEY_Q, 0x80)]);
        // the core keyboard keeps the active layout alone
        assert_eq!(keysym(&bed.plain, KEY_Y), XK_Z);
        assert_eq!(symbols_of(&bed.agent, bed.core), "pc+de+inet(evdev)");
        // the desktop switches to its layout 1 (us): the group is locked, nothing is loaded again, and the
        // proxy's keys come in group 1 (the event's state, bits 13-14, for a client that says it uses XKB, as
        // Xlib's do), its modifiers untouched
        bed.shown.xkb_use_extension(1, 0).unwrap().reply().unwrap();
        r.sync(
            &bed.agent,
            bed.display,
            missing,
            master,
            XKBCOMMON_1_13_DE,
            1,
        );
        let state = bed.agent.xkb_get_state(master).unwrap().reply().unwrap();
        assert_eq!(
            (u8::from(state.locked_group), u16::from(state.locked_mods)),
            (1, 0)
        );
        let (kc, state) = bed.type_key_state(KEY_Y);
        assert_eq!((kc, (state >> 13) & 3), (KEY_Y, 1), "{state:#x}");
        r.sync(
            &bed.agent,
            bed.display,
            missing,
            master,
            XKBCOMMON_1_13_DE,
            0,
        );
        let (_, state) = bed.type_key_state(KEY_Y);
        assert_eq!(state & 0x6000, 0, "{state:#x}");
        // a reverse master that is gone (a client removed it): the load fails, and is tried again on its own
        // back-off
        let mut gone = ReverseInput::default();
        gone.sync(&bed.agent, bed.display, missing, 250, XKBCOMMON_1_13_DE, 0);
        let now = Instant::now();
        assert_eq!(gone.due(XKBCOMMON_1_13_DE, 0, now), None);
        assert_eq!(
            gone.due(XKBCOMMON_1_13_DE, 0, now + Duration::from_secs(3)),
            Some(Step::Load)
        );
    }

    pub(in crate::xvfb) fn components(symbols: &str) -> Components {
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

        /// Keys pressed in order and released in reverse, the way the reverse thread (and the -reverseinput proxy)
        /// types: the shown client's KeyPress events, as (keycode, state).
        fn type_keys(&self, keycodes: &[u8]) -> Vec<(u8, u16)> {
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
            let keys = keycodes
                .iter()
                .map(|&k| (crate::bridge::input::KEY_PRESS, k));
            let ups = keycodes
                .iter()
                .rev()
                .map(|&k| (crate::bridge::input::KEY_RELEASE, k));
            for (ty, k) in keys.chain(ups) {
                xtest::fake_input(&self.reverse, ty, k, 0, x11rb::NONE, 0, 0, 0).unwrap();
            }
            self.reverse.get_input_focus().unwrap().reply().unwrap();
            self.shown.get_input_focus().unwrap().reply().unwrap();
            let mut got = Vec::new();
            while let Some(ev) = x11rb::connection::Connection::poll_for_event(&self.shown).unwrap()
            {
                if let Event::KeyPress(e) = ev {
                    got.push((e.detail, u16::from(e.state)));
                }
            }
            got
        }

        /// XTest holds `keycode` down on the reverse master for `hold`, as the desktop does, and returns how many
        /// KeyPress events (the first one and its repeats) the shown client got.
        pub(in crate::xvfb::reverse) fn hold_key_count(
            &self,
            keycode: u8,
            hold: std::time::Duration,
        ) -> usize {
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
            xtest::fake_input(
                &self.reverse,
                crate::bridge::input::KEY_PRESS,
                keycode,
                0,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .unwrap();
            self.reverse.get_input_focus().unwrap().reply().unwrap();
            std::thread::sleep(hold);
            xtest::fake_input(
                &self.reverse,
                crate::bridge::input::KEY_RELEASE,
                keycode,
                0,
                x11rb::NONE,
                0,
                0,
                0,
            )
            .unwrap();
            self.reverse.get_input_focus().unwrap().reply().unwrap();
            self.shown.get_input_focus().unwrap().reply().unwrap();
            let mut count = 0;
            while let Some(ev) = self.shown.poll_for_event().unwrap() {
                if let Event::KeyPress(_) = ev {
                    count += 1;
                }
            }
            count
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
