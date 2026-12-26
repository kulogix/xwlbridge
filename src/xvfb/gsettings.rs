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

/// How long `gsettings` may take.
pub const GET_TIMEOUT: Duration = Duration::from_secs(5);

/// `gsettings get SCHEMA KEY`: the value in GVariant text form, or why
/// there is none (no `gsettings`, no such schema, no answer in time).
pub fn get(schema: &str, key: &str) -> Result<String, String> {
    run("gsettings", &["get", schema, key], GET_TIMEOUT)
}

/// `program args`: what it printed (trimmed) when it succeeds in time;
/// else what it printed on stderr, or how it ended.
pub fn run(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let what = || format!("{program} {}", args.join(" "));
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't run {program}: {e}"))?;
    // read both while it runs: more than a pipe's worth on either would
    // otherwise block it
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut v);
            }
            v
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let start = Instant::now();
    let waited = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(None) => {
                break Err(format!(
                    "{} did not answer in {} ms",
                    what(),
                    timeout.as_millis()
                ));
            }
            Err(e) => break Err(format!("{}: {e}", what())),
        }
    };
    if waited.is_err() {
        // (no zombie, and the pipes close so the readers end)
        let _ = child.kill();
        let _ = child.wait();
    }
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    let status = waited?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let err = err.trim();
        return Err(if err.is_empty() {
            format!("{}: {status}", what())
        } else {
            err.to_owned()
        });
    }
    String::from_utf8(out)
        .map(|s| s.trim().to_owned())
        .map_err(|_| format!("{program} printed invalid UTF-8"))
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
/// true. The first read comes before anything that may wait on the session
/// bus; once subscribed, `read` runs again, so no change between the two is
/// missed. Without the session bus, or in a build without the `gnome`
/// feature (no D-Bus client): that first read alone.
pub fn follow(path: &str, read: impl FnMut() -> bool) {
    #[cfg(feature = "gnome")]
    follow_with(path, read, dconf_changes);
    #[cfg(not(feature = "gnome"))]
    follow_with(path, read, |_| {
        None::<std::iter::Empty<(String, Vec<String>)>>
    });
}

/// [`follow`] with `subscribe(dir)` for dconf's `Notify` signals (prefix,
/// changes) of the key's directory, None when there are none to have.
fn follow_with<I: Iterator<Item = (String, Vec<String>)>>(
    path: &str,
    mut read: impl FnMut() -> bool,
    subscribe: impl FnOnce(&str) -> Option<I>,
) {
    if !read() {
        return;
    }
    let Some(changes) = notify_dir(path).and_then(subscribe) else {
        return;
    };
    if !read() {
        return;
    }
    for (prefix, keys) in changes {
        if notify_touches(&prefix, &keys, path) && !read() {
            return;
        }
    }
}

/// The dconf directory holding the key at `path` (with its trailing `/`),
/// the `arg0path` GSettings watches a schema's keys with; None for a path
/// that a match rule could not quote.
fn notify_dir(path: &str) -> Option<&str> {
    let dir = &path[..=path.rfind('/')?];
    (dir.starts_with('/') && !dir.contains(['\'', '\\', ','])).then_some(dir)
}

/// The match rule for dconf's `Notify` signals that may cover the keys in
/// `dir`: any database (GSettings subscribes to each writable one of its
/// profile), and an `arg0path` that the bus matches both ways, so a change
/// of a key in `dir`, of `dir` itself or of a directory above it (`dconf
/// reset -f`) is sent, and nothing else.
#[cfg_attr(not(feature = "gnome"), allow(dead_code))]
fn notify_rule(dir: &str) -> String {
    format!("type='signal',interface='ca.desrt.dconf.Writer',member='Notify',arg0path='{dir}'")
}

/// dconf's `Notify` signals on the session bus that [`notify_rule`] lets
/// through, as (prefix, changes).
#[cfg(feature = "gnome")]
fn dconf_changes(dir: &str) -> Option<impl Iterator<Item = (String, Vec<String>)> + use<>> {
    use zbus::blocking::{Connection, MessageIterator};
    let conn = Connection::session().ok()?;
    // everything the bus sends this connection, from before the match is
    // added on, so no Notify after it is missed (the rule is the only one,
    // so the bus sends little else)
    let iter = MessageIterator::from(&conn);
    // the rule as text: zbus's MatchRule takes an arg0path only as an object
    // path (no trailing '/') and compares it with the argument as one, while
    // dconf's prefix is a string
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "AddMatch",
        &(notify_rule(dir).as_str(),),
    )
    .ok()?;
    Some(iter.filter_map(move |m| {
        // (the connection lives as long as the iterator)
        let _ = &conn;
        let m = m.ok()?;
        let h = m.header();
        if h.message_type() != zbus::message::Type::Signal
            || h.interface()?.as_str() != "ca.desrt.dconf.Writer"
            || h.member()?.as_str() != "Notify"
        {
            return None;
        }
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
    fn a_child_is_read_whole_and_never_left_behind() {
        let sh = |script: &str, timeout_ms: u64| {
            let t = Instant::now();
            let r = run("sh", &["-c", script], Duration::from_millis(timeout_ms));
            (r, t.elapsed())
        };
        // more than a pipe holds on each stream, then success or failure:
        // read while it runs, so no wait for the timeout
        let (r, took) = sh(
            "head -c 300000 /dev/zero | tr '\\0' e >&2; printf \"['a']\\n\"",
            20_000,
        );
        assert_eq!(r.as_deref(), Ok("['a']"));
        assert!(took < Duration::from_secs(10), "{took:?}");
        let (r, took) = sh(
            "head -c 300000 /dev/zero | tr '\\0' o; echo No such schema >&2; exit 1",
            20_000,
        );
        assert_eq!(r, Err("No such schema".to_owned()));
        assert!(took < Duration::from_secs(10), "{took:?}");
        let (r, _) = sh("head -c 300000 /dev/zero | tr '\\0' e >&2; exit 1", 20_000);
        assert_eq!(r.map_err(|e| e.len()), Err(300_000));
        // failure without a word
        let (r, _) = sh("exit 3", 20_000);
        let e = r.unwrap_err();
        assert!(e.starts_with("sh -c exit 3: ") && e.contains('3'), "{e}");
        // no answer in time: killed and reaped, the readers end with it
        let (r, took) = sh("exec sleep 30", 300);
        assert_eq!(
            r,
            Err("sh -c exec sleep 30 did not answer in 300 ms".to_owned())
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        // not there at all
        let r = run("/nonexistent/gsettings", &[], Duration::from_secs(1));
        assert!(
            r.unwrap_err()
                .starts_with("can't run /nonexistent/gsettings: ")
        );
        // not UTF-8
        let (r, _) = sh("printf '\\377'", 20_000);
        assert_eq!(r, Err("sh printed invalid UTF-8".to_owned()));
    }

    #[test]
    fn the_value_is_read_first_then_once_subscribed_then_at_each_change() {
        let key = "/org/gnome/mutter/wayland/xwayland-grab-access-rules";
        let log = std::cell::RefCell::new(Vec::<String>::new());
        let note = |what: &str| log.borrow_mut().push(what.to_owned());
        let notifies = |v: &[(&str, &[&str])]| {
            v.iter()
                .map(|(p, c)| (p.to_string(), c.iter().map(|s| s.to_string()).collect()))
                .collect::<Vec<(String, Vec<String>)>>()
                .into_iter()
        };
        let none = || None::<std::vec::IntoIter<(String, Vec<String>)>>;
        // no session bus: the first read alone, and it comes first
        follow_with(
            key,
            || {
                note("read");
                true
            },
            |dir| {
                note(&format!("subscribe {dir}"));
                none()
            },
        );
        assert_eq!(
            *log.borrow(),
            ["read", "subscribe /org/gnome/mutter/wayland/"]
        );
        // subscribed: read again, then once per Notify that covers the key
        log.borrow_mut().clear();
        follow_with(
            key,
            || {
                note("read");
                true
            },
            |dir| {
                note(&format!("subscribe {dir}"));
                Some(notifies(&[
                    (key, &[""]),
                    ("/org/gnome/mutter/wayland/xwayland-allow-grabs", &[""]),
                    ("/org/gnome/mutter/", &["wayland/"]),
                ]))
            },
        );
        assert_eq!(
            *log.borrow(),
            [
                "read",
                "subscribe /org/gnome/mutter/wayland/",
                "read",
                "read",
                "read"
            ]
        );
        // the reader gone: no subscription after a first read that says so,
        // nothing after the second
        log.borrow_mut().clear();
        follow_with(
            key,
            || {
                note("read");
                false
            },
            |_| {
                note("subscribe");
                none()
            },
        );
        assert_eq!(*log.borrow(), ["read"]);
        let mut n = 0;
        follow_with(
            key,
            || {
                n += 1;
                n < 2
            },
            |_| Some(notifies(&[(key, &[""]), (key, &[""])])),
        );
        assert_eq!(n, 2);
    }

    #[test]
    fn the_match_rule_watches_the_keys_directory_as_gsettings_does() {
        let key = "/org/gnome/mutter/wayland/xwayland-grab-access-rules";
        assert_eq!(notify_dir(key), Some("/org/gnome/mutter/wayland/"));
        assert_eq!(
            notify_rule("/org/gnome/mutter/wayland/"),
            "type='signal',interface='ca.desrt.dconf.Writer',member='Notify',\
             arg0path='/org/gnome/mutter/wayland/'"
        );
        assert_eq!(notify_dir("/top"), Some("/"));
        // nothing a rule could not quote, nothing relative
        for bad in ["no-slash", "rel/key", "/it's/key", "/a,b/key", "/a\\b/key"] {
            assert_eq!(notify_dir(bad), None, "{bad:?}");
        }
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
