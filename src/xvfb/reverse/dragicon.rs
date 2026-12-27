//! The icon of an X app's drag.
//!
//! On GNOME's own Xwayland an X app's drag has the pointer in the window it
//! started in until the button is let go (`drag_xgrab_get_focus_surface`,
//! meta-xwayland-dnd.c; "the surface may perfectly be the X11 source DnD icon
//! window's, so we can only be fooled here"), and the window it is over is
//! looked up among the windows in mutter's stack (`pick_drop_surface`), which
//! holds no override-redirect window. So the icon under the pointer changes
//! nothing, and as the X pointer goes everywhere, so does the icon.
//!
//! The bridge's surfaces get the pointer by where it is. Shown as a popup of
//! the window the drag started in, an icon under the pointer took it from
//! that window (mutter keeps a held button's focus from other windows only,
//! not from popups of the same one,
//! `meta_wayland_pointer_get_implicit_grab_surface`), which was the drag
//! leaving its window. GTK 4 puts the corner of its icon right under the
//! pointer. So **the pointer goes through an icon**: it has no input region.
//!
//! Outside the X windows the bridge does not hear where the pointer is, and
//! an icon the app moves by the X pointer would stand still at the edge of
//! its window. So **the desktop's drag has the icon** once it runs: the
//! surface `start_drag` names gets the icon's picture (again when the app
//! draws in it), at the place from the pointer the app gave it, and the
//! compositor moves it. The app's own window is not shown any more then.
//! Until then it stays where it last was on its app's window. Made again as a
//! window of its own it was missing for the frame or two that takes; on
//! GNOME's own Xwayland a drag has its icon in every frame.
//!
//! An icon says nothing that tells it from a menu: GTK 4's has no window type,
//! is `XdndAware` as every window of GTK's, asks for the keyboard and has no
//! input shape. What tells is when it comes: it is what the client that has
//! `XdndSelection` puts up once its drag has begun. A menu that opens later,
//! with the icon up, is none. (The icons with the type DND, GTK 3's and
//! Chrome's, are not shown at all: `show_popup`. Those come before the
//! selection is taken; GTK 4's and Qt's after it.) So a window is shown at
//! its MapNotify and not before, even if the X server has it mapped already
//! (`State::mapped`): the selection's event may still wait in front of it.

use std::os::fd::AsFd as _;

use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Proxy as _, QueueHandle};
use x11rb::connection::Connection as _;
use x11rb::protocol::composite;
use x11rb::protocol::damage::Damage;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, Window};

use super::{AnyError, State, cursorimg, memfd};
use crate::xvfb::dnd::Millis;
use crate::xvfb::{shape, wmstate};

/// How long an icon stays one once the button is let go. The app takes it
/// down then, or lets it fly back to where the drag began (half a second in
/// GTK, as in mutter's own drags), and the window under it keeps the pointer
/// meanwhile. A window that stays is an ordinary one again.
pub(super) const AFTER: Millis = 1000;

/// How long until an icon that had nothing drawn yet, or is drawn again, is
/// looked at again.
const LOOK: Millis = 16;

/// The largest icon whose picture the desktop's drag gets, in pixels.
const MOST_PIXELS: u32 = 1 << 20;

/// The icon of the X app's drag that goes on, or has just ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DragIcon {
    pub(super) window: Window,
    /// Its outer corner on the X screen, at the last ConfigureNotify.
    at: (i32, i32),
    /// The same from the pointer: at the last XdndPosition to P (the app
    /// moves its icon by a motion, then says where the drag is), or where the
    /// app put it for the X pointer that rests on P.
    from_pointer: Option<(i32, i32)>,
    /// It is on none of its app's windows any more, and the drag is on its
    /// way out of X: it is shown where it last was (not at all, if it came
    /// up there) until the desktop's drag has it.
    out: bool,
    /// The desktop's drag has its picture, and its window is not shown.
    handed: bool,
    /// Its picture is looked for again then: nothing was drawn yet, or the
    /// app has drawn since.
    look: Option<Millis>,
    /// When its picture was last read.
    read: Millis,
    /// Says that the app draws in it once `handed` (its window's own went
    /// with the window).
    damage: Option<Damage>,
    /// The drag is over: an ordinary window again then.
    until: Option<Millis>,
}

/// The surface the bridge's `start_drag` named as the drag's icon. It has no
/// buffer until an X icon is there.
pub(super) struct DeskIcon {
    surface: wl_surface::WlSurface,
    buffer: Option<(wl_shm_pool::WlShmPool, wl_buffer::WlBuffer)>,
    /// The buffer's size.
    size: (i32, i32),
    /// Where it is from the pointer, logical.
    at: (i32, i32),
    /// What it shows.
    picture: Option<cursorimg::XCursor>,
    /// The compositor ended the drag, by a drop or by itself: the surface is
    /// left as it is, for the icon to fly back.
    ended: bool,
}

impl DeskIcon {
    /// What it shows (for the tests).
    #[cfg(test)]
    pub(super) fn picture(&self) -> Option<&cursorimg::XCursor> {
        self.picture.as_ref()
    }

    fn destroy(self) {
        self.surface.destroy();
        if let Some((pool, buffer)) = self.buffer {
            buffer.destroy();
            pool.destroy();
        }
    }
}

/// Whether an override-redirect window of type `kind` that the dragging client
/// puts up is its drag's icon, `other` being up as one already: a window whose
/// type says it is something else is not, nor is a second one.
fn is_icon(kind: &str, other: bool) -> bool {
    !other
        && !matches!(
            kind,
            "menu"
                | "popup_menu"
                | "dropdown_menu"
                | "combo"
                | "tooltip"
                | "notification"
                | "dialog"
                | "splash"
                | "toolbar"
                | "dock"
                | "desktop"
        )
}

/// The pixels of an icon as a premultiplied ARGB picture: `data` is GetImage's
/// (32 bits a pixel), `depth` its window's, `opacity` the window's own, and
/// what is outside `shape` is clear.
fn picture(
    data: &[u8],
    (width, height): (u16, u16),
    depth: u8,
    opacity: u8,
    shape: Option<&shape::Region>,
) -> Vec<u32> {
    let mut pixels: Vec<u32> = data
        .chunks_exact(4)
        .map(|b| {
            let p = u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
            if depth == 32 { p } else { p | 0xff00_0000 }
        })
        .collect();
    if opacity != 255 {
        for p in &mut pixels {
            *p = p
                .to_ne_bytes()
                .map(|c| ((u16::from(c) * u16::from(opacity) + 127) / 255) as u8)
                .iter()
                .enumerate()
                .fold(0, |v, (i, c)| v | u32::from(*c) << (8 * i));
        }
    }
    if let Some(shape) = shape {
        let mut inside = vec![0; pixels.len()];
        let (w, h) = (i32::from(width), i32::from(height));
        for r in shape.rects() {
            for y in r.y.max(0)..(r.y + r.h).min(h) {
                let row = (y * w + r.x.max(0)) as usize..(y * w + (r.x + r.w).min(w)) as usize;
                if row.start < row.end && row.end <= pixels.len() {
                    inside[row.clone()].copy_from_slice(&pixels[row]);
                }
            }
        }
        pixels = inside;
    }
    pixels
}

impl State {
    /// Whether the pointer goes through `w`, as an icon.
    pub(super) fn drag_icon(&self, w: Window) -> bool {
        self.drag_icon.is_some_and(|i| i.window == w)
    }

    /// Override-redirect window `w` of type `kind`, at `at` on the X screen,
    /// is about to be shown: whether it is the icon of its client's drag.
    pub(super) fn takes_drag_icon(&mut self, w: Window, kind: &str, at: (i32, i32)) -> bool {
        if self.drag_icon(w) {
            return true; // shown again, on another window of its client
        }
        let mine = self
            .dnd
            .dragging()
            .is_some_and(|owner| self.client_of(owner) == self.client_of(w));
        let other = self.drag_icon.is_some_and(|i| {
            i.until.is_none() && (i.handed || self.windows.contains_key(&i.window))
        });
        if !mine || !is_icon(kind, other) {
            return false;
        }
        crate::vlog!(
            "-showwindows: {w:#x} is the icon of its client's drag: the pointer goes through it"
        );
        self.drag_icon = Some(DragIcon {
            window: w,
            at,
            from_pointer: None,
            out: false,
            handed: false,
            look: None,
            read: 0,
            damage: None,
            until: None,
        });
        true
    }

    /// Icon `w`, a popup, touches its parent no more: whether it stays where
    /// it is, for the desktop's drag that is on its way to take it.
    pub(super) fn drag_icon_waits(&mut self, w: Window) -> bool {
        let leaves = self.dnd.leaves();
        let Some(icon) = self
            .drag_icon
            .as_mut()
            .filter(|i| leaves && i.window == w && !i.handed)
        else {
            return false;
        };
        icon.out = true;
        true
    }

    /// Override-redirect window `w` of type `kind`, at `at` on the X screen,
    /// touches no window it could be shown on: whether it is the icon of a
    /// drag on its way out of X, which takes it from there.
    pub(super) fn drag_icon_outside(&mut self, w: Window, kind: &str, at: (i32, i32)) -> bool {
        self.dnd.leaves() && self.takes_drag_icon(w, kind, at) && self.drag_icon_waits(w)
    }

    /// The app has drawn in `w`, which is not shown: if that is the icon the
    /// desktop's drag has, its picture is read again.
    pub(super) fn drag_icon_drawn(&mut self, w: Window) {
        if let Some(icon) = self
            .drag_icon
            .as_mut()
            .filter(|i| i.window == w && i.handed)
        {
            icon.look = Some(icon.read + LOOK);
        }
    }

    /// `w`, no drag's icon now, is shown where it is.
    fn drag_icon_home(&mut self, w: Window, qh: &QueueHandle<State>) {
        if self.windows.contains_key(&w) {
            self.popup_moved(w, qh);
        } else {
            self.consider(w, qh);
        }
    }

    /// The app moved its icon to `at` on the X screen (in the X server's
    /// order with the XDND messages to P).
    pub(super) fn drag_icon_moved(&mut self, w: Window, at: (i32, i32)) {
        let parked = self.last_pos.filter(|_| self.dnd.parks_pointer());
        let Some(icon) = self.drag_icon.as_mut().filter(|i| i.window == w) else {
            return;
        };
        icon.at = at;
        if icon.from_pointer.is_none()
            && let Some((x, y)) = parked
        {
            icon.from_pointer = Some((at.0 - i32::from(x), at.1 - i32::from(y)));
        }
    }

    /// The X source says its drag is at `root` (XdndPosition to P).
    pub(super) fn drag_icon_pointed(&mut self, root: (i16, i16)) {
        if let Some(icon) = self.drag_icon.as_mut().filter(|i| i.until.is_none()) {
            icon.from_pointer =
                Some((icon.at.0 - i32::from(root.0), icon.at.1 - i32::from(root.1)));
        }
    }

    /// The app took window `w` down (or destroyed it): if it was the icon,
    /// the drag has none now, until the app puts up another.
    pub(super) fn drag_icon_gone(&mut self, w: Window) {
        if !self.drag_icon(w) {
            return;
        }
        self.forget_drag_icon();
        // (nothing is committed once the drag is over: the picture stays for
        // the icon to fly back)
        if let Some(desk) = self.desk_icon.as_mut().filter(|d| !d.ended)
            && let Some((pool, buffer)) = desk.buffer.take()
        {
            desk.picture = None;
            desk.surface.attach(None, 0, 0);
            desk.surface.commit();
            buffer.destroy();
            pool.destroy();
        }
    }

    /// No icon, and no Damage of it.
    fn forget_drag_icon(&mut self) {
        if let Some(damage) = self.drag_icon.take().and_then(|i| i.damage) {
            crate::xvfb::destroy_damage(&self.x, damage);
        }
    }

    /// The compositor ended the bridge's drag (a drop, or `cancelled`).
    pub(super) fn desk_icon_ended(&mut self) {
        if let Some(desk) = self.desk_icon.as_mut() {
            desk.ended = true;
        }
    }

    /// The bridge destroyed the source of its drag. If the drag still ran,
    /// mutter let go of the icon's surface with it
    /// (`data_device_end_drag_grab`), and any commit on it would be an error
    /// in the shell's log (`dnd_subsurface_sync_actor_state`): it goes too.
    pub(super) fn desk_icon_source_gone(&mut self) {
        if let Some(desk) = self.desk_icon.take_if(|d| !d.ended) {
            desk.destroy();
        }
    }

    /// The icon surface for a `start_drag`, empty as yet.
    pub(super) fn new_desk_icon(&mut self) -> Option<wl_surface::WlSurface> {
        let compositor = self.compositor.as_ref()?;
        let none: Window = 0;
        let surface = self.surfaces.create(compositor, &self.qh, none);
        let region = compositor.create_region(&self.qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let old = self.desk_icon.replace(DeskIcon {
            surface: surface.clone(),
            buffer: None,
            size: (0, 0),
            at: (0, 0),
            picture: None,
            ended: false,
        });
        if let Some(old) = old {
            old.destroy();
        }
        Some(surface)
    }

    /// The end of every turn of the loop: the desktop's drag that runs gets
    /// the icon; the drag of the icon's client is over, or the time after it.
    pub(super) fn drag_icon_tick(&mut self, now: Millis, qh: &QueueHandle<State>) {
        self.icon_to_desktop(now, qh);
        let over = self.dnd.dragging().is_none();
        let leaves = self.dnd.leaves();
        match self.drag_icon.as_mut() {
            Some(icon) if over && icon.until.is_none() => icon.until = Some(now + AFTER),
            Some(icon) if icon.until.is_some_and(|t| now >= t) => {
                let icon = *icon;
                self.forget_drag_icon();
                if icon.handed {
                    self.dismissed.retain(|d| *d != icon.window);
                } else {
                    self.refresh_input_region(icon.window, qh);
                }
                if icon.handed || icon.out {
                    self.drag_icon_home(icon.window, qh);
                }
            }
            // the drag does not leave X after all
            Some(icon) if icon.out && !icon.handed && !leaves && !over => {
                icon.out = false;
                let w = icon.window;
                self.drag_icon_home(w, qh);
            }
            _ => {}
        }
        // (mutter lets the icon of a drag that failed fly back: its surface
        // goes after that)
        if over
            && self.drag_icon.is_none()
            && let Some(icon) = self.desk_icon.take()
        {
            icon.destroy();
        }
    }

    /// When [`State::drag_icon_tick`] has something to do.
    pub(super) fn drag_icon_deadline(&self) -> Option<Millis> {
        self.drag_icon
            .and_then(|i| i.until.or(i.look.filter(|_| self.dnd.drag_runs())))
    }

    /// The desktop's drag runs and the app's icon has been drawn: from here
    /// on the compositor shows and moves it.
    fn icon_to_desktop(&mut self, now: Millis, qh: &QueueHandle<State>) {
        let (Some(icon), Some(desk)) = (self.drag_icon, self.desk_icon.as_ref()) else {
            return;
        };
        let Some(from) = icon.from_pointer.filter(|_| self.dnd.drag_runs()) else {
            return;
        };
        let s = i32::try_from(self.scale()).unwrap_or(1).max(1);
        let at = (from.0.div_euclid(s), from.1.div_euclid(s));
        if icon.handed {
            let mut image = None;
            if icon.look.is_some_and(|t| now >= t) {
                // (one that cannot be read keeps the picture it has)
                image = self.icon_image(icon.window).ok().flatten();
                image = image.filter(|i| desk.picture.as_ref() != Some(i));
                if let Some(icon) = self.drag_icon.as_mut() {
                    (icon.look, icon.read) = (None, now);
                }
            }
            let moved = self.desk_icon.as_ref().is_some_and(|d| d.at != at);
            if moved || image.is_some() {
                self.commit_desk_icon(image.as_ref(), at);
            }
            return;
        }
        let w = icon.window;
        // (one that is shown has its first frame when it is drawn; one that is
        // not, as it has left every window it could be shown on, is looked at)
        if self.windows.get(&w).is_some_and(|s| s.frames == 0) {
            if let Some(icon) = self.drag_icon.as_mut() {
                icon.look = None;
            }
            return;
        }
        if icon.look.is_some_and(|t| now < t) {
            return;
        }
        let image = self.icon_image(w).unwrap_or_else(|e| {
            crate::vlog!("-showwindows: can't read the drag icon {w:#x}: {e}");
            None
        });
        let taken = image
            .as_ref()
            .is_some_and(|image| self.commit_desk_icon(Some(image), at));
        if let Some(icon) = self.drag_icon.as_mut() {
            icon.handed = taken;
            icon.look = (!taken).then_some(now + LOOK);
            icon.read = now;
        }
        if !taken {
            return;
        }
        crate::vlog!(
            "-showwindows: the desktop's drag has the icon {w:#x} at {},{} from the pointer",
            at.0,
            at.1
        );
        // as a popup the desktop dismissed: its X window is still up
        self.hide(w, qh);
        self.dismissed.push(w);
        self.unshown_follow(w);
        // (the app may draw in it again: a count, a picture for the target)
        if let Some(icon) = self.drag_icon.as_mut() {
            icon.damage = super::watch_damage(&self.x, w).ok();
        }
    }

    /// The picture of X window `w`; `None` if nothing is drawn in it.
    fn icon_image(&self, w: Window) -> Result<Option<cursorimg::XCursor>, AnyError> {
        let g = self.x.get_geometry(w)?.reply()?;
        let (width, height) = (g.width + 2 * g.border_width, g.height + 2 * g.border_width);
        if u32::from(width) * u32::from(height) > MOST_PIXELS {
            return Err(format!("{width}x{height} is too large").into());
        }
        let pixmap = self.x.generate_id()?;
        composite::name_window_pixmap(&self.x, w, pixmap)?.ignore_error();
        let image = self
            .x
            .get_image(ImageFormat::Z_PIXMAP, pixmap, 0, 0, width, height, !0)?;
        self.x.free_pixmap(pixmap)?.ignore_error();
        let image = image.reply()?;
        let opacity = wmstate::opacity_u8(self.window_opacity(w));
        let shape = self.window_shape(w, (width, height), g.border_width);
        let size = (width, height);
        let pixels = picture(&image.data, size, image.depth, opacity, shape.as_ref());
        Ok(pixels
            .iter()
            .any(|p| *p != 0)
            .then_some(cursorimg::XCursor {
                width,
                height,
                xhot: 0,
                yhot: 0,
                pixels,
            }))
    }

    /// Commits the desktop's drag icon `at` from the pointer, with a new
    /// picture if there is one.
    fn commit_desk_icon(&mut self, image: Option<&cursorimg::XCursor>, at: (i32, i32)) -> bool {
        let scale = self.scale();
        let (Some(desk), Some(shm)) = (self.desk_icon.as_mut(), self.shm.as_ref()) else {
            return false;
        };
        let version = desk.surface.version();
        // from where the surface was
        let (dx, dy) = (at.0 - desk.at.0, at.1 - desk.at.1);
        let mut old = None;
        if let Some(image) = image {
            let u = cursorimg::upload(image, scale, version, 1);
            let (w, h) = (u.layout.width as i32, u.layout.height as i32);
            let Ok(fd) = memfd(u.bytes.len()) else {
                return false;
            };
            let Ok(file) = fd.try_clone().map(std::fs::File::from) else {
                return false;
            };
            if std::os::unix::fs::FileExt::write_all_at(&file, &u.bytes, 0).is_err() {
                return false;
            }
            let pool = shm.create_pool(fd.as_fd(), u.bytes.len() as i32, &self.qh, ());
            let format = wl_shm::Format::Argb8888;
            let buffer = pool.create_buffer(0, w, h, w * 4, format, &self.qh, (0, 9));
            if let Some(s) = u.set_scale {
                desk.surface.set_buffer_scale(s as i32);
            }
            old = desk.buffer.replace((pool, buffer));
            desk.size = (w, h);
            desk.picture = Some(image.clone());
        }
        let Some((_, buffer)) = desk.buffer.as_ref() else {
            return false;
        };
        if version >= 5 {
            desk.surface.offset(dx, dy);
            desk.surface.attach(Some(buffer), 0, 0);
        } else {
            desk.surface.attach(Some(buffer), dx, dy);
        }
        if version >= 4 {
            desk.surface.damage_buffer(0, 0, desk.size.0, desk.size.1);
        } else {
            desk.surface.damage(0, 0, desk.size.0, desk.size.1);
        }
        desk.surface.commit();
        desk.at = at;
        if let Some((pool, buffer)) = old {
            buffer.destroy();
            pool.destroy();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{is_icon, picture};
    use crate::xvfb::shape::{Rect, Region};

    #[test]
    fn a_menu_a_tooltip_or_a_second_window_is_no_icon() {
        // GTK 4's icon has no type, Qt's KDE's own
        assert!(is_icon("untyped", false));
        assert!(is_icon("_kde_net_wm_window_type_override", false));
        assert!(!is_icon("untyped", true), "one is up");
        for kind in ["menu", "popup_menu", "dropdown_menu", "combo", "tooltip"] {
            assert!(!is_icon(kind, false), "{kind}");
        }
    }

    #[test]
    fn an_icons_picture_has_its_alpha_its_opacity_and_its_shape() {
        let data: Vec<u8> = [0x0000_0000u32, 0x8010_2040, 0xff20_4060, 0x0011_2233]
            .iter()
            .flat_map(|p| p.to_ne_bytes())
            .collect();
        assert_eq!(
            picture(&data, (2, 2), 32, 255, None),
            [0, 0x8010_2040, 0xff20_4060, 0x0011_2233]
        );
        // no alpha in a 24-bit window: it is opaque
        assert_eq!(
            picture(&data, (2, 2), 24, 255, None),
            [0xff00_0000, 0xff10_2040, 0xff20_4060, 0xff11_2233]
        );
        // premultiplied: all four go down
        assert_eq!(picture(&data, (2, 2), 32, 128, None)[2], 0x8010_2030);
        let right = Region::from_rects([Rect {
            x: 1,
            y: 0,
            w: 9,
            h: 9,
        }]);
        assert_eq!(
            picture(&data, (2, 2), 32, 255, Some(&right)),
            [0, 0x8010_2040, 0, 0x0011_2233]
        );
    }
}
