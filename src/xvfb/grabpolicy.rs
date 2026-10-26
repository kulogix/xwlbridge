//! Which X keyboard grabs may take the desktop's shortcuts: mutter's policy
//! for its own Xwayland (`meta_xwayland_grab_is_granted`,
//! `src/wayland/meta-xwayland-grab-keyboard.c` in mutter 50), so that a shown
//! X app gets what the same app gets on GNOME's Xwayland.
//!
//! An active keyboard grab of an X window inhibits GNOME's shortcuts (no
//! dialog) only when
//! - neither the window's `WM_CLASS` instance (res_name) nor its class
//!   (res_class) matches a deny rule (`!pattern`), and
//! - the window announced itself with the `_XWAYLAND_MAY_GRAB_KEYBOARD`
//!   ClientMessage (`data.l[0] != 0`, what SDL 3 sends), or one of the two
//!   matches an allow rule.
//!
//! The rules are mutter's (`update_xwayland_grab_access_rules`,
//! `src/backends/meta-settings.c`): its compiled-in system list
//! (`gnome-boxes,remote-viewer,virt-viewer,virt-manager,vinagre,vncviewer,Xephyr`
//! upstream; the installed schema's description quotes the list the
//! distribution built mutter with), then the user's
//! `org.gnome.mutter.wayland xwayland-grab-access-rules`, read live.
//! mutter evaluates them once, when a grab becomes active: a later change of
//! the rules or of the window's announcement applies to its next grab.
//!
//! Patterns are GLib's `GPatternSpec`: `*` and `?`, the whole string,
//! case-sensitive, no escapes ([`Pattern`]).
//!
//! Everything but [`watch`] and [`system_rules`] is pure: nothing else here
//! talks to X, D-Bus or the file system.

use std::fmt;
use std::sync::mpsc::Sender;

use super::gsettings;

/// mutter's `xwayland_grab_default_access_rules` build option (meson.options),
/// for a system whose installed schema does not say which list its mutter has.
pub const UPSTREAM_SYSTEM_RULES: &str =
    "gnome-boxes,remote-viewer,virt-viewer,virt-manager,vinagre,vncviewer,Xephyr";

/// The schema and key of the user's rules, and the key's dconf path.
pub const SCHEMA: &str = "org.gnome.mutter.wayland";
pub const KEY: &str = "xwayland-grab-access-rules";
pub const KEY_PATH: &str = "/org/gnome/mutter/wayland/xwayland-grab-access-rules";

/// A GLib `GPatternSpec`: `*` matches any run of characters (none
/// included), `?` exactly one character (a Unicode scalar value, not a
/// byte), anything else itself. The whole string must match,
/// case-sensitively; nothing escapes (`\*` is a backslash, then a wildcard)
/// and there are no character classes (`[ab]` is three characters).
///
/// Checked against GLib 2.88's `g_pattern_spec_new` +
/// `g_pattern_spec_match_string`, the calls mutter makes
/// (`testdata/glib_gpattern.tsv`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    text: String,
    chars: Vec<char>,
}

impl Pattern {
    pub fn new(pattern: &str) -> Pattern {
        Pattern {
            text: pattern.to_owned(),
            chars: pattern.chars().collect(),
        }
    }

    /// The pattern as written.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// `g_pattern_spec_match_string(self, s)`.
    pub fn matches(&self, s: &str) -> bool {
        // the greedy match that backtracks to the last '*' only: a later
        // '*' can absorb anything an earlier one could, so trying the
        // earlier one again is never needed (O(pattern x string))
        let p = &self.chars;
        let s: Vec<char> = s.chars().collect();
        let (mut i, mut j) = (0, 0);
        // the last '*' seen, and where in `s` its run currently ends
        let mut star: Option<(usize, usize)> = None;
        while j < s.len() {
            match p.get(i) {
                Some('*') => {
                    star = Some((i, j));
                    i += 1;
                }
                Some(&c) if c == '?' || c == s[j] => {
                    i += 1;
                    j += 1;
                }
                _ => {
                    let Some((si, sj)) = star else {
                        return false;
                    };
                    // the '*' takes one character more
                    star = Some((si, sj + 1));
                    i = si + 1;
                    j = sj + 1;
                }
            }
        }
        p[i..].iter().all(|&c| c == '*')
    }
}

/// mutter's grant rules: the system list first, then the user's, each entry
/// an allow pattern or, starting with `!`, a deny pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    allow: Vec<Pattern>,
    deny: Vec<Pattern>,
    /// The system list as given (comma-separated), and where it came from.
    pub system: String,
    pub system_origin: String,
    /// `xwayland-grab-access-rules` as read, and where it came from.
    pub user: Vec<String>,
    pub user_origin: String,
}

impl Rules {
    /// `update_xwayland_grab_access_rules`: the system list split on commas
    /// as `g_strsplit` does (an empty list has no entries; `a,,b` has an
    /// empty one), then the user's entries.
    pub fn new(system: &str, system_origin: &str, user: Vec<String>, user_origin: &str) -> Rules {
        let mut r = Rules {
            allow: Vec::new(),
            deny: Vec::new(),
            system: system.to_owned(),
            system_origin: system_origin.to_owned(),
            user,
            user_origin: user_origin.to_owned(),
        };
        let system_items: Vec<&str> = if system.is_empty() {
            Vec::new()
        } else {
            system.split(',').collect()
        };
        let user_items = r.user.clone();
        for item in system_items
            .into_iter()
            .chain(user_items.iter().map(String::as_str))
        {
            r.add(item);
        }
        r
    }

    /// `xwayland_grab_list_add_item`: `!x` denies x, `!` alone is nothing,
    /// anything else (the empty string included: it matches a window without
    /// WM_CLASS) allows.
    fn add(&mut self, item: &str) {
        match item.strip_prefix('!') {
            None => self.allow.push(Pattern::new(item)),
            Some("") => {}
            Some(rest) => self.deny.push(Pattern::new(rest)),
        }
    }

    /// The first rule of `list` that res_class or res_name matches
    /// (`application_is_in_pattern_array`).
    fn find<'a>(list: &'a [Pattern], class: &WmClass) -> Option<&'a Pattern> {
        list.iter()
            .find(|p| p.matches(&class.res_class) || p.matches(&class.res_name))
    }

    /// The allow and deny patterns, in mutter's order (for the log).
    pub fn allowed(&self) -> impl Iterator<Item = &str> {
        self.allow.iter().map(Pattern::as_str)
    }

    pub fn denied(&self) -> impl Iterator<Item = &str> {
        self.deny.iter().map(Pattern::as_str)
    }
}

/// A window's `WM_CLASS` as mutter has it (`class_hint_from_results` and
/// `reload_wm_class`): the property must be of type STRING and format 8,
/// else both are empty; res_name is the bytes up to the first NUL, res_class
/// those after it up to the next (empty when there is no NUL); both are
/// Latin-1, as ICCCM says, converted to UTF-8 (`g_convert` from LATIN1).
/// A window without WM_CLASS matches as two empty strings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WmClass {
    pub res_name: String,
    pub res_class: String,
}

impl WmClass {
    /// From a GetProperty reply: `string_type` = its type is STRING.
    pub fn from_property(string_type: bool, format: u8, value: &[u8]) -> WmClass {
        if !string_type || format != 8 {
            return WmClass::default();
        }
        let name_end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
        let class = match value.get(name_end + 1..) {
            Some(rest) => &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())],
            None => &[][..],
        };
        WmClass {
            res_name: latin1(&value[..name_end]),
            res_class: latin1(class),
        }
    }
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

impl fmt::Display for WmClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WM_CLASS {:?}, {:?}", self.res_name, self.res_class)
    }
}

/// Which active keyboard grabs are granted: mutter's policy (the default,
/// native), or every one the deny rules do not exclude (the opt-in for apps
/// that would announce themselves on GNOME's Xwayland but cannot on Xvfb or
/// Xvnc, and for VM viewers mutter does not list).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Mutter,
    // (no option sets it yet: the grab lifecycle that carries grants out
    // comes with it)
    #[cfg_attr(not(test), allow(dead_code))]
    All,
}

/// What mutter decides for an active keyboard grab, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// res_name or res_class matches this deny rule (given without its `!`).
    Denied(String),
    /// The window announced itself (`_XWAYLAND_MAY_GRAB_KEYBOARD`).
    MayGrab,
    /// res_name or res_class matches this allow rule.
    Allowed(String),
    /// [`Mode::All`], for a grab mutter would not grant.
    All,
    /// None of these: the grab stays inside X, and the desktop keeps its
    /// shortcuts.
    NotGranted,
}

impl Verdict {
    pub fn granted(&self) -> bool {
        !matches!(self, Verdict::Denied(_) | Verdict::NotGranted)
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Verdict::Denied(p) => write!(f, "denied by the rule '!{p}'"),
            Verdict::MayGrab => write!(f, "granted: the window announced it"),
            Verdict::Allowed(p) => write!(f, "granted by the rule '{p}'"),
            Verdict::All => write!(f, "granted: every grab is"),
            Verdict::NotGranted => write!(f, "not granted: no rule allows it"),
        }
    }
}

/// `meta_xwayland_grab_is_granted`: deny rules first, then the window's
/// announcement, then allow rules ([`Mode::All`] grants what is left).
pub fn verdict(rules: &Rules, class: &WmClass, may_grab: bool, mode: Mode) -> Verdict {
    if let Some(p) = Rules::find(&rules.deny, class) {
        return Verdict::Denied(p.as_str().to_owned());
    }
    if may_grab {
        return Verdict::MayGrab;
    }
    if let Some(p) = Rules::find(&rules.allow, class) {
        return Verdict::Allowed(p.as_str().to_owned());
    }
    match mode {
        Mode::All => Verdict::All,
        Mode::Mutter => Verdict::NotGranted,
    }
}

/// What a `_XWAYLAND_MAY_GRAB_KEYBOARD` ClientMessage says, as mutter reads
/// it (`src/x11/events.c`: `data.l[0] != 0`, through Xlib's
/// `XClientMessageEvent` on a 64-bit host, where `long` is 8 bytes):
/// format 32: its first value; format 8 or 16: its first 8 bytes, which
/// `l[0]` overlays; any other format: nothing (Xlib leaves the data unset,
/// so the message is ignored). mutter checks neither the format nor the
/// rest of the data.
pub fn may_grab_value(format: u8, data: &[u8; 20]) -> Option<bool> {
    match format {
        32 => Some(data[..4].iter().any(|&b| b != 0)),
        8 | 16 => Some(data[..8].iter().any(|&b| b != 0)),
        _ => None,
    }
}

/// The system list the installed mutter was built with, from its schema's
/// description of `xwayland-grab-access-rules` (meson substitutes the same
/// build option there and into the code), with where it was found; mutter's
/// upstream default when no installed schema says.
pub fn system_rules() -> (String, String) {
    for dir in gsettings::schema_dirs() {
        let path = dir.join(format!("{SCHEMA}.gschema.xml"));
        let Ok(xml) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(list) = schema_system_rules(&xml) {
            return (list, format!("as {} says", path.display()));
        }
    }
    (
        UPSTREAM_SYSTEM_RULES.to_owned(),
        "mutter's upstream default".to_owned(),
    )
}

/// The quoted list after "following applications:" in the description of
/// `xwayland-grab-access-rules` in a schema file (mutter 3.28 to 51 word it
/// so; the quotes are typographic since 3.32).
fn schema_system_rules(xml: &str) -> Option<String> {
    let key = xml.find(&format!("<key name=\"{KEY}\""))?;
    let rest = &xml[key..];
    let rest = &rest[..rest.find("</key>")?];
    let desc = &rest[rest.find("<description>")? + "<description>".len()..];
    let desc = &desc[..desc.find("</description>")?];
    let after = &desc[desc.find("following applications:")? + "following applications:".len()..];
    let after = after.trim_start();
    let (open, close) = [("\u{201c}", "\u{201d}"), ("&quot;", "&quot;"), ("\"", "\"")]
        .into_iter()
        .find(|(open, _)| after.starts_with(open))?;
    let inner = &after[open.len()..];
    let list = &inner[..inner.find(close)?];
    Some(unescape_xml(list))
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Starts the thread that follows the rules: the first snapshot (the
/// system list and the user's value at start) and one after every change of
/// the user's value arrive on `tx`, until its receiver is gone. A value that
/// cannot be read at start counts as no user rules (what mutter has without
/// its schema); one that cannot be read later keeps the last one read.
pub fn watch(tx: Sender<Rules>) {
    let _ = std::thread::Builder::new()
        .name("grab-rules".into())
        .spawn(move || {
            let (system, system_origin) = system_rules();
            let mut last: Option<Rules> = None;
            gsettings::follow(KEY_PATH, || {
                let read = gsettings::get(SCHEMA, KEY).and_then(|t| {
                    gsettings::parse_strv(&t).ok_or(format!("an unreadable value: {t}"))
                });
                match next_rules(read, last.as_ref(), &system, &system_origin) {
                    Next::Send(rules) => {
                        last = Some(rules.clone());
                        // (false: the reverse thread is gone, and the need with it)
                        tx.send(rules).is_ok()
                    }
                    Next::Same => true,
                    Next::Keep(e) => {
                        crate::warning!(
                            "-showwindows: can't read xwayland-grab-access-rules again ({e}): keeping {:?}",
                            last.as_ref().map(|l| &l.user)
                        );
                        true
                    }
                }
            });
        });
}

/// What one read of the user's rules makes of the rules in force.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// New rules (the first read, even a failed one, or a change).
    Send(Rules),
    /// What was read is what is in force.
    Same,
    /// A read after the first failed: the rules in force stay.
    Keep(String),
}

fn next_rules(
    read: Result<Vec<String>, String>,
    last: Option<&Rules>,
    system: &str,
    system_origin: &str,
) -> Next {
    let rules = match (read, last) {
        (Ok(user), _) => Rules::new(system, system_origin, user, "gsettings"),
        (Err(e), None) => Rules::new(system, system_origin, Vec::new(), &format!("none: {e}")),
        (Err(e), Some(_)) => return Next::Keep(e),
    };
    if last == Some(&rules) {
        Next::Same
    } else {
        Next::Send(rules)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(user: &[&str]) -> Rules {
        Rules::new(
            UPSTREAM_SYSTEM_RULES,
            "test",
            user.iter().map(|s| s.to_string()).collect(),
            "test",
        )
    }

    fn class(name: &str, class: &str) -> WmClass {
        WmClass {
            res_name: name.into(),
            res_class: class.into(),
        }
    }

    #[test]
    fn patterns_match_as_glib_2_88_matched_every_row_of_its_table() {
        // pattern TAB string TAB 0|1, written by g_pattern_spec_new +
        // g_pattern_spec_match_string of GLib 2.88.0: hand-picked cases
        // (empty strings and patterns, runs of '*', '?' on 2-, 3- and 4-byte
        // UTF-8, '\' and '[' as plain characters, mutter's default names)
        // and a seeded random set over a b * ? é 日 😀
        let table = include_str!("testdata/glib_gpattern.tsv");
        let mut rows = 0;
        for line in table.lines() {
            let mut f = line.split('\t');
            let (Some(p), Some(s), Some(m), None) = (f.next(), f.next(), f.next(), f.next()) else {
                panic!("bad row {line:?}");
            };
            assert_eq!(
                Pattern::new(p).matches(s),
                m == "1",
                "pattern {p:?} string {s:?}: GLib says {m}"
            );
            rows += 1;
        }
        assert_eq!(rows, 1481);
    }

    /// A plain whole-string glob, the definition GLib's table agrees with
    /// (12052 of 12052 rows, the exhaustive set below included).
    fn glob(p: &[char], s: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('*', rest)) => glob(rest, s) || (!s.is_empty() && glob(p, &s[1..])),
            Some((&c, rest)) => !s.is_empty() && (c == '?' || c == s[0]) && glob(rest, &s[1..]),
        }
    }

    #[test]
    fn patterns_match_as_a_plain_glob_for_every_short_pattern_and_string() {
        // every pattern up to 5 symbols over a b * ? against every string up
        // to 5 over a b (GLib agreed on all of them up to 4)
        let words = |alphabet: &[char], n: usize| -> Vec<Vec<char>> {
            let mut all = vec![vec![]];
            let mut last = vec![vec![]];
            for _ in 0..n {
                last = last
                    .iter()
                    .flat_map(|w: &Vec<char>| {
                        alphabet.iter().map(move |&c| {
                            let mut w = w.clone();
                            w.push(c);
                            w
                        })
                    })
                    .collect();
                all.extend(last.iter().cloned());
            }
            all
        };
        let patterns = words(&['a', 'b', '*', '?'], 5);
        let strings = words(&['a', 'b'], 5);
        assert_eq!((patterns.len(), strings.len()), (1365, 63));
        for p in &patterns {
            let pat = Pattern::new(&p.iter().collect::<String>());
            for s in &strings {
                assert_eq!(
                    pat.matches(&s.iter().collect::<String>()),
                    glob(p, s),
                    "pattern {p:?} string {s:?}"
                );
            }
        }
    }

    #[test]
    fn a_long_string_against_many_stars_is_quick() {
        // backtracking only to the last '*' keeps this linear-ish: the
        // naive recursion takes exponential time on it
        let p = Pattern::new(&"*a".repeat(40));
        let s = "a".repeat(39) + &"b".repeat(4000);
        let t = std::time::Instant::now();
        assert!(!p.matches(&s));
        assert!(p.matches(&"a".repeat(4000)));
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn the_system_list_allows_mutters_viewers_by_name_or_class() {
        let r = rules(&[]);
        assert_eq!(
            r.allowed().collect::<Vec<_>>(),
            [
                "gnome-boxes",
                "remote-viewer",
                "virt-viewer",
                "virt-manager",
                "vinagre",
                "vncviewer",
                "Xephyr"
            ]
        );
        assert_eq!(r.denied().count(), 0);
        // remote-viewer's WM_CLASS is "remote-viewer", "Remote-viewer": the
        // instance matches
        let v = verdict(
            &r,
            &class("remote-viewer", "Remote-viewer"),
            false,
            Mode::Mutter,
        );
        assert_eq!(v, Verdict::Allowed("remote-viewer".into()));
        assert!(v.granted());
        // Xephyr's class is "Xephyr"; its instance is the program's name
        assert_eq!(
            verdict(&r, &class("xephyr-1", "Xephyr"), false, Mode::Mutter),
            Verdict::Allowed("Xephyr".into())
        );
        // case-sensitive, whole string
        for c in [
            class("Remote-viewer", "Remote-Viewer"),
            class("xephyr", "XEPHYR"),
            class("vncviewer2", "Vncviewer2"),
            class("my-remote-viewer", "x"),
            class("", ""),
        ] {
            let v = verdict(&r, &c, false, Mode::Mutter);
            assert_eq!(v, Verdict::NotGranted, "{c}");
            assert!(!v.granted());
        }
    }

    #[test]
    fn verdicts_say_why() {
        // (the log's words, which run_grab_policy.sh reads)
        for (v, text, granted) in [
            (
                Verdict::Denied("Wine*".into()),
                "denied by the rule '!Wine*'",
                false,
            ),
            (Verdict::MayGrab, "granted: the window announced it", true),
            (
                Verdict::Allowed("vm?are".into()),
                "granted by the rule 'vm?are'",
                true,
            ),
            (Verdict::All, "granted: every grab is", true),
            (Verdict::NotGranted, "not granted: no rule allows it", false),
        ] {
            assert_eq!((v.to_string().as_str(), v.granted()), (text, granted));
        }
    }

    #[test]
    fn deny_rules_win_over_the_announcement_and_the_allow_list() {
        let r = rules(&["!remote-viewer", "!Wine*"]);
        let viewer = class("remote-viewer", "Remote-viewer");
        assert_eq!(
            verdict(&r, &viewer, false, Mode::Mutter),
            Verdict::Denied("remote-viewer".into())
        );
        assert_eq!(
            verdict(&r, &viewer, true, Mode::Mutter),
            Verdict::Denied("remote-viewer".into())
        );
        // a deny rule on the class denies the instance too
        let game = class("game.exe", "Wine-game");
        assert_eq!(
            verdict(&r, &game, true, Mode::All),
            Verdict::Denied("Wine*".into())
        );
        assert!(!verdict(&r, &game, true, Mode::All).granted());
        // and the other way round
        let r = rules(&["!steam_app_*"]);
        assert_eq!(
            verdict(&r, &class("steam_app_570", "dota2"), true, Mode::Mutter),
            Verdict::Denied("steam_app_*".into())
        );
    }

    #[test]
    fn an_announcing_window_is_granted_without_any_rule() {
        let r = rules(&[]);
        let sdl = class("game", "Game");
        assert_eq!(verdict(&r, &sdl, true, Mode::Mutter), Verdict::MayGrab);
        assert!(verdict(&r, &sdl, true, Mode::Mutter).granted());
        assert_eq!(verdict(&r, &sdl, false, Mode::Mutter), Verdict::NotGranted);
        // the announcement comes before the allow list
        assert_eq!(
            verdict(&r, &class("vncviewer", "Vncviewer"), true, Mode::Mutter),
            Verdict::MayGrab
        );
    }

    #[test]
    fn user_rules_add_to_the_system_list_with_wildcards() {
        let r = rules(&["VirtualBox*", "vm?are", "*"]);
        assert_eq!(
            verdict(
                &r,
                &class("VirtualBoxVM", "VirtualBox Machine"),
                false,
                Mode::Mutter
            ),
            Verdict::Allowed("VirtualBox*".into())
        );
        assert_eq!(
            verdict(&r, &class("vmware", "Vmware"), false, Mode::Mutter),
            Verdict::Allowed("vm?are".into())
        );
        // the system list's rules come first; '*' allows everything, a
        // window without WM_CLASS too
        assert_eq!(
            verdict(&r, &class("xterm", "XTerm"), false, Mode::Mutter),
            Verdict::Allowed("*".into())
        );
        assert_eq!(
            verdict(&r, &WmClass::default(), false, Mode::Mutter),
            Verdict::Allowed("*".into())
        );
    }

    #[test]
    fn entries_are_read_as_mutter_reads_them() {
        // '!' alone is nothing; "!!x" denies "!x"; an empty entry allows the
        // empty string (a window without WM_CLASS); no trimming
        let r = rules(&["!", "!!x", "", " sp ", "a,b"]);
        assert_eq!(r.denied().collect::<Vec<_>>(), ["!x"]);
        assert_eq!(r.allowed().skip(7).collect::<Vec<_>>(), ["", " sp ", "a,b"]);
        assert_eq!(
            verdict(&r, &WmClass::default(), false, Mode::Mutter),
            Verdict::Allowed(String::new())
        );
        assert_eq!(
            verdict(&r, &class("!x", "X"), true, Mode::Mutter),
            Verdict::Denied("!x".into())
        );
        assert_eq!(
            verdict(&r, &class("sp", "Sp"), false, Mode::Mutter),
            Verdict::NotGranted
        );
        assert_eq!(
            verdict(&r, &class(" sp ", "Sp"), false, Mode::Mutter),
            Verdict::Allowed(" sp ".into())
        );
        // a user entry with a comma is one pattern (only the system list is
        // split)
        assert_eq!(
            verdict(&r, &class("a,b", "AB"), false, Mode::Mutter),
            Verdict::Allowed("a,b".into())
        );
        assert_eq!(
            verdict(&r, &class("a", "b"), false, Mode::Mutter),
            Verdict::NotGranted
        );
    }

    #[test]
    fn the_system_list_is_split_as_g_strsplit_splits_it() {
        // g_strsplit("", ",", -1) is an empty vector: no rule at all
        let r = Rules::new("", "test", vec![], "test");
        assert_eq!(r.allowed().count(), 0);
        assert_eq!(
            verdict(&r, &WmClass::default(), false, Mode::Mutter),
            Verdict::NotGranted
        );
        // "a,,!b" has an empty entry (allowing a window without WM_CLASS)
        let r = Rules::new("a,,!b", "test", vec![], "test");
        assert_eq!(r.allowed().collect::<Vec<_>>(), ["a", ""]);
        assert_eq!(r.denied().collect::<Vec<_>>(), ["b"]);
        assert_eq!(
            verdict(&r, &WmClass::default(), false, Mode::Mutter),
            Verdict::Allowed(String::new())
        );
    }

    #[test]
    fn mode_all_grants_what_mutter_would_not_but_keeps_deny_rules() {
        let r = rules(&["!qemu-system-*"]);
        let vbox = class("VirtualBoxVM", "VirtualBox Machine");
        assert_eq!(verdict(&r, &vbox, false, Mode::Mutter), Verdict::NotGranted);
        assert_eq!(verdict(&r, &vbox, false, Mode::All), Verdict::All);
        assert!(verdict(&r, &vbox, false, Mode::All).granted());
        // what mutter grants keeps its reason
        assert_eq!(verdict(&r, &vbox, true, Mode::All), Verdict::MayGrab);
        assert_eq!(
            verdict(&r, &class("vncviewer", "Vncviewer"), false, Mode::All),
            Verdict::Allowed("vncviewer".into())
        );
        assert_eq!(
            verdict(
                &r,
                &class("qemu-system-x86_64", "Qemu-system-x86_64"),
                false,
                Mode::All
            ),
            Verdict::Denied("qemu-system-*".into())
        );
        assert_eq!(Mode::default(), Mode::Mutter);
    }

    #[test]
    fn wm_class_is_read_as_mutter_reads_it() {
        let p = |v: &[u8]| WmClass::from_property(true, 8, v);
        // XSetClassHint: "instance\0class\0"
        assert_eq!(
            p(b"remote-viewer\0Remote-viewer\0"),
            class("remote-viewer", "Remote-viewer")
        );
        // no trailing NUL
        assert_eq!(p(b"xterm\0XTerm"), class("xterm", "XTerm"));
        // no NUL at all: no class
        assert_eq!(p(b"lonely"), class("lonely", ""));
        // a NUL right at the end: an empty class
        assert_eq!(p(b"name\0"), class("name", ""));
        // an empty instance
        assert_eq!(p(b"\0Class\0"), class("", "Class"));
        // more parts: the third is not looked at
        assert_eq!(p(b"a\0b\0c\0"), class("a", "b"));
        // empty
        assert_eq!(p(b""), class("", ""));
        // Latin-1, as ICCCM has it: a byte is a character; UTF-8 bytes are
        // two Latin-1 characters each (g_convert from LATIN1)
        assert_eq!(p(b"caf\xe9\0Caf\xe9\0"), class("caf\u{e9}", "Caf\u{e9}"));
        assert_eq!(
            p("é\0É\0".as_bytes()),
            class("\u{c3}\u{a9}", "\u{c3}\u{89}")
        );
        // a wrong type or format: as if there were none
        assert_eq!(
            WmClass::from_property(false, 8, b"a\0b\0"),
            WmClass::default()
        );
        assert_eq!(
            WmClass::from_property(true, 32, b"a\0b\0"),
            WmClass::default()
        );
        // '?' is one character of the converted string
        let r = rules(&["caf?"]);
        assert_eq!(
            verdict(&r, &p(b"caf\xe9\0X\0"), false, Mode::Mutter),
            Verdict::Allowed("caf?".into())
        );
        assert_eq!(
            verdict(&r, &p("café\0X\0".as_bytes()), false, Mode::Mutter),
            Verdict::NotGranted
        );
    }

    #[test]
    fn the_announcement_is_read_as_mutter_reads_data_l0() {
        let data = |bytes: &[(usize, u8)]| {
            let mut d = [0u8; 20];
            for &(i, b) in bytes {
                d[i] = b;
            }
            d
        };
        // SDL 3: format 32, l[0] = 1 (either byte order)
        assert_eq!(may_grab_value(32, &data(&[(0, 1)])), Some(true));
        assert_eq!(may_grab_value(32, &data(&[(3, 1)])), Some(true));
        assert_eq!(may_grab_value(32, &data(&[])), Some(false));
        // only l[0]: the other values do not count
        assert_eq!(may_grab_value(32, &data(&[(4, 1), (19, 9)])), Some(false));
        assert_eq!(may_grab_value(32, &[0xff; 20]), Some(true));
        // format 8 and 16: Xlib's 8-byte l[0] overlays the first 8 bytes
        assert_eq!(may_grab_value(8, &data(&[(7, 1)])), Some(true));
        assert_eq!(may_grab_value(8, &data(&[(8, 1)])), Some(false));
        assert_eq!(may_grab_value(16, &data(&[(6, 2)])), Some(true));
        assert_eq!(may_grab_value(16, &data(&[(9, 2)])), Some(false));
        // anything else: Xlib fills nothing in, the message is ignored
        assert_eq!(may_grab_value(0, &data(&[(0, 1)])), None);
        assert_eq!(may_grab_value(24, &data(&[(0, 1)])), None);
    }

    #[test]
    fn each_read_of_the_user_rules_sends_what_changed() {
        let read = |v: &[&str]| Ok(v.iter().map(|s| s.to_string()).collect());
        let sys = UPSTREAM_SYSTEM_RULES;
        // the first read sends, a failed one too (no user rules: mutter's
        // view without its schema)
        let Next::Send(first) = next_rules(read(&["!x"]), None, sys, "o") else {
            panic!("the first read sends");
        };
        assert_eq!(
            (first.user.clone(), first.user_origin.as_str()),
            (vec!["!x".to_string()], "gsettings")
        );
        assert_eq!(first.denied().collect::<Vec<_>>(), ["x"]);
        let Next::Send(none) = next_rules(Err("No such schema".into()), None, sys, "o") else {
            panic!("a failed first read sends the system list alone");
        };
        assert_eq!(none.user, Vec::<String>::new());
        assert_eq!(none.user_origin, "none: No such schema");
        assert_eq!(none.allowed().count(), 7);
        // the same again: nothing; a change: sent; a failure later: kept
        assert_eq!(
            next_rules(read(&["!x"]), Some(&first), sys, "o"),
            Next::Same
        );
        let Next::Send(changed) = next_rules(read(&[]), Some(&first), sys, "o") else {
            panic!("a change sends");
        };
        assert_eq!(changed.denied().count(), 0);
        assert_eq!(
            next_rules(Err("gone".into()), Some(&first), sys, "o"),
            Next::Keep("gone".into())
        );
    }

    /// The structure of mutter 50.1's schema around the key (its own text
    /// cut down to the lines the parser reads).
    const SCHEMA_50: &str = r#"<schemalist>
  <schema id="org.gnome.mutter.wayland" path="/org/gnome/mutter/wayland/"
          gettext-domain="mutter">
    <key name="xwayland-allow-grabs" type="b">
      <default>false</default>
      <description>
        among the applications allowed in key “xwayland-grab-access-rules”.
      </description>
    </key>
    <key name="xwayland-grab-access-rules" type="as">
      <default>[]</default>
      <summary>Xwayland applications allowed to issue keyboard grabs</summary>
      <description>
        Values starting with “!” are denied.

        The default system list includes the following applications:

        “gnome-boxes,remote-viewer,virt-viewer,virt-manager,vinagre,vncviewer,Xephyr”

        Users can break an existing grab by using the specific keyboard
        shortcut defined by the keybinding key “restore-shortcuts”.
      </description>
    </key>
  </schema>
</schemalist>
"#;

    #[test]
    fn the_system_list_is_read_from_the_installed_schema() {
        assert_eq!(
            schema_system_rules(SCHEMA_50).as_deref(),
            Some(UPSTREAM_SYSTEM_RULES)
        );
        // a distribution's own list, ASCII quotes, XML escapes
        let own = SCHEMA_50.replace(
            "“gnome-boxes,remote-viewer,virt-viewer,virt-manager,vinagre,vncviewer,Xephyr”",
            "&quot;remote-viewer,a&amp;b&quot;",
        );
        assert_eq!(
            schema_system_rules(&own).as_deref(),
            Some("remote-viewer,a&b")
        );
        let plain = SCHEMA_50.replace(['“', '”'], "\"");
        assert_eq!(
            schema_system_rules(&plain).as_deref(),
            Some(UPSTREAM_SYSTEM_RULES)
        );
        // an empty list is a list
        let empty = SCHEMA_50.replace(
            "gnome-boxes,remote-viewer,virt-viewer,virt-manager,vinagre,vncviewer,Xephyr",
            "",
        );
        assert_eq!(schema_system_rules(&empty).as_deref(), Some(""));
        // no such key, no such sentence, no quote: not said
        assert_eq!(
            schema_system_rules(&SCHEMA_50.replace("xwayland-grab-access-rules\"", "other\"")),
            None
        );
        assert_eq!(
            schema_system_rules(&SCHEMA_50.replace("following applications:", "these:")),
            None
        );
        assert_eq!(
            schema_system_rules(&SCHEMA_50.replace(['“', '”'], "")),
            None
        );
        // the sentence must be in this key's description, not a later key's
        let moved = SCHEMA_50.replace(
            "The default system list includes the following applications:",
            "",
        ) + "<key name=\"x\"><description>following applications: \"no\"</description></key>";
        assert_eq!(schema_system_rules(&moved), None);
        // nor in a later key's when this one has no description
        let start = SCHEMA_50
            .find("<key name=\"xwayland-grab-access-rules\"")
            .unwrap();
        let end = start + SCHEMA_50[start..].find("</key>").unwrap();
        let bare = format!(
            "{}<key name=\"xwayland-grab-access-rules\" type=\"as\"><default>[]</default></key>\
             <key name=\"x\"><description>following applications: \"no\"</description></key>{}",
            &SCHEMA_50[..start],
            &SCHEMA_50[end + "</key>".len()..]
        );
        assert_eq!(schema_system_rules(&bare), None);
    }
}
