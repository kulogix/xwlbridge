#!/usr/bin/env python3
"""The X screen saver of the display in $DISPLAY, read without sending input (run_xsaver.sh).

  xsaver_probe.py info           one JSON line: the core saver settings (GetScreenSaver, what `xset q` shows),
                                 and, when MIT-SCREEN-SAVER is present, XScreenSaverQueryInfo's state and idle
  xsaver_probe.py watch SECONDS  selects ScreenSaverNotify on the root, polls QueryInfo once a second for SECONDS,
                                 and prints one JSON line: the states seen, the notify events, the largest idle

Neither request is input, so neither resets the X idle time it reads. SPDX-License-Identifier: MIT
"""
import json
import sys
import time

from Xlib import display
from Xlib.ext import screensaver

# XScreenSaverQueryInfo states (scrnsaver.h)
STATES = {0: "Off", 1: "On", 2: "Cycle", 3: "Disabled"}


def info(d):
    s = d.get_screen_saver()
    out = {
        "timeout": s.timeout,
        "interval": s.interval,
        "prefer_blanking": s.prefer_blanking,
        "allow_exposures": s.allow_exposures,
        "extension": d.has_extension(screensaver.extname),
    }
    if out["extension"]:
        q = d.screen().root.screensaver_query_info()
        out.update(state=STATES.get(q.state, q.state), idle_ms=q.idle, til_or_since_ms=q.til_or_since)
    return out


def watch(d, seconds):
    root = d.screen().root
    if not d.has_extension(screensaver.extname):
        return {"extension": False}
    notify = d.query_extension(screensaver.extname).first_event  # ScreenSaverNotify
    root.screensaver_select_input(screensaver.NotifyMask | screensaver.CycleMask)
    d.sync()
    t0 = time.monotonic()
    states, events, others, max_idle, first_on = {}, [], 0, 0, None
    while (now := time.monotonic() - t0) < seconds:
        while d.pending_events():
            e = d.next_event()
            # python-xlib registers a copy of screensaver.Notify (not a subclass): match the event code
            if e.type & 0x7F == notify:
                events.append({"t": round(now, 1), "state": STATES.get(e.state, e.state), "forced": bool(e.forced)})
            else:
                others += 1
        q = root.screensaver_query_info()
        st = STATES.get(q.state, q.state)
        states[st] = states.get(st, 0) + 1
        max_idle = max(max_idle, q.idle)
        if st == "On" and first_on is None:
            first_on = round(now, 1)
        time.sleep(1)
    return {
        "extension": True,
        "seconds": seconds,
        "states": states,
        "first_on_s": first_on,
        "notify_events": events,
        "other_events": others,
        "max_idle_ms": max_idle,
        "end": info(d),
    }


def main():
    d = display.Display()
    if sys.argv[1] == "info":
        print(json.dumps(info(d)))
    elif sys.argv[1] == "watch":
        print(json.dumps(watch(d, float(sys.argv[2]))))
    else:
        sys.exit(f"unknown command {sys.argv[1]}")


if __name__ == "__main__":
    main()
