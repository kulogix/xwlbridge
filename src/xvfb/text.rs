//! The title of a shown X window, made from its X properties as mutter makes
//! the title of an X window on GNOME's own Xwayland (`x11/window-props.c`:
//! `reload_net_wm_name`, `reload_wm_name` and `set_title_text`; `x11/xprops.c`
//! for how each property is read), within what one Wayland request can carry.

use crate::util::wire;

/// mutter's `MAX_TITLE_LENGTH` (`x11/window-props.c:525`).
pub const MAX_TITLE_LENGTH: usize = 512;

/// How much of a title property is read, in 32-bit units: 4096 bytes, more
/// than the 4083 bytes `xdg_toplevel.set_title` can carry (`wire::SET_TITLE`)
/// whether the bytes are UTF-8 or Latin-1.
pub const TITLE_LONGS: u32 = 1024;

/// What a GetProperty of a title property returned.
#[derive(Clone, Debug, Default)]
pub struct Prop {
    /// Whether the property exists with the type that was asked for (or with
    /// any type, for WM_NAME) and format 8.
    pub present: bool,
    /// The bytes read.
    pub value: Vec<u8>,
    /// Whether more bytes followed what was read (`bytes_after` > 0).
    pub more: bool,
}

/// The window's title from `_NET_WM_NAME` (read as `UTF8_STRING`) and
/// `WM_NAME` (any type), as mutter has it:
/// - `_NET_WM_NAME` is the title when it is present and valid UTF-8 with no
///   NUL in it, even when it is empty (`utf8_string_from_results`:
///   `g_utf8_validate` with a length, which also fails on a NUL). Otherwise
///   WM_NAME is (`reload_net_wm_name`, then `reload_wm_name`).
/// - WM_NAME is read up to its first NUL (`XmbTextPropertyToTextList` returns
///   one string per NUL-separated segment, and `text_property_to_utf8` takes
///   the first), as ISO Latin-1, the encoding of `STRING`.
/// - The title is cut as `set_title_text` cuts it ([`mutter_cut`]).
/// - Then to the 4083 bytes the request can carry, at a character boundary:
///   the one place a shown window's title can differ from GNOME's own, for a
///   title mutter keeps longer than that (it reads and keeps any length, and
///   one Wayland request cannot be longer than 4096 bytes).
///
/// A property longer than what was read ends where the read ended; a UTF-8
/// character split by that end is dropped.
pub fn title(net_wm_name: Prop, wm_name: impl FnOnce() -> Prop) -> String {
    let title = net_wm_name_text(&net_wm_name)
        .map(str::to_owned)
        .unwrap_or_else(|| wm_name_text(wm_name()));
    let mut title = mutter_cut(title);
    title.truncate(wire::text(&title, wire::SET_TITLE).len());
    title
}

/// `_NET_WM_NAME`'s text, or `None` when mutter would not use it.
fn net_wm_name_text(p: &Prop) -> Option<&str> {
    if !p.present || p.value.contains(&0) {
        return None;
    }
    match std::str::from_utf8(&p.value) {
        Ok(s) => Some(s),
        // only the read cut the last character: the property goes on
        Err(e) if p.more && e.error_len().is_none() => {
            Some(std::str::from_utf8(&p.value[..e.valid_up_to()]).ok()?)
        }
        Err(_) => None,
    }
}

/// WM_NAME's text: its first NUL-separated string, as Latin-1.
fn wm_name_text(p: Prop) -> String {
    if !p.present {
        return String::new();
    }
    let first = p.value.split(|&b| b == 0).next().unwrap_or_default();
    first.iter().map(|&b| char::from(b)).collect()
}

/// `title` as `set_title_text` leaves it: cut to `MAX_TITLE_LENGTH`
/// characters (`meta_g_utf8_strndup`) when `g_utf8_strlen (title,
/// MAX_TITLE_LENGTH + 1)` is more than `MAX_TITLE_LENGTH`, else whole.
/// `g_utf8_strlen`'s limit is in bytes, so this counts the characters that end
/// within the first 513 bytes: only a title that begins with 513 ASCII
/// characters is cut (to 512), and any other is kept whole, however long. On
/// GNOME 50.1 (mutter 50.1) a 600-character ASCII title shows 512 characters,
/// and 4096 'é' or 1366 '日' show all of them.
fn mutter_cut(mut title: String) -> String {
    if g_utf8_strlen(&title, MAX_TITLE_LENGTH + 1) > MAX_TITLE_LENGTH
        && let Some((at, _)) = title.char_indices().nth(MAX_TITLE_LENGTH)
    {
        title.truncate(at);
    }
    title
}

/// GLib's `g_utf8_strlen (p, max)` for `max` > 0: the characters that end
/// within the first `max` bytes ("partial characters are not counted").
fn g_utf8_strlen(s: &str, max: usize) -> usize {
    s.char_indices()
        .take_while(|&(at, c)| at + c.len_utf8() <= max)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(value: &[u8]) -> Prop {
        Prop {
            present: true,
            value: value.to_vec(),
            more: false,
        }
    }

    /// The first `value.len()` bytes of a longer property.
    fn head(value: &[u8]) -> Prop {
        Prop {
            more: true,
            ..prop(value)
        }
    }

    fn absent() -> Prop {
        Prop::default()
    }

    fn unused() -> Prop {
        panic!("WM_NAME is not needed")
    }

    #[test]
    fn a_4096_byte_latin1_wm_name_is_kept_up_to_what_the_request_can_carry() {
        // 4096 bytes of 'é' (0xe9) are 8192 bytes of UTF-8, twice what one
        // request can carry: this title ended every shown window. mutter keeps
        // all 4096 characters (its 512 limit counts bytes, see mutter_cut); the
        // request carries 2041 of them (4082 bytes)
        let t = title(absent(), || prop(&[0xe9; 4096]));
        assert_eq!(t, "\u{e9}".repeat(2041));
        assert_eq!(t.len(), 4082);
        assert!(t.len() <= wire::SET_TITLE);
    }

    #[test]
    fn a_net_wm_name_longer_than_the_read_is_kept_up_to_what_the_request_can_carry() {
        // 1365 x 3 bytes, then the read ends inside a character
        let mut v = "日".repeat(1365).into_bytes();
        v.push(0xe6);
        let t = title(head(&v), unused);
        assert_eq!(t, "日".repeat(1361));
        assert_eq!(t.len(), 4083);
        // 4-byte characters
        let t = title(prop("😀".repeat(1024).as_bytes()), unused);
        assert_eq!(t, "😀".repeat(1020));
    }

    #[test]
    fn a_title_that_begins_with_513_ascii_characters_is_cut_to_512() {
        let x = |n| "x".repeat(n);
        assert_eq!(title(prop(x(512).as_bytes()), unused), x(512));
        assert_eq!(title(prop(x(513).as_bytes()), unused), x(512));
        assert_eq!(title(absent(), || prop(x(600).as_bytes())), x(512));
        assert_eq!(title(prop(x(5000).as_bytes()), unused), x(512));
        // ASCII then anything: still the first 513 bytes decide
        let t = format!("{}{}", x(513), "日".repeat(100));
        assert_eq!(title(prop(t.as_bytes()), unused), x(512));
        assert_eq!(title(prop(b"xterm"), unused), "xterm");
    }

    #[test]
    fn a_title_with_any_other_character_in_its_first_513_bytes_is_kept_whole() {
        // 600 characters, 1200 bytes: mutter counts 256 characters in 513 bytes
        let cyrillic = "ж".repeat(600);
        assert_eq!(title(prop(cyrillic.as_bytes()), unused), cyrillic);
        // one 'é' among 599 ASCII characters
        let mixed = format!("{}é{}", "x".repeat(300), "x".repeat(299));
        assert_eq!(title(prop(mixed.as_bytes()), unused), mixed);
        assert_eq!(mixed.chars().count(), 600);
    }

    #[test]
    fn g_utf8_strlen_counts_whole_characters_within_max_bytes() {
        assert_eq!(g_utf8_strlen("abc", 513), 3);
        assert_eq!(g_utf8_strlen(&"x".repeat(600), 513), 513);
        assert_eq!(g_utf8_strlen(&"é".repeat(600), 513), 256);
        assert_eq!(g_utf8_strlen(&"日".repeat(600), 513), 171);
        assert_eq!(g_utf8_strlen("日", 2), 0);
        assert_eq!(g_utf8_strlen("", 513), 0);
    }

    #[test]
    fn wm_name_ends_at_its_first_nul() {
        // a NUL inside a string request panicked the reverse thread
        assert_eq!(title(absent(), || prop(b"first\0second")), "first");
        assert_eq!(title(absent(), || prop(b"\0second")), "");
        assert_eq!(title(absent(), || prop(b"Gr\xfc\xdfe")), "Grüße");
    }

    #[test]
    fn net_wm_name_with_a_nul_or_bad_utf8_gives_way_to_wm_name() {
        let wm = || prop(b"from WM_NAME");
        assert_eq!(title(prop(b"a\0b"), wm), "from WM_NAME");
        assert_eq!(title(prop(b"Gr\xfc\xdfe"), wm), "from WM_NAME");
        // a character cut by the end of the read is fine only when more follows
        assert_eq!(title(prop(b"ab\xe6\x97"), wm), "from WM_NAME");
        assert_eq!(title(head(b"ab\xe6\x97"), wm), "ab");
        // a bad byte before the end is bad whatever follows
        assert_eq!(title(head(b"a\xffb"), wm), "from WM_NAME");
        assert_eq!(title(head(b"a\0b"), wm), "from WM_NAME");
    }

    #[test]
    fn an_empty_net_wm_name_is_a_title() {
        let wm = || prop(b"from WM_NAME");
        assert_eq!(title(prop(b""), wm), "");
        assert_eq!(title(absent(), wm), "from WM_NAME");
        assert_eq!(title(absent(), absent), "");
    }
}
