# The system tray on `-showwindows`

X applications put an icon in the system tray to stay reachable while running in the background: a chat
program, a backup tool, Java's `SystemTray`, Wine's notification area. On `-showwindows`, xwlbridge is that
tray, and it shows what the icons do in GNOME's top bar:

```
  X application ──XEmbed──▶ xwlbridge                              GNOME Shell
  (Java, Wine, GTK, ...)    _NET_SYSTEM_TRAY_S0 owner             ┌──────────────┐
        icon window  ◀─────  one container per icon  ──── SNI ──▶ │ AppIndicator │
                              (never shown as a window)           │  extension   │
        ▲  XTest click                │  title, pixels            └──────────────┘
        └────────────────────────────┴── a click on the icon in the top bar
```

## What is shown

- Every application that docks an XEmbed icon on the bridge's display (the display `-showwindows` creates)
  appears once in the top bar, with the icon the application draws.
- The icon's name goes with it as its title and tooltip; the menu (left click) offers **Open** (the same as
  a left double click on the icon), **Menu** (the application's own menu) and **Middle click**, which do what a click on the icon
  does for applications that have no menu of their own.
- An icon that its application hides has no place in the top bar until the application shows it again. Symbolic icons
  are drawn in white, for GNOME's dark top bar.
- A notification the application sends through the tray (a balloon message: "backup finished", "new mail") becomes a
  GNOME notification: `SYSTEM_TRAY_BEGIN_MESSAGE`, its `_NET_SYSTEM_TRAY_MESSAGE_DATA` chunks (20 bytes each, a length
  that need not be a multiple of 20) are reassembled per icon. The notification's summary is the icon's title and its
  body is the message. GNOME shows it as the application's own, under the name and icon of its desktop entry, the same
  as for its windows. The entry is the one the application was installed with; for an application without one, the
  bridge writes one when it shows a window. An application with neither is shown under its `WM_CLASS`, with the tray
  icon's picture. A click on it brings up the application's window, and closes the overview and the calendar, as for any
  X application on GNOME; if none is shown, it is a left click on the tray icon. GNOME decides how long it shows: the
  balloon's timeout is passed on, but GNOME Shell does not use it. When the application cancels a message
  (`SYSTEM_TRAY_CANCEL_MESSAGE`, by the message's id), its notification is closed and no other one; a message cancelled
  before it is whole shows nothing.
- An application's own notifications (`notify-send`, `libnotify`, Qt, Java, Electron) are not the tray's
  business: the programs xwlbridge starts keep the session bus (`DBUS_SESSION_BUS_ADDRESS`), so they go to
  GNOME directly, and with `-showwindows` they behave as for any GNOME application. When the application
  acts on its notification's default action and raises its X window, the window follows on the desktop like
  any other raise. When a tray click or a tray-menu item makes the application raise or show its window, the
  tray icon passes GNOME's activation token on, so the window is focused, as on GNOME's own Xwayland.

## Clicks

GNOME's AppIndicator extension does not tell an item about a single left click (it opens the item's menu)
and never calls `ContextMenu`: so each icon also carries a minimal `com.canonical.dbusmenu`:

| in the top bar | what happens on the X icon |
|---|---|
| **Open** (menu) | a left click (what a single click does on an X panel) |
| **Menu** (menu) | a right click: the application's own X menu opens and is shown on the desktop like any popup |
| **Middle click** (menu) | a middle click |
| double left click | `Activate` → a left click |
| middle click on the icon | `SecondaryActivate` → a middle click |
| wheel | `Scroll` → buttons 4/5 (vertical) or 6/7 (horizontal) |

A click is made with XTest on the bridge's reverse pointer device, on the X point that corresponds to the
GNOME point the click came from. For the menu entries that is where the session's pointer is, which the
[window extension](extension.md) tells, so the application's own menu opens where the user is; without the extension
it is a fixed point near the top of the desktop. The desktop's pointer does not move.

## Requirements

- GNOME Shell with the **AppIndicator** extension, which on Ubuntu is installed and enabled by default
  (`gnome-extensions enable ubuntu-appindicators@ubuntu.com`); on other distributions install the
  *AppIndicator and KStatusNotifierItem Support* extension
  (`gnome-shell-extension-appindicator`). Without it GNOME has no place to show a status icon, and the
  icons stay invisible (the bridge says so once in its log, and `xwlbridge-ctl doctor` reports it).
- The X application must run on the bridge's display (as the programs xwlbridge starts do).

## Settings

`tray` (default `on`) is the `-notray` option: `xwlbridge -showwindows -notray` leaves the tray alone, as
0.2.0 did (no icon is taken and nothing is shown in the top bar).
`xwlbridge-ctl config set tray off` does the same for the service (see
[xwlbridge.conf](../packaging/xwlbridge.conf)).

## Limits

- GNOME's AppIndicator extension only opens the item's menu on a single left click; it never calls
  `ContextMenu`, and an item without a menu gets nothing. That is why the **Open** / **Menu** /
  **Middle click** entries are there, and why a double click is the only way to `Activate` an icon.
- The application's own menu opens where the pointer is, as on an X panel (without the window extension at a fixed
  point near the top of the desktop); the parked icon itself is not a place on the X screen. The menu of an application with no window shown needs the window extension
  ([limitations.md](limitations.md)).
- What a click on the icon of a Wine application does is not known. It was made with Wine's `taskmgr`, here and on
  GNOME's own Xwayland, but what the application did then was not seen. The icon itself is shown.
- A screen reader can get the name of another X app for an icon: RealVNC's was called "XTerm" while an xterm was shown
  beside it. The icon's title is right.
- From the first balloon message on, `ps` lists a process `[tray-bus] <defunct>` of the bridge. It is meant: the
  notifications are sent in its name, so that GNOME does not take them for those of an app whose window the bridge
  shows. It uses no memory and goes with the bridge.
- When an application or the bridge ends, the notifications go that the application sent while it had a desktop entry, its
  own or the bridge's. Those it sent before, or without ever having one, stay. When the application has ended, a click on
  one that stays only closes it.
- Notifications from before the bridge had to start its own X client again (it does so when an X error or `xkill` stopped
  that client) are an exception: they stay when their application ends, until the bridge does. A click on one only closes
  it, or GNOME brings up the application by its desktop entry, which starts it again if it has ended.
- A click on a notification leaves the overview or the calendar open for an application that shows no window (it is in the
  tray only), for one without a desktop entry, and when the message came within ten seconds after a desktop entry was
  added or changed. If the application has hidden its window since the message came, the click starts its desktop entry
  again.
- The tray is a `-showwindows` feature: from a VNC viewer, the icons are in GNOME's top bar, not on the
  bridge's display.