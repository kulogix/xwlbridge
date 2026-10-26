#!/usr/bin/env python3
# A Qt window for run_bridge_sync.sh's state mode, run on the bridge's engine display (QT_QPA_PLATFORM=xcb). It
# reports what Qt itself believes about its window as one JSON line in OUT, rewritten every 100 ms. Qt's xcb
# plugin takes the window state from the window manager: maximised from _NET_WM_STATE (both MAXIMIZED atoms),
# minimised from ICCCM WM_STATE.
#   maximized  bool(windowState() & WindowMaximized)
#   minimized  bool(windowState() & WindowMinimized)
#   history    each maximised state Qt went through, from its own at the first show on (windowStateChanged, and
#              each report), so a window that read its own maximise back as undone for a moment shows
#              [true, false, true]
#   qt_state_probe.py OUT TITLE [--maximized]     --maximized: showMaximized() instead of show()
# Needs PyQt6 (its Widgets module). SPDX-License-Identifier: MIT
import json
import os
import sys

from PyQt6.QtCore import Qt, QTimer
from PyQt6.QtWidgets import QApplication, QWidget

out, title = sys.argv[1], sys.argv[2]
app = QApplication(sys.argv[:1])
win = QWidget()
win.setWindowTitle(title)
win.resize(320, 200)
history = []


def maximized():
    return bool(win.windowState() & Qt.WindowState.WindowMaximized)


def state_changed(*_):
    m = maximized()
    if not history or history[-1] != m:
        history.append(m)


def dump():
    state_changed()
    row = {'title': title, 'maximized': maximized(),
           'minimized': bool(win.windowState() & Qt.WindowState.WindowMinimized), 'history': history}
    with open(out + '.tmp', 'w') as f:
        f.write(json.dumps(row) + '\n')
    os.replace(out + '.tmp', out)


if '--maximized' in sys.argv[3:]:
    win.showMaximized()
else:
    win.show()
state_changed()
win.windowHandle().windowStateChanged.connect(state_changed)
timer = QTimer()
timer.timeout.connect(dump)
timer.start(100)
app.exec()
