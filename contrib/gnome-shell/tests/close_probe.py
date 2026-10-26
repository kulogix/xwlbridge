#!/usr/bin/env python3
# An X client that closes its own window with DestroyWindow, for run_close_cycles.sh. SPDX-License-Identifier: MIT
#
#   close_probe.py TITLE TRIGGER_FILE [still|draw]
#
# Maps a 240x120 top-level titled TITLE, waits for TRIGGER_FILE to exist, then destroys the window (the request an
# app sends when it closes one of its windows) and stays connected for another second, so the window goes away by
# DestroyWindow and not by the client's exit. draw: until the trigger it fills a rectangle every 2 ms, and its last
# fill goes out with the destroy, so a DamageNotify for the window is in flight when the window and its Damage go.
# Prints "destroyed 0x<id>".
import os
import sys
import time

from Xlib import X, display


def main():
    title, trigger = sys.argv[1], sys.argv[2]
    draw = len(sys.argv) > 3 and sys.argv[3] == 'draw'
    d = display.Display()
    s = d.screen()
    w = s.root.create_window(60, 60, 240, 120, 0, s.root_depth, background_pixel=s.white_pixel,
                             event_mask=X.StructureNotifyMask | X.ExposureMask)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    w.map()
    d.sync()
    gc = w.create_gc(foreground=s.black_pixel, background=s.white_pixel)
    i = 0
    while not os.path.exists(trigger):
        if draw:
            gc.change(foreground=(s.black_pixel if i % 2 else s.white_pixel))
            w.fill_rectangle(gc, (i * 7) % 200, (i * 3) % 80, 40, 40)
            d.flush()
            i += 1
            time.sleep(0.002)
        else:
            time.sleep(0.02)
    if draw:
        w.fill_rectangle(gc, 0, 0, 240, 120)
    w.destroy()
    d.sync()
    print(f'destroyed {w.id:#x}', flush=True)
    time.sleep(1.0)
    d.close()


if __name__ == '__main__':
    main()
