//! The title of a shown X window, made from its X properties as mutter makes
//! the title of an X window on GNOME's own Xwayland (`x11/window-props.c`:
//! `reload_net_wm_name`, `reload_wm_name` and `set_title_text`). The sender
//! then cuts it to what one Wayland request can carry.

use std::sync::OnceLock;

/// mutter's `MAX_TITLE_LENGTH` (`x11/window-props.c`).
pub const MAX_TITLE_LENGTH: usize = 512;

/// How much of a title property is read, in 32-bit units: 4096 bytes, as
/// mutter reads it. 512 characters may take at most 2048 bytes, so this is
/// more than enough for a title that is sent on.
pub const TITLE_LONGS: u32 = 1024;

/// What a GetProperty of a title property returned.
#[derive(Clone, Debug, Default)]
pub struct Prop {
    /// Whether the property exists with format 8.
    pub present: bool,
    /// The bytes read.
    pub value: Vec<u8>,
    /// Whether more bytes followed what was read (`bytes_after` > 0).
    pub more: bool,
}

/// Decodes a title property by its X type, as mutter's
/// `text_property_to_utf8` does:
/// - `STRING` is ISO Latin-1;
/// - `UTF8_STRING` is UTF-8, invalid sequences replaced (`U+FFFD`);
/// - `COMPOUND_TEXT` is ISO 2022 compound text: ASCII and ISO-8859-1
///   segments (`ESC ( B`, `ESC - A`), other ISO-8859-1-like 96-character
///   designations, and `ESC % G` ... `ESC % @` UTF-8 segments. A segment in
///   a character set this does not know is dropped;
/// - any other type has no text (an empty title).
///
/// A NUL byte is dropped wherever it appears: a title travels as a Wayland
/// C string, where it would end the string (or panic the sender).
pub fn decode_wm_name(type_atom_name: &[u8], bytes: &[u8]) -> String {
    let text = match type_atom_name {
        b"STRING" => bytes.iter().map(|&b| char::from(b)).collect(),
        b"UTF8_STRING" => String::from_utf8_lossy(bytes).into_owned(),
        b"COMPOUND_TEXT" => compound_text(bytes),
        _ => String::new(),
    };
    text.chars().filter(|&c| c != '\0').collect()
}

/// `s` cut to its first `max` characters.
pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => s[..at].to_owned(),
        None => s.to_owned(),
    }
}

/// mutter's `set_title_text` cut (`x11/window-props.c`): it counts the
/// characters in the first 513 *bytes* of `s` (`g_utf8_strlen (title, 513)`)
/// and, only when that is more than `MAX_TITLE_LENGTH`, cuts `s` to its
/// first 512 characters. A multi-byte title is therefore kept whole however
/// long it is; the request-size guard cuts it later, as far as one Wayland
/// request carries it.
pub fn mutter_title(s: &str) -> String {
    let end = s.len().min(MAX_TITLE_LENGTH + 1);
    let prefix = &s.as_bytes()[..end];
    let complete = match std::str::from_utf8(prefix) {
        Ok(p) => p,
        Err(e) => std::str::from_utf8(&prefix[..e.valid_up_to()]).unwrap_or_default(),
    };
    if complete.chars().count() > MAX_TITLE_LENGTH {
        truncate_chars(s, MAX_TITLE_LENGTH)
    } else {
        s.to_owned()
    }
}

/// This host's name, as `gethostname` gives it (empty when it cannot).
pub fn local_hostname() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is writable for its length
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
            return String::new();
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    })
    .as_str()
}

/// The host named by `WM_CLIENT_MACHINE` when it is another machine than
/// this one, for mutter's " (on HOST)" suffix: `None` for this host, a
/// hostname's short form, `localhost`, an empty property, or no property.
/// The comparison is case-insensitive.
pub fn remote_host(machine: &[u8], local: &str) -> Option<String> {
    let machine = decode_wm_name(b"STRING", machine);
    let machine = machine.split('\0').next().unwrap_or_default().trim();
    if machine.is_empty() || same_host(machine, local) {
        return None;
    }
    // client-controlled: a host name is at most 255 bytes (HOST_NAME_MAX), so
    // the suffix can never push a title request past its budget
    Some(truncate_chars(machine, MAX_HOST_NAME_LENGTH))
}

/// The longest host name the " (on HOST)" suffix shows (POSIX HOST_NAME_MAX).
const MAX_HOST_NAME_LENGTH: usize = 255;

fn same_host(machine: &str, local: &str) -> bool {
    let machine = machine.to_ascii_lowercase();
    let local = local.to_ascii_lowercase();
    let short = |s: &str| s.split('.').next().unwrap_or(s).to_owned();
    machine == "localhost"
        || machine == "127.0.0.1"
        || machine == "::1"
        || machine == local
        || machine == short(&local)
        || short(&machine) == short(&local)
}

/// `_NET_WM_NAME`'s text, or `None` when mutter would not use it: it must be
/// present, valid UTF-8 and hold no NUL. A character split by the end of the
/// read is fine only when the property goes on.
pub fn net_wm_name_text(p: &Prop) -> Option<&str> {
    if !p.present || p.value.contains(&0) {
        return None;
    }
    match std::str::from_utf8(&p.value) {
        Ok(s) => Some(s),
        Err(e) if p.more && e.error_len().is_none() => {
            Some(std::str::from_utf8(&p.value[..e.valid_up_to()]).ok()?)
        }
        Err(_) => None,
    }
}

/// ISO 2022 compound text, as `XmbTextPropertyToTextList` reads it for
/// `COMPOUND_TEXT`: the ESC designations move the G0/G1 character sets (and
/// SO/SI move G1 into GL), and `ESC % G` switches the rest to UTF-8 until
/// `ESC % @`. Bytes in a set this does not know are dropped.
fn compound_text(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut g0 = Charset::Ascii;
    let mut g1 = Charset::Latin1;
    let mut gl = g0;
    let mut single: Option<Charset> = None;
    let mut utf8 = Vec::new();
    let mut in_utf8 = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_utf8 {
            if b == 0x1b && bytes.get(i + 1..i + 3) == Some(&b"%@"[..]) {
                out.push_str(&String::from_utf8_lossy(&utf8));
                utf8.clear();
                in_utf8 = false;
                i += 3;
            } else {
                utf8.push(b);
                i += 1;
            }
            continue;
        }
        if b == 0x1b {
            let next = bytes.get(i + 1).copied();
            match next {
                Some(b'%') if bytes.get(i + 2) == Some(&b'G') => {
                    in_utf8 = true;
                    i += 3;
                }
                Some(b'%') if bytes.get(i + 2) == Some(&b'@') => i += 3,
                // ESC ( F: G0, a 94-character set
                Some(b'(') => {
                    g0 = set94(bytes.get(i + 2).copied());
                    gl = g0;
                    i += 3;
                }
                // ESC ) * + F: G1-G3, 94-character sets
                Some(b')' | b'*' | b'+') => {
                    if next == Some(b')') {
                        g1 = set94(bytes.get(i + 2).copied());
                    }
                    i += 3;
                }
                // ESC - . / F: G1-G3, 96-character sets
                Some(b'-' | b'.' | b'/') => {
                    if next == Some(b'-') {
                        g1 = set96(bytes.get(i + 2).copied());
                    }
                    i += 3;
                }
                // ESC $ ( F and ESC $ ) * + F: G0-G3, 94x94 sets
                Some(b'$') if matches!(bytes.get(i + 2), Some(b'(' | b')' | b'*' | b'+')) => {
                    if bytes.get(i + 2) == Some(&b'(') {
                        g0 = Charset::Unknown;
                        gl = g0;
                    } else if bytes.get(i + 2) == Some(&b')') {
                        g1 = Charset::Unknown;
                    }
                    i += 4;
                }
                // ESC $ F: G0, a 94x94 set
                Some(b'$') => {
                    g0 = Charset::Unknown;
                    gl = g0;
                    i += 3;
                }
                // ESC N/O: the next character comes from G2/G3 (unknown here)
                Some(b'N' | b'O') => {
                    single = Some(Charset::Unknown);
                    i += 2;
                }
                // ESC n/o: G2/G3 into GL (unknown here)
                Some(b'n' | b'o') => {
                    g0 = Charset::Unknown;
                    gl = g0;
                    i += 2;
                }
                // any other escape: drop its two-byte sequence
                Some(_) => i += 2,
                None => i += 1,
            }
            continue;
        }
        i += 1;
        if b == 0 {
            continue;
        }
        match b {
            0x0e => {
                gl = g1;
                continue;
            }
            0x0f => {
                gl = g0;
                continue;
            }
            0x00..=0x1f => continue,
            _ => {}
        }
        let set = single.take().unwrap_or(if b < 0x80 { gl } else { g1 });
        let c = match set {
            Charset::Ascii if b < 0x80 => char::from(b),
            Charset::Ascii => continue,
            Charset::Latin1 if b >= 0x80 => char::from(b),
            // a 96-character set invoked into GL: 0x20-0x7f is its GR half
            Charset::Latin1 => char::from(b.wrapping_add(0x80)),
            Charset::Unknown => continue,
        };
        out.push(c);
    }
    if in_utf8 && !utf8.is_empty() {
        out.push_str(&String::from_utf8_lossy(&utf8));
    }
    out
}

/// A character set designated into G0-G3 by compound text.
#[derive(Clone, Copy, PartialEq)]
enum Charset {
    Ascii,
    Latin1,
    Unknown,
}

/// A 94-character G0/G1 set (`ESC ( F`, `ESC ) F`): ASCII, else unknown.
fn set94(final_byte: Option<u8>) -> Charset {
    match final_byte {
        Some(b'B') => Charset::Ascii,
        _ => Charset::Unknown,
    }
}

/// A 96-character G1 set (`ESC - F`): ISO-8859-1 for `A`, the other
/// ISO-8859 parts approximated by their Latin-1 code points, else unknown.
fn set96(final_byte: Option<u8>) -> Charset {
    match final_byte {
        Some(b'A'..=b'L') => Charset::Latin1,
        _ => Charset::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(ty: &[u8], bytes: &[u8]) -> String {
        decode_wm_name(ty, bytes)
    }

    #[test]
    fn a_string_property_is_latin1() {
        assert_eq!(decode(b"STRING", b"Gr\xfc\xdfe"), "Grüße");
        assert_eq!(decode(b"STRING", b"plain ASCII"), "plain ASCII");
    }

    #[test]
    fn a_utf8_string_property_is_utf8_and_invalid_bytes_are_replaced() {
        assert_eq!(
            decode(b"UTF8_STRING", "Grüße 日本".as_bytes()),
            "Grüße 日本"
        );
        assert_eq!(decode(b"UTF8_STRING", b"a\xffb"), "a\u{fffd}b");
    }

    #[test]
    fn compound_text_plain_ascii_is_ascii() {
        assert_eq!(decode(b"COMPOUND_TEXT", b"xterm"), "xterm");
        assert_eq!(decode(b"COMPOUND_TEXT", b"Gr\xfc\xdfe"), "Grüße");
    }

    #[test]
    fn compound_text_latin1_gr_segment_is_decoded() {
        // ESC - A puts ISO-8859-1 in G1; the GR bytes are its right half
        assert_eq!(decode(b"COMPOUND_TEXT", b"Gr\x1b-A\xfc\xdfe"), "Grüße");
        // ESC ( B restores ASCII in G0 after a Latin-1 segment
        assert_eq!(decode(b"COMPOUND_TEXT", b"\x1b-A\xfc\x1b(Bok"), "üok");
    }

    #[test]
    fn compound_text_utf8_segment_is_decoded() {
        assert_eq!(
            decode(b"COMPOUND_TEXT", b"a\x1b%G\xe6\x97\xa5\xe6\x9c\xac\x1b%@b"),
            "a日本b"
        );
    }

    #[test]
    fn compound_text_unknown_segment_is_dropped() {
        // ESC $ ( D is JIS X 0208, which this does not decode: its bytes go,
        // and ESC ( B brings ASCII back
        assert_eq!(decode(b"COMPOUND_TEXT", b"a\x1b$(D\x24\x22\x1b(Bb"), "ab");
        // an unknown 94-character G0 set drops its bytes too
        assert_eq!(decode(b"COMPOUND_TEXT", b"a\x1b(F\x21\x22\x1b(Bb"), "ab");
    }

    #[test]
    fn truncation_counts_characters_at_a_4_byte_boundary() {
        let emoji = "😀".repeat(600);
        let cut = truncate_chars(&emoji, 512);
        assert_eq!(cut.chars().count(), 512);
        assert_eq!(cut.len(), 512 * 4);
        assert_eq!(truncate_chars("abc", 512), "abc");
        assert_eq!(truncate_chars("abc", 0), "");
        // the character crossing the boundary is dropped, not split
        assert_eq!(truncate_chars("a😀b", 2), "a😀");
    }

    #[test]
    fn mutters_cut_counts_the_characters_in_the_first_513_bytes() {
        // 513 ASCII bytes already hold 513 characters: cut to 512
        assert_eq!(mutter_title(&"x".repeat(600)), "x".repeat(512));
        assert_eq!(mutter_title(&"x".repeat(513)), "x".repeat(512));
        // 512 ASCII characters are kept
        assert_eq!(mutter_title(&"x".repeat(512)), "x".repeat(512));
    }

    #[test]
    fn mutters_cut_keeps_multibyte_titles_whole() {
        // 600 Cyrillic letters: the first 513 bytes hold 256 complete
        // characters, not more than 512, so nothing is cut
        assert_eq!(mutter_title(&"ж".repeat(600)), "ж".repeat(600));
        // 300 ASCII + 300 'é': the first 513 bytes hold 300 + 106 complete
        // characters (and one partial 'é'), not more than 512
        let mixed = "x".repeat(300) + &"é".repeat(300);
        let complete = mixed
            .char_indices()
            .take_while(|&(i, c)| i + c.len_utf8() <= 513)
            .count();
        assert!(complete <= 512, "{complete}");
        assert_eq!(mutter_title(&mixed), mixed);
        // 4096 'é' (8192 bytes): the first 513 bytes hold 256 characters,
        // so the rule keeps all of them; the wire guard cuts later
        assert_eq!(mutter_title(&"é".repeat(4096)), "é".repeat(4096));
    }

    #[test]
    fn nuls_are_dropped() {
        assert_eq!(decode(b"STRING", b"a\0b"), "ab");
        assert_eq!(decode(b"UTF8_STRING", b"a\0b"), "ab");
        assert_eq!(decode(b"COMPOUND_TEXT", b"a\0b"), "ab");
    }

    #[test]
    fn other_hosts_get_a_suffix_and_this_host_does_not() {
        assert_eq!(remote_host(b"otherhost", "here"), Some("otherhost".into()));
        assert_eq!(remote_host(b"OTHERHOST", "otherhost"), None);
        assert_eq!(remote_host(b"otherhost.example", "otherhost"), None);
        assert_eq!(remote_host(b"otherhost", "otherhost.example"), None);
        assert_eq!(remote_host(b"localhost", "otherhost"), None);
        assert_eq!(remote_host(b"", "otherhost"), None);
    }

    #[test]
    fn a_client_controlled_host_name_is_capped_for_the_suffix() {
        let long = "h".repeat(5000);
        let host = remote_host(long.as_bytes(), "here").unwrap();
        assert_eq!(host.chars().count(), MAX_HOST_NAME_LENGTH);
    }
}
