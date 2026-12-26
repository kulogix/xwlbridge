#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""lock_extension.py ext|mode|new|none: the driver of run_lock_extension.sh (which says what the parts are)."""
import atexit
import json
import os
import re
import subprocess
import sys
import threading
import time

from gi.repository import Gio, GLib

PART, OUT = sys.argv[1], os.environ["OUT"]
US = "xwlbridge-lockscreen@xwlbridge"
MODE = ["user-a@test", "user-b@test"] if PART == "mode" else []  # on with the session mode, not by the settings
RD, SC = "org.gnome.Mutter.RemoteDesktop", "org.gnome.Mutter.ScreenCast"
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
closed, bad, done = {}, 0, 0
bus.signal_subscribe(None, RD + ".Session", "Closed", None, None, 0,
                     lambda _c, _s, path, *_: closed.setdefault(path, time.time()))
threading.Thread(target=GLib.MainLoop().run, daemon=True).start()


def call(name, path, iface, method, args=None):
    return bus.call_sync(name, path, iface, method, args, None, 0, 10000, None).unpack()


def js(code):
    return json.loads(call("org.xwlbridge.LockProbe", "/org/xwlbridge/LockProbe", "org.xwlbridge.LockProbe", "Eval",
                           GLib.Variant("(s)", (code,)))[0])


def wait(f, secs):
    """the seconds until f() held (0.0 when it did at once), or None"""
    t0 = time.time()
    while time.time() - t0 < secs:
        if f():
            return round(time.time() - t0, 2)
        time.sleep(0.02)
    return None


def check(ok, what):
    global bad, done
    done, bad = done + 1, bad + (not ok)
    print(("ok   " if ok else "FAIL ") + what, flush=True)


def allowed():
    """whether mutter would make a session now"""
    try:
        path = call(SC, "/org/gnome/Mutter/ScreenCast", SC, "CreateSession", GLib.Variant("(a{sv})", ({},)))[0]
    except GLib.Error as e:
        assert "inhibited" in e.message, e.message
        return False
    call(SC, path, SC + ".Session", "Stop")
    return True


def session():
    path = call(RD, "/org/gnome/Mutter/RemoteDesktop", RD, "CreateSession")[0]
    call(RD, path, RD + ".Session", "Start")
    return path


def enable(uuids):
    """(in the shell: its own writes, as off() makes them, and another process's could overtake each other)"""
    js(f"global.settings.set_strv('disabled-extensions', []); global.settings.set_strv('enabled-extensions', {uuids})")


def order(*uuids):
    """turns the extensions on one after another, behind the session mode's: gnome-shell keeps that order"""
    for n in range(len(uuids) + 1):
        enable(["probe@test", *uuids[:n]])
        want = ["probe@test", *MODE, *uuids[:n]]

        def now():  # (it loads the mode's in the order of the directory)
            o, k = js("return Main.extensionManager._extensionOrder"), 1 + len(MODE)
            return o[:1] + sorted(o[1:k]) + o[k:]
        assert wait(lambda: now() == want, 10) is not None, (want, now())


def off(uuid):
    js(f"Main.extensionManager.disableExtension('{uuid}')")


def shield(up):
    return ("Gio.DBus.session.emit_signal(null, '/org/gnome/ScreenSaver', 'org.gnome.ScreenSaver', 'ActiveChanged', "
            f"new GLib.Variant('(b)', [{'true' if up else 'false'}]));")


def lock(idle=False):
    """the session mode as at a lock, and the shield: with Super+L after its fade, by the idle timer at once"""
    up = shield(True)
    js("Main.sessionMode.pushMode('unlock-dialog'); " +
       (up if idle else f"GLib.timeout_add(0, 600, () => {{ {up} return false; }});"))


def unlock():
    js("Main.sessionMode.popMode('unlock-dialog'); " +
       f"GLib.timeout_add(0, 250, () => {{ {shield(False)} return false; }});")


def balanced(what):
    """gnome-shell's count is back at zero after the unlock, and without the extension a lock closes and refuses"""
    ok = [allowed()]
    off(US)
    s = session()
    lock()
    ok += [wait(lambda: s in closed, 3) is not None, not allowed()]
    unlock()
    ok += [allowed()]
    check(all(ok), f"  {what}: balanced ({ok})")


def locks(*rounds):
    for before, after, idle in rounds:
        order(*before, US, *after)
        js("T.slow = 300")
        s = session()
        for k in range(2):  # (after an unlock the others are behind it)
            lock(idle)
            time.sleep(6.5 if len(before) == 2 and not k else 1.2)  # (once longer than it waits for its enable())
            check(s not in closed and allowed(), f"lock {k + 1} {'by the idle timer' if idle else 'by Super+L'}, "
                  f"{len(MODE + [*before])} before it, {len(after)} after it: the session stays open")
            unlock()
            time.sleep(0.6)
        check(s not in closed, "  and after the unlock")
        balanced("two locks")


def extension():
    locks(((), ("user-a@test",), False), (("user-a@test",), (), False), (("user-a@test",), ("user-b@test",), True),
          (("user-a@test", "user-b@test"), (), False), (("user-a@test", "user-b@test", "slow@test"), (), False))
    late = ("user-a@test", "slow@test", US)

    order(*late)
    js("T.slow = 1500")
    s = session()
    lock()
    time.sleep(0.3)
    unlock()
    time.sleep(2.5)
    check(s not in closed, "an unlock while gnome-shell has it down for a moment: the session stays open")
    js("T.slow = 0")
    balanced("that unlock")

    order(*late)
    js("T.slow = -1")
    s = session()
    lock()
    time.sleep(3)
    check(s not in closed, "it is taken down for a moment and never comes back: open for 3 s")
    w = wait(lambda: s in closed, 6)
    check(w is not None and not allowed(), f"  closed and refused {3 + (w or 0):.1f} s after the lock")
    unlock()
    check(allowed(), "  allowed after the unlock")
    js("T.slow = 0; T.release()")
    time.sleep(0.5)
    balanced("that")

    for wanted in ("user-a@test",), ():
        order(*wanted, US)
        s = session()
        lock()
        time.sleep(1)
        t0 = time.time()
        off(US)
        wait(lambda: s in closed, 6)
        check(s in closed and not allowed(), "turned off on the lock screen: closed after "
              f"{round(closed.get(s, 0) - t0, 2)} s, and refused")
        check(closed.get(s, 1e12) - t0 < 1, "  at once")
        unlock()
        check(allowed(), "  allowed after the unlock")

    order(*late)
    js("T.slow = 1500")
    s = session()
    lock()
    time.sleep(0.3)
    off(US)
    w = wait(lambda: s in closed, 1)
    check(w is not None and not allowed(), f"turned off while it is down for a moment: closed after {w} s, refused")
    time.sleep(2.5)
    check(not allowed(), "  and gnome-shell, which enables it again after that, doesn't lift it")
    unlock()
    check(allowed(), "  allowed after the unlock")
    js("T.slow = 0")

    order("user-a@test")
    lock()
    enable(["probe@test", US, "user-a@test"])
    check(wait(allowed, 3) is not None, "turned on on the lock screen: allowed")
    unlock()
    balanced("that")

    order("user-a@test", US)
    js("Main.sessionMode.pushMode('gdm')")
    time.sleep(0.5)
    s = session()
    off("user-a@test")
    time.sleep(0.5)
    check(s not in closed and allowed(), "the login screen's mode, another one turned off: the session stays open")
    off(US)
    check(wait(lambda: s in closed, 1) is not None and not allowed(), "  turned off there: closed and refused")
    js("Main.sessionMode.popMode('gdm')")
    check(allowed(), "  allowed after it")


def bridge():
    path = f"{OUT}/bridge.{PART}.log"
    env = {k: v for k, v in os.environ.items() if k != "WAYLAND_DISPLAY"} | {"DISPLAY": ":20"}
    b = subprocess.Popen([os.environ["BRIDGE"], "-verbose", "-engine", "xvfb", "-display", "20", "-backend", "gnome",
                          "-nowrap", "-warm", "4", "-linger", "4"], stdout=open(path, "w"), stderr=subprocess.STDOUT)

    def log():
        return open(path, errors="replace").read()
    atexit.register(b.kill)
    assert wait(lambda: re.search(r"serving (X )?display :20( |$)", log(), re.M), 40) is not None, "the bridge doesn't serve"
    watching = threading.Event()

    def view():
        while True:
            watching.wait()
            subprocess.run(["xwd", "-root", "-silent", "-out", "/dev/null"], env=env, stderr=subprocess.DEVNULL)
            time.sleep(0.25)
    threading.Thread(target=view, daemon=True).start()

    def on():
        return js("return T.handles.length") > 0

    def viewer_goes(stopped=False):
        """until the bridge has let go of it too"""
        n = len(log())
        watching.clear()
        return wait(lambda: "viewers gone" in log()[n:] if stopped else not on(), 40)
    others = ("user-a@test", "user-b@test")
    for idle in False, True, False:
        order(*others, *((US,) if PART != "none" else ()))
        how = "by the idle timer" if idle else "by Super+L"
        watching.set()
        check(wait(on, 20) is not None, f"a viewer has the desktop; the lock comes {how}")
        time.sleep(1.5)
        n = len(log())
        lock(idle)
        time.sleep(3)
        new = log()[n:]
        closes = new.count("closed by gnome-shell")
        check("stopped from GNOME" not in new, "  it isn't taken for a Stop")
        if PART == "none":
            check(closes == 1 and not on() and "GNOME closed remote access" in new, "  closed, and off while it lasts")
        else:
            check(on(), "  the viewer has the lock screen")
            check(closes == 0, f"  sessions closed: {closes}")
        unlock()
        check(wait(on, 8) is not None, "  the viewer has the desktop after the unlock")
        viewer_goes()

        # the session outlives its viewer for some seconds, and the lock falls into them
        order(*others, *((US,) if PART != "none" else ()))
        watching.set()
        wait(on, 20)
        time.sleep(1.5)
        watching.clear()
        time.sleep(1)
        lock(idle)
        time.sleep(1.5)
        watching.set()
        w = wait(on, 5)
        check((w is None) == (PART == "none"), f"  a viewer connects on the lock screen: {'off' if w is None else 'on'}")
        unlock()
        check(wait(on, 8) is not None, "  and has the desktop after the unlock")
        viewer_goes()
    for locked, d in (False, 0.5), (False, 2), (True, 1.5):
        order(*others, *((US,) if PART != "none" else ()))
        if locked and PART == "none":
            break
        watching.set()
        shared = wait(on, 20) is not None
        time.sleep(1.5)
        if locked:
            lock()
            time.sleep(2.5)
        n = len(log())
        js("T.handles.forEach(h => h.stop())")  # what the sharing indicator does
        time.sleep(d)
        if not locked:
            lock()
        back = wait(on, 3)
        unlock()
        back = wait(on, 4) if back is None else back
        check(shared and back is None and "stopped from GNOME" in log()[n:],
              "a Stop on the lock screen, then the unlock: stays off" if locked else
              f"a Stop, {d} s later the lock, then the unlock: stays off")
        check(viewer_goes(True) is not None, "  ready for the next viewer")
    check(b.poll() is None and "panicked" not in log(), "the bridge is well")
    for line in re.findall(r"asked mutter about the close: .*", log()):
        print("    ", line)
    b.terminate()
    b.wait(10)


if PART == "ext":
    extension()
elif PART == "mode":
    locks(((), (), False), ((), (), True))
else:
    bridge()
print(f"{PART}: {done - bad} passed, {bad} failed")
sys.exit(bad != 0)
