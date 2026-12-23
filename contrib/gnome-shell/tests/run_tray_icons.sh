#!/bin/bash
# The tray icons of X applications, end to end: run_tray_balloons.sh's session (a headless gnome-shell, the bridge given
# as $1 with -showwindows on the engine given as $2, xvnc by default) with other applications (tray_icons.py): Xlib
# windows with every kind of _XEMBED_INFO, and real GtkStatusIcons. It checks that
#   - an icon is mapped by the tray when the flag XEMBED_MAPPED asks for it, or when the property says nothing, and is
#     then shown on the desktop with its picture and gets the desktop's clicks;
#   - one that clears the flag, or unmaps itself, is not mapped and has no place on the desktop until it is back;
#   - colours and transparency arrive as they are;
#   - a GtkStatusIcon of GTK 3 and GTK 2 is shown, is activated by a click, opens its own menu where the pointer is, and
#     can be hidden and shown again.
# What the desktop is told is read from the icons' StatusNotifierItems on the session bus. Where the AppIndicator extension
# is installed (/usr/share/gnome-shell/extensions/*appindicator*), it also looks at what the top bar shows, opens the
# icon's menu there with a pointer, and turns the wheel over it. Run it as run_tray_balloons.sh (python3-gi with GTK 3's
# typelib for the GTK 3 icon).
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
TRAY_APP=tray_icons exec bash "$(dirname "${BASH_SOURCE[0]}")/run_tray_balloons.sh" "$@"
