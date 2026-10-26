//! Strings on a Wayland connection. Every string argument the bridge sends
//! goes through here, so that no request can end its connection.
//!
//! - libwayland-server refuses a message longer than 4096 bytes: GNOME 50.1
//!   (libwayland 1.24) answers it with the protocol error "message length 8208
//!   exceeds 4096" on `wl_display`, which closes the client's connection;
//!   libwayland 1.22 (GNOME 46) cannot even buffer it and drops the client.
//!   Only GNOME 48 (libwayland 1.23, whose buffer mutter raises to 1 MiB) took
//!   it, so 4096 bytes is the limit to keep.
//!   wayland-client does not stop such a request: its pure-Rust backend
//!   (wayland-backend 0.3.15) buffers without a limit since 0.3.12 and sends it
//!   whole. Every object on the connection is then gone: under
//!   `-showwindows` every shown window, because one connection carries them
//!   all.
//! - A string travels as a C string, and the generated request methods build
//!   it with `CString::new(..).unwrap()`, so a NUL inside one panics the
//!   thread that sends it.
//!
//! So a text (a title, an app id) is cut at its first NUL and then to the
//! bytes that fit, at a character boundary ([`text`]). An identifier (a mime
//! type, a token, a tag) means something else once it is cut, so it is sent
//! whole or not at all ([`ident`]). `clippy.toml` forbids calling the
//! requests that carry a string anywhere but in their guarded senders.

/// The largest message a Wayland compositor takes, in bytes, the 8-byte
/// header included: libwayland-server's limit (also wayland-backend's
/// `MAX_BYTES_OUT` and the default buffer of its server, `xvfb::wlhost`).
pub const MAX_MESSAGE: usize = 4096;

/// The longest string, in bytes and without its NUL, that a request with one
/// string argument can carry when its other arguments take `others` bytes on
/// the wire: 4 for each integer, fixed, object or new id. An fd takes none,
/// because fds travel beside the bytes.
pub const fn max_str(others: usize) -> usize {
    // the 8-byte header, the other arguments and the string's 4-byte length,
    // then the string and its NUL, padded to a multiple of 4
    (MAX_MESSAGE - 8 - others - 4) / 4 * 4 - 1
}

/// `xdg_toplevel.set_title(title)`.
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))] // -showwindows' only
pub const SET_TITLE: usize = max_str(0);
/// `xdg_toplevel.set_app_id(app_id)`.
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))] // -showwindows' only
pub const SET_APP_ID: usize = max_str(0);
/// `xdg_toplevel_tag_manager_v1.set_toplevel_tag(toplevel, tag)`.
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))] // -showwindows' only
pub const SET_TOPLEVEL_TAG: usize = max_str(4);
/// A data source's `offer(mime_type)` (`wl_data_source`, ext and wlr data
/// control).
pub const OFFER: usize = max_str(0);
/// A data offer's `receive(mime_type, fd)` (`wl_data_offer`, ext and wlr data
/// control).
pub const RECEIVE: usize = max_str(0);
/// `wl_data_offer.accept(serial, mime_type)`.
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))] // -showwindows' only
pub const ACCEPT: usize = max_str(4);

/// `s` as a text argument of at most `max` bytes: up to its first NUL (where
/// the receiver's C string ends anyway), then cut at the last character
/// boundary that fits.
#[cfg_attr(not(feature = "xvfb"), allow(dead_code))] // -showwindows' only
pub fn text(s: &str, max: usize) -> &str {
    let s = s.split('\0').next().unwrap_or_default();
    &s[..s.floor_char_boundary(max)]
}

/// `s` as an identifier argument of at most `max` bytes: as it is, or `None`
/// when it cannot be sent whole (it is longer, or it holds a NUL).
pub fn ident(s: &str, max: usize) -> Option<&str> {
    (s.len() <= max && !s.contains('\0')).then_some(s)
}

/// A client connection to nobody, on the real backend, with a toplevel and a
/// tag manager made on the client's side: what the requests put on the wire,
/// and whether the connection is still alive, for the senders' tests.
#[cfg(test)]
pub(crate) mod testkit {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    use wayland_client::protocol::{wl_compositor, wl_registry, wl_surface};
    use wayland_client::{Connection, EventQueue, Proxy as _, delegate_noop};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
    use wayland_protocols::xdg::toplevel_tag::v1::client::xdg_toplevel_tag_manager_v1;

    pub(crate) struct Client;
    delegate_noop!(Client: ignore wl_registry::WlRegistry);
    delegate_noop!(Client: ignore wl_compositor::WlCompositor);
    delegate_noop!(Client: ignore wl_surface::WlSurface);
    delegate_noop!(Client: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(Client: ignore xdg_surface::XdgSurface);
    delegate_noop!(Client: ignore xdg_toplevel::XdgToplevel);
    delegate_noop!(Client: ignore xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1);

    pub(crate) struct Wire {
        pub conn: Connection,
        /// The compositor's end of the socket.
        server: UnixStream,
        _queue: EventQueue<Client>,
        _surface: wl_surface::WlSurface,
        pub toplevel: xdg_toplevel::XdgToplevel,
        pub tags: xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1,
    }

    impl Wire {
        pub(crate) fn new() -> Wire {
            let (client, server) = UnixStream::pair().unwrap();
            server.set_nonblocking(true).unwrap();
            let conn = Connection::from_socket(client).unwrap();
            let queue = conn.new_event_queue::<Client>();
            let qh = queue.handle();
            // every object is made on the client's side: no compositor needed
            let registry = conn.display().get_registry(&qh, ());
            let compositor = registry.bind::<wl_compositor::WlCompositor, _, _>(1, 1, &qh, ());
            let wm_base = registry.bind::<xdg_wm_base::XdgWmBase, _, _>(2, 1, &qh, ());
            let tags = registry.bind::<xdg_toplevel_tag_manager_v1::XdgToplevelTagManagerV1, _, _>(
                3,
                1,
                &qh,
                (),
            );
            let surface = compositor.create_surface(&qh, ());
            let toplevel = wm_base
                .get_xdg_surface(&surface, &qh, ())
                .get_toplevel(&qh, ());
            let mut w = Wire {
                conn,
                server,
                _queue: queue,
                _surface: surface,
                toplevel,
                tags,
            };
            assert_eq!(w.sent().len(), 7, "the setup's requests");
            w
        }

        /// Flushes, and returns the messages that reached the compositor
        /// since the last call, as (sender id, opcode, size in bytes), or
        /// panics if the connection is dead.
        pub(crate) fn sent(&mut self) -> Vec<(u32, u16, usize)> {
            self.conn.flush().expect("the connection is alive");
            let mut all = Vec::new();
            let mut buf = [0u8; 65536];
            loop {
                match self.server.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => all.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("read: {e}"),
                }
            }
            let mut out = Vec::new();
            let mut at = 0;
            while at + 8 <= all.len() {
                let id = u32::from_ne_bytes(all[at..at + 4].try_into().unwrap());
                let word = u32::from_ne_bytes(all[at + 4..at + 8].try_into().unwrap());
                let size = (word >> 16) as usize;
                out.push((id, (word & 0xffff) as u16, size));
                at += size;
            }
            assert_eq!(at, all.len(), "whole messages");
            out
        }

        /// The toplevel's and the tag manager's protocol ids.
        pub(crate) fn ids(&self) -> (u32, u32) {
            (
                self.toplevel.id().protocol_id(),
                self.tags.id().protocol_id(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::Wire;
    use super::*;

    #[test]
    fn a_text_is_cut_at_its_first_nul_and_at_a_character_boundary() {
        assert_eq!(text("abc", 2), "ab");
        assert_eq!(text("abc", 3), "abc");
        // 'é' is 2 bytes: 5 bytes hold two of them, not two and a half
        assert_eq!(text("ééé", 5), "éé");
        assert_eq!(text("日本", 5), "日");
        assert_eq!(text("日本", 2), "");
        // a NUL ends the string, as it does for the receiver's C string
        assert_eq!(text("Gr\u{e4}\0sse", 100), "Gr\u{e4}");
        assert_eq!(text("\0abc", 100), "");
        assert_eq!(text("", 0), "");
        let long = "\u{e9}".repeat(4096);
        assert_eq!(text(&long, SET_TITLE), "\u{e9}".repeat(SET_TITLE / 2));
    }

    #[test]
    fn an_identifier_is_sent_whole_or_not_at_all() {
        assert_eq!(ident("text/plain", OFFER), Some("text/plain"));
        assert_eq!(ident("text/plain", 9), None);
        assert_eq!(ident("text/pl\0ain", OFFER), None);
        let longest = "x".repeat(RECEIVE);
        assert_eq!(ident(&longest, RECEIVE), Some(longest.as_str()));
        assert_eq!(ident(&format!("{longest}x"), RECEIVE), None);
    }

    #[test]
    fn the_bounds_follow_the_wire_format() {
        // header 8 + length 4 + 4083 bytes and the NUL = 4096
        assert_eq!(SET_TITLE, 4083);
        assert_eq!(SET_APP_ID, 4083);
        assert_eq!(OFFER, 4083);
        assert_eq!(RECEIVE, 4083);
        // the toplevel's object id takes 4 more, as does accept's serial
        assert_eq!(SET_TOPLEVEL_TAG, 4079);
        assert_eq!(ACCEPT, 4079);
        for others in [0, 4, 8, 12] {
            let n = max_str(others);
            let padded = |len: usize| (len + 1).div_ceil(4) * 4;
            assert!(8 + others + 4 + padded(n) <= MAX_MESSAGE);
            assert!(8 + others + 4 + padded(n + 1) > MAX_MESSAGE);
        }
    }

    /// Requests of exactly `MAX_MESSAGE` bytes reach the wire whole through
    /// the real backend. So does one a byte longer, which a compositor
    /// refuses by closing the connection (`xvfb::wlhost`'s test, and
    /// `contrib/gnome-shell/tests/run_titles.sh` against GNOME Shell): nothing
    /// on the client's side stops it.
    #[test]
    #[allow(clippy::disallowed_methods)] // the unguarded requests are what is measured
    fn the_bounds_fill_a_message_of_max_message_bytes_exactly() {
        let mut w = Wire::new();
        let (toplevel, tags) = w.ids();
        w.toplevel.set_title("t".repeat(SET_TITLE));
        w.toplevel.set_app_id("a".repeat(SET_APP_ID));
        w.tags
            .set_toplevel_tag(&w.toplevel, "g".repeat(SET_TOPLEVEL_TAG));
        w.toplevel.set_title("t".repeat(SET_TITLE + 1));
        assert_eq!(
            w.sent(),
            vec![
                (toplevel, 2, MAX_MESSAGE),     // set_title
                (toplevel, 3, MAX_MESSAGE),     // set_app_id
                (tags, 1, MAX_MESSAGE),         // set_toplevel_tag
                (toplevel, 2, MAX_MESSAGE + 4), // too long for any compositor
            ]
        );
    }

    /// And a NUL inside a string panics the thread that sends it.
    #[test]
    #[allow(clippy::disallowed_methods)] // the unguarded request is what is measured
    fn a_nul_in_an_unguarded_string_panics_its_sender() {
        let w = Wire::new();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            w.toplevel.set_title("first\0second".into())
        }));
        assert!(panicked.is_err());
    }
}
