//! `org.kde.StatusNotifierItem`: what the desktop sees of one X tray icon.
//!
//! The item is what GNOME's AppIndicator extension (or any other StatusNotifier host) talks to. It holds
//! the icon's last [`Look`] and, for the rest, asks the tray thread ([`Shared`]): a click is an XTest click
//! on the icon where the user made it, a menu entry the same. See [`super::menu`] for why there is a menu
//! at all.

use std::sync::{Arc, Mutex, mpsc};

use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::ObjectPath;

use super::clicks::Command;
use super::tokens;
use crate::xvfb::tray::Look;

/// The item's `IconPixmap` and `ToolTip` icon type: `a(iiay)`.
pub type Pixmaps = Vec<(i32, i32, Vec<u8>)>;
/// The item's `ToolTip` and `ToolTip` property: `(name, icon, title, text)`.
pub type ToolTip = (String, Pixmaps, String, String);

/// What the item knows and does, shared with the tray thread.
pub struct Shared {
    pub container: u32,
    /// The X client that owns the icon (its resource base).
    client: u32,
    look: Mutex<Look>,
    commands: mpsc::Sender<Command>,
    tokens: Arc<tokens::Store>,
}

impl Shared {
    pub fn new(container: u32, look: Look, commands: mpsc::Sender<Command>) -> Arc<Shared> {
        Self::with_tokens(container, look, commands, tokens::Store::global())
    }

    /// [`Shared::new`] with the tokens the tests give (the reverse thread
    /// reads the bridge's store).
    pub fn with_tokens(
        container: u32,
        look: Look,
        commands: mpsc::Sender<Command>,
        tokens: Arc<tokens::Store>,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            container,
            client: look.client,
            look: Mutex::new(look),
            commands,
            tokens,
        })
    }

    pub fn look(&self) -> Look {
        self.look.lock().map(|l| l.clone()).unwrap_or_default()
    }

    /// Takes a new look, and says what of it the desktop has to be told ([`Item::tell`]).
    pub fn set_look(&self, look: Look) -> Changed {
        match self.look.lock() {
            Ok(mut l) => {
                let changed = Changed {
                    hidden: (l.hidden != look.hidden).then_some(look.hidden),
                    icon: l.image != look.image,
                    title: l.title != look.title,
                };
                *l = look;
                changed
            }
            Err(_) => Changed::default(),
        }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// GNOME's activation token for the next `Activate`, menu event or map
    /// of this icon's application.
    pub fn provide_token(&self, token: &str) {
        self.tokens.put(self.client, token);
    }

    /// A click at the desktop position `(x, y)` (see [`super::clicks`]).
    pub fn click(&self, button: u8, x: Option<i32>, y: Option<i32>) {
        self.send(Command::Click {
            container: self.container,
            button,
            x,
            y,
        });
    }
}

/// What a new look changes of what the desktop shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    /// The app hid the icon, or shows it again.
    pub hidden: Option<bool>,
    /// The pixels.
    pub icon: bool,
    /// The name (the tooltip's text).
    pub title: bool,
}

/// The item of one icon.
pub struct Item {
    pub shared: Arc<Shared>,
}

/// The `Status` of an icon: a host shows no `Passive` one.
fn status(hidden: bool) -> &'static str {
    if hidden { "Passive" } else { "Active" }
}

impl Item {
    pub fn new(shared: Arc<Shared>) -> Item {
        Item { shared }
    }
}

impl Item {
    pub fn look(&self) -> Look {
        self.shared.look()
    }

    pub fn pixmaps(&self) -> Pixmaps {
        self.look().pixmaps()
    }

    /// Tells the desktop what changed. A StatusNotifierItem's properties send no `PropertiesChanged`: a host
    /// (GNOME's AppIndicator extension) reads one again only at its `New...` signal, so without these it
    /// keeps the look the icon had when it was registered.
    pub async fn tell(emitter: &SignalEmitter<'_>, changed: Changed) -> zbus::Result<()> {
        if let Some(hidden) = changed.hidden {
            Item::new_status(emitter, status(hidden)).await?;
        }
        if changed.icon {
            Item::new_icon(emitter).await?;
        }
        if changed.title {
            Item::new_title(emitter).await?;
            Item::new_tool_tip(emitter).await?;
        }
        Ok(())
    }
}

/// The position a call carries: the desktop's, unless it has none.
pub fn position(x: i32, y: i32) -> Option<(i32, i32)> {
    (x >= 0 && y >= 0).then_some((x, y))
}

/// A call's position, as the tray takes it.
fn xy(x: i32, y: i32) -> (Option<i32>, Option<i32>) {
    match position(x, y) {
        Some((x, y)) => (Some(x), Some(y)),
        None => (None, None),
    }
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    /// A left double click: a double click on the icon.
    fn activate(&self, x: i32, y: i32) {
        let (x, y) = xy(x, y);
        self.shared.click(1, x, y);
    }

    /// A middle click.
    fn secondary_activate(&self, x: i32, y: i32) {
        let (x, y) = xy(x, y);
        self.shared.click(2, x, y);
    }

    /// A right click: the icon's own menu.
    fn context_menu(&self, x: i32, y: i32) {
        let (x, y) = xy(x, y);
        self.shared.click(3, x, y);
    }

    /// GNOME's token for the click that follows, so that the application's
    /// raise or new window is focused.
    fn provide_xdg_activation_token(&self, token: String) {
        self.shared.provide_token(&token);
    }

    fn scroll(&self, delta: i32, orientation: String) {
        self.shared.send(Command::Scroll {
            container: self.shared.container,
            steps: delta,
            horizontal: orientation == "horizontal",
            x: None,
            y: None,
        });
    }

    /// The icon is hidden, or shown again (`Status`).
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    /// The icon's pixels are new (`IconPixmap`).
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// The icon's name is new (`Title`).
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// The tooltip's text is new (`ToolTip`).
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property, name = "Category")]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property, name = "Id")]
    fn id(&self) -> String {
        self.look().id(self.shared.container)
    }

    #[zbus(property, name = "Title")]
    fn title(&self) -> String {
        self.look().title
    }

    #[zbus(property, name = "Status")]
    fn status(&self) -> &str {
        status(self.look().hidden)
    }

    #[zbus(property, name = "WindowId")]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property, name = "IconPixmap")]
    fn icon_pixmap(&self) -> Pixmaps {
        self.pixmaps()
    }

    #[zbus(property, name = "ToolTip")]
    fn tool_tip(&self) -> ToolTip {
        (
            String::new(),
            self.pixmaps(),
            self.look().title,
            String::new(),
        )
    }

    #[zbus(property, name = "ItemIsMenu")]
    fn item_is_menu(&self) -> bool {
        false
    }

    /// The object of the icon's menu (on the icon's own connection, see [`super::session`]). It is an object
    /// path: GNOME's AppIndicator extension drops a property of another type than the protocol's, and an
    /// item without a menu never becomes ready there (no menu opens, and a late picture is not shown).
    #[zbus(property, name = "Menu")]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(super::session::MENU_PATH)
    }

    #[zbus(property, name = "IconName")]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property, name = "IconThemePath")]
    fn icon_theme_path(&self) -> String {
        // our icons come as pixels; a non-empty string, some hosts skip the pixmaps for
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_call_position_is_the_desktops() {
        assert_eq!(position(10, 20), Some((10, 20)));
        assert_eq!(position(-1, 20), None);
        assert_eq!(position(10, -1), None);
    }

    #[test]
    fn a_click_reaches_the_tray() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::new(7, Look::default(), tx);
        let item = Item::new(shared);
        item.shared.click(1, Some(100), Some(6));
        assert_eq!(
            rx.recv().unwrap(),
            Command::Click {
                container: 7,
                button: 1,
                x: Some(100),
                y: Some(6)
            }
        );
    }

    #[test]
    fn the_item_takes_gnomes_activation_token() {
        let (tx, _rx) = mpsc::channel();
        let tokens = Arc::new(tokens::Store::new(std::time::Instant::now));
        let look = Look {
            client: 0x400000,
            ..Look::default()
        };
        let item = Item::new(Shared::with_tokens(7, look, tx, tokens.clone()));
        item.provide_xdg_activation_token("gnome-token".into());
        assert_eq!(tokens.take(0x400000).as_deref(), Some("gnome-token"));
        item.provide_xdg_activation_token(String::new());
        assert_eq!(tokens.take(0x400000), None);
    }

    #[test]
    fn a_new_look_is_news_once() {
        let (tx, _rx) = mpsc::channel();
        let shared = Shared::new(1, Look::default(), tx);
        let mut look = Look::default();
        assert_eq!(shared.set_look(look.clone()), Changed::default());
        look.title = "Icon".into();
        let title = Changed {
            title: true,
            ..Changed::default()
        };
        assert_eq!(shared.set_look(look.clone()), title);
        assert_eq!(shared.look().title, "Icon");
        look.image = Some(crate::xvfb::tray::pixels::Image {
            width: 1,
            height: 1,
            depth: 24,
            data: vec![1, 2, 3, 0],
        });
        let icon = Changed {
            icon: true,
            ..Changed::default()
        };
        assert_eq!(shared.set_look(look.clone()), icon);
        assert_eq!(shared.set_look(look.clone()), Changed::default());
        let item = Item::new(shared.clone());
        assert_eq!(item.status(), "Active");
        look.hidden = true;
        let hidden = Changed {
            hidden: Some(true),
            ..Changed::default()
        };
        assert_eq!(shared.set_look(look), hidden);
        assert_eq!(item.status(), "Passive");
    }
}
