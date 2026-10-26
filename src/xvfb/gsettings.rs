//! GSettings values as GSettings itself resolves them, for keys the settings
//! portal does not relay (it relays a fixed set of namespaces; on GNOME 50
//! not mutter's): the `gsettings` tool reads them (the user's dconf
//! database, the dconf profile's system databases and locks, vendor
//! overrides, the schema default), and dconf's `Notify` signal, which every
//! GSettings client (mutter included) learns of changes from, says when to
//! read again. dconf has no D-Bus method that reads a value.

use std::io::Read as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `gsettings get` may take.
const GET_TIMEOUT: Duration = Duration::from_secs(5);

/// `gsettings get SCHEMA KEY`: the value in GVariant text form, or why
/// there is none (no `gsettings`, no such schema, no answer in time).
pub fn get(schema: &str, key: &str) -> Result<String, String> {
    let mut child = Command::new("gsettings")
        .args(["get", schema, key])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't run gsettings: {e}"))?;
    // read while it runs: a value larger than the pipe would otherwise
    // block it
    let mut out = child.stdout.take().ok_or("no gsettings output")?;
    let reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < GET_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!(
                    "gsettings get {schema} {key} did not answer in {} s",
                    GET_TIMEOUT.as_secs()
                ));
            }
            Err(e) => return Err(format!("gsettings: {e}")),
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        let err = err.trim();
        return Err(if err.is_empty() {
            format!("gsettings get {schema} {key}: {status}")
        } else {
            err.to_owned()
        });
    }
    String::from_utf8(out)
        .map(|s| s.trim().to_owned())
        .map_err(|_| "gsettings printed invalid UTF-8".to_owned())
}

/// An `as` value as `g_variant_print` writes it (what `gsettings get`
/// prints): `@as []`, or `['a', "it's"]` with each string in single quotes,
/// or in double quotes when it has a single quote, and `\` escapes (the
/// quote, `\`, `\a \b \f \n \r \t \v`, `\uXXXX`, `\UXXXXXXXX`). None: not
/// such a value.
pub fn parse_strv(text: &str) -> Option<Vec<String>> {
    let text = text.trim();
    let text = text.strip_prefix("@as").map_or(text, str::trim_start);
    let mut c = text.chars().peekable();
    let skip_ws = |c: &mut std::iter::Peekable<std::str::Chars<'_>>| {
        while c.next_if(|ch| ch.is_whitespace()).is_some() {}
    };
    if c.next()? != '[' {
        return None;
    }
    let mut v = Vec::new();
    skip_ws(&mut c);
    if c.next_if_eq(&']').is_none() {
        loop {
            skip_ws(&mut c);
            v.push(parse_string(&mut c)?);
            skip_ws(&mut c);
            match c.next()? {
                ',' => continue,
                ']' => break,
                _ => return None,
            }
        }
    }
    skip_ws(&mut c);
    c.next().is_none().then_some(v)
}

fn parse_string(c: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    let quote = c.next().filter(|q| *q == '\'' || *q == '"')?;
    let mut s = String::new();
    loop {
        match c.next()? {
            ch if ch == quote => return Some(s),
            '\\' => {
                let e = c.next()?;
                s.push(match e {
                    '\\' | '\'' | '"' => e,
                    'a' => '\u{7}',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'v' => '\u{b}',
                    'u' | 'U' => {
                        let n = if e == 'u' { 4 } else { 8 };
                        let hex: String = (0..n).map(|_| c.next()).collect::<Option<_>>()?;
                        if !hex.chars().all(|h| h.is_ascii_hexdigit()) {
                            return None;
                        }
                        char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                    }
                    _ => return None,
                });
            }
            ch => s.push(ch),
        }
    }
}

/// Whether dconf's `Notify(prefix, changes, tag)` covers the key at `path`:
/// a change is `prefix` + one of `changes`, a key, or a directory (ending
/// in `/`) reset as a whole.
pub fn notify_touches(prefix: &str, changes: &[String], path: &str) -> bool {
    let one = |c: &str| {
        let full = format!("{prefix}{c}");
        full == path || (full.ends_with('/') && path.starts_with(&full))
    };
    if changes.is_empty() {
        return one("");
    }
    changes.iter().any(|c| one(c))
}

/// Where GSettings looks for schemas, highest priority first:
/// `GSETTINGS_SCHEMA_DIR`, then `$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`
/// (each `…/glib-2.0/schemas`).
pub fn schema_dirs() -> Vec<PathBuf> {
    schema_dirs_in(|k| std::env::var(k).ok())
}

fn schema_dirs_in(var: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let var = |k: &str| var(k).filter(|v| !v.is_empty());
    let mut dirs: Vec<PathBuf> = var("GSETTINGS_SCHEMA_DIR")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    let data_home = var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let data_dirs = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share/:/usr/share/".into());
    for d in data_home
        .into_iter()
        .chain(std::env::split_paths(&data_dirs))
    {
        dirs.push(d.join("glib-2.0/schemas"));
    }
    dirs
}

/// Calls `read` once, then again after every dconf change that covers the
/// key at `path`, for as long as the session bus lasts and `read` returns
/// true. The subscription comes first, so no change between it and the first
/// read is missed. Without the session bus (or the gnome build, which has
/// the D-Bus client): `read` once.
pub fn follow(path: &str, mut read: impl FnMut() -> bool) {
    #[cfg(feature = "gnome")]
    if let Some(changes) = dconf_changes() {
        if !read() {
            return;
        }
        for (prefix, keys) in changes {
            if notify_touches(&prefix, &keys, path) && !read() {
                return;
            }
        }
        return;
    }
    let _ = path;
    read();
}

/// dconf's `Notify` signals on the session bus (any database: GSettings
/// subscribes to each writable one of its profile), as (prefix, changes).
#[cfg(feature = "gnome")]
fn dconf_changes() -> Option<impl Iterator<Item = (String, Vec<String>)>> {
    use zbus::blocking::{Connection, MessageIterator};
    let conn = Connection::session().ok()?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("ca.desrt.dconf.Writer")
        .ok()?
        .member("Notify")
        .ok()?
        .build();
    let iter = MessageIterator::for_match_rule(rule, &conn, None).ok()?;
    Some(iter.filter_map(move |m| {
        // (the connection lives as long as the iterator)
        let _ = &conn;
        let m = m.ok()?;
        let (prefix, changes, _tag): (String, Vec<String>, String) = m.body().deserialize().ok()?;
        Some((prefix, changes))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn values_parse_as_gsettings_2_88_printed_them() {
        // each line is what `gsettings get` printed (GLib 2.88, a dconf
        // backend) after `gsettings set` of the value in the comment
        let cases: &[(&str, Option<Vec<String>>)] = &[
            ("@as []", strs(&[])),
            ("['remote-viewer']", strs(&["remote-viewer"])),
            ("['!testapp', 'virt-*']", strs(&["!testapp", "virt-*"])),
            // ["it's"]
            ("[\"it's\"]", strs(&["it's"])),
            // ['say "hi"']
            ("['say \"hi\"']", strs(&["say \"hi\""])),
            // ['both \' and "']
            ("[\"both ' and \\\"\"]", strs(&["both ' and \""])),
            // ['back\\slash']
            ("['back\\\\slash']", strs(&["back\\slash"])),
            (
                "['tab\\there', 'nl\\nhere', 'bell\\a', 'ctl\\u0001', 'del\\u007f']",
                strs(&[
                    "tab\there",
                    "nl\nhere",
                    "bell\u{7}",
                    "ctl\u{1}",
                    "del\u{7f}",
                ]),
            ),
            (
                "['é', '日本', '😀', 'nbsp\u{a0}', 'zw\\u200b', 'astral😀']",
                strs(&["é", "日本", "😀", "nbsp\u{a0}", "zw\u{200b}", "astral😀"]),
            ),
            (
                "['', '!', '!!x', 'a,b', ' sp ']",
                strs(&["", "!", "!!x", "a,b", " sp "]),
            ),
            // the rest of g_variant_print's escapes
            (
                "['\\b\\f\\r\\v', '\\U0001f600']",
                strs(&["\u{8}\u{c}\r\u{b}", "😀"]),
            ),
            // whitespace around (gsettings ends with a newline)
            ("  [ 'a' ,'b' ]\n", strs(&["a", "b"])),
            ("[]", strs(&[])),
        ];
        for (text, want) in cases {
            assert_eq!(&parse_strv(text), want, "{text:?}");
        }
    }

    #[test]
    fn anything_else_is_not_a_value() {
        for text in [
            "",
            "@as",
            "['a'",
            "'a'",
            "['a' 'b']",
            "['a',]",
            "['a'] x",
            "[a]",
            "['a\"]",
            "['\\q']",
            "['\\u12']",
            "['\\u12g4']",
            "['\\ud800']",
            "['\\U00110000']",
            "[\"it's']",
            "true",
            "@as ['a'",
        ] {
            assert_eq!(parse_strv(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_notify_covers_the_key_or_a_directory_above_it() {
        let key = "/org/gnome/mutter/wayland/xwayland-grab-access-rules";
        let ch = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // gsettings set: prefix = the key, changes = [""] (measured)
        assert!(notify_touches(key, &ch(&[""]), key));
        // dconf reset -f /org/gnome/mutter/: the directory (measured)
        assert!(notify_touches("/org/gnome/mutter/", &ch(&[""]), key));
        assert!(notify_touches("/", &ch(&[""]), key));
        // several keys at once: a common prefix and the relative paths
        assert!(notify_touches(
            "/org/gnome/mutter/",
            &ch(&["wayland/xwayland-grab-access-rules", "overlay-key"]),
            key
        ));
        assert!(notify_touches(
            "/org/gnome/mutter/",
            &ch(&["wayland/"]),
            key
        ));
        // other keys, a key whose name only starts like it, another directory
        assert!(!notify_touches(
            "/org/gnome/mutter/wayland/xwayland-allow-grabs",
            &ch(&[""]),
            key
        ));
        assert!(!notify_touches(
            "/org/gnome/mutter/wayland/xwayland-grab-access-rules-old",
            &ch(&[""]),
            key
        ));
        assert!(!notify_touches(
            "/org/gnome/mutter/wayland/xwayland-grab-access",
            &ch(&[""]),
            key
        ));
        assert!(!notify_touches("/org/gnome/desktop/", &ch(&[""]), key));
        assert!(!notify_touches(
            "/org/gnome/mutter/",
            &ch(&["overlay-key", "wayland/other"]),
            key
        ));
        // no changes listed: the prefix itself
        assert!(notify_touches(key, &[], key));
    }

    #[test]
    fn schema_dirs_follow_gsettings_priority() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let p = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        // a desktop session's usual environment
        assert_eq!(
            schema_dirs_in(env(&[
                ("HOME", "/home/u"),
                (
                    "XDG_DATA_DIRS",
                    "/usr/share/ubuntu:/usr/local/share/:/usr/share/"
                )
            ])),
            p(&[
                "/home/u/.local/share/glib-2.0/schemas",
                "/usr/share/ubuntu/glib-2.0/schemas",
                "/usr/local/share/glib-2.0/schemas",
                "/usr/share/glib-2.0/schemas",
            ])
        );
        // GLib's defaults; GSETTINGS_SCHEMA_DIR first
        assert_eq!(
            schema_dirs_in(env(&[
                ("GSETTINGS_SCHEMA_DIR", "/opt/a:/opt/b"),
                ("XDG_DATA_HOME", "/d"),
                ("XDG_DATA_DIRS", "")
            ])),
            p(&[
                "/opt/a",
                "/opt/b",
                "/d/glib-2.0/schemas",
                "/usr/local/share/glib-2.0/schemas",
                "/usr/share/glib-2.0/schemas",
            ])
        );
        assert_eq!(
            schema_dirs_in(env(&[])),
            p(&[
                "/usr/local/share/glib-2.0/schemas",
                "/usr/share/glib-2.0/schemas"
            ])
        );
    }
}
