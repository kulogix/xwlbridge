#!/usr/bin/env python3
"""frame_sync_report.py: the numbers of run_frame_sync.sh, from sync_probe.py's, gtk3_sync_probe.py's and
gtk3_anim_probe.py's JSON logs, the probe extension's desk.json (and trace.jsonl, its stage trace) and the bridge's
-verbose log.

  frame_sync_report.py frame DESK TITLE X11          the window's frame "x y w h" (nothing while it is not there)
  frame_sync_report.py supported XPROP_OUTPUT        the sync atoms of _NET_SUPPORTED, as one JSON line
  frame_sync_report.py case LOG DESK X11 KIND [BLOG] one case's metrics as one JSON line (KIND: drag, anim, frames,
                                                     map, none, odd, never, gtk3, menu, spaced, gtk3anim,
                                                     gtk3spaced, dlg, dlgclick (dlg plus the parent's input notes
                                                     and ct_input's marks of oddclick), fmap); any other kind is an
                                                     error;
                                                     BLOG: B's -verbose log, for gtk3's first commit; the stage trace
                                                     of spaced, gtk3anim and gtk3spaced is trace.jsonl in LOG's
                                                     directory, and their trace rows are null when it has none)
  frame_sync_report.py table OUT TARGET...           the R/B table of OUT/metrics.TARGET.jsonl
  frame_sync_report.py black OUT                     exit 1 when mutter painted its black fullscreen background behind
                                                     one of B's windows of the fmap cases (v_frozenmap)
  frame_sync_report.py blog BRIDGE_LOG               exit 1 when a sync window's content was committed between one
                                                     of its requests and its answer (other than at the timeout)
SPDX-License-Identifier: MIT
"""
import bisect
import json
import os
import re
import statistics
import struct
import sys
import zlib


def load_desk(path):
    try:
        return json.load(open(path))
    except (OSError, ValueError):
        return {'windows': [], 'log': []}


def cmd_frame(desk, title, x11):
    d = load_desk(desk)
    for w in d['windows']:
        if w['title'] == title and str(w['x11']).lower() == x11:
            print(*w['frame'])
            return


def cmd_supported(path):
    text = open(path).read()
    names = ['_NET_WM_SYNC_REQUEST', '_NET_WM_SYNC_REQUEST_COUNTER', '_NET_WM_FRAME_DRAWN', '_NET_WM_FRAME_TIMINGS']
    atoms = set(re.findall(r'_[A-Z0-9_]+', text))
    print(json.dumps({'case': 'supported', 'sync atoms': [n for n in names if n in atoms]}))


def rnd(v, n=1):
    return None if v is None else round(v, n)


def median(xs):
    return rnd(statistics.median(xs)) if xs else None


def answered_at(ev, start, wait, extended):
    """The time of the counter write answering a request with this wait value, after start."""
    for e in ev:
        if e[0] >= start and e[1] == 'counter' and e[2] >= wait and (not extended or e[2] % 2 == 0):
            return e[0]
    return None


def drag_metrics(j, ev, desk_log, title, x11):
    reqs = [e for e in ev if e[1] == 'request']
    cfg = [e for e in ev if e[1] == 'configure']
    m = {'requests': len(reqs)}
    if reqs:
        m['first request data'] = reqs[0][2]
        m['counter at first request'] = reqs[0][3]
        m['waits'] = [r[2][2] | (r[2][3] << 32) for r in reqs][:8]
    gaps, during, answers, pacing = [], [], 0, []
    for r in reqs:
        wait = r[2][2] | (r[2][3] << 32)
        nxt = next((c for c in cfg if c[0] >= r[0]), None)
        if nxt:
            gaps.append(nxt[0] - r[0])
        ans = answered_at(ev, r[0], wait, r[2][4] == 1)
        end = ans if ans is not None else min([q[0] for q in reqs if q[0] > r[0]] + [1e18])
        during.append(sum(1 for c in cfg if r[0] <= c[0] < end))
        if ans is not None:
            answers += 1
            nc = next((c for c in cfg if c[0] > ans), None)
            if nc:
                pacing.append(nc[0] - ans)
    m['answered'] = answers
    m['request to its ConfigureNotify ms (median, max)'] = [median(gaps), rnd(max(gaps)) if gaps else None]
    m['ConfigureNotifies while unanswered (max)'] = max(during) if during else 0
    m['answer to next ConfigureNotify ms (median)'] = median(pacing)
    # the drag's resizes: the size changes from the first request on (or all of them)
    start = reqs[0][0] if reqs else 0
    sizes, last = [], None
    for c in cfg:
        if last is not None and c[2:4] != last and c[0] >= start:
            sizes.append(c)
        last = c[2:4]
    m['resizes'] = len(sizes)
    m['resizes without a request just before'] = sum(
        1 for c in sizes if not any(0 <= c[0] - r[0] < 5 for r in reqs))
    steps = [b[0] - a[0] for a, b in zip(sizes, sizes[1:])]
    m['resize step ms (median, max)'] = [median(steps), rnd(max(steps)) if steps else None]
    m['desktop size changes'] = sum(1 for e in desk_log if e['title'] == title and e['x11'] == x11 and e['ev'] == 'size')
    if cfg:
        m['final X size'] = cfg[-1][2:4]
    return m


def frame_msgs(ev):
    drawn = [e for e in ev if e[1] == 'frame_drawn']
    timings = [e for e in ev if e[1] == 'frame_timings']
    return drawn, timings


def frames_metrics(ev):
    writes = [e for e in ev if e[1] == 'counter' and e[2] % 2 == 0]
    drawn, timings = frame_msgs(ev)
    delays, tdelays, d2, d3, d4 = [], [], [], set(), set()
    per = {}
    for e in drawn:
        per.setdefault(e[2], [0, 0])[0] += 1
    for e in timings:
        per.setdefault(e[2], [0, 0])[1] += 1
    for wv in writes:
        fd = next((e for e in drawn if e[2] == wv[2] and e[0] >= wv[0]), None)
        ft = next((e for e in timings if e[2] == wv[2] and e[0] >= wv[0]), None)
        if fd:
            delays.append(fd[0] - wv[0])
        if ft:
            tdelays.append(ft[0] - wv[0])
            d2.append(ft[3])
            d3.add(ft[4])
            d4.add(ft[5])
    return {'even writes': len(writes), 'FRAME_DRAWN': len(drawn), 'FRAME_TIMINGS': len(timings),
            'serials with more than one FRAME_DRAWN or TIMINGS': sorted(s for s, (a, b) in per.items() if a > 1 or b > 1),
            'FRAME_DRAWN delay ms (median, max)': [median(delays), rnd(max(delays)) if delays else None],
            'FRAME_TIMINGS delay ms (median)': median(tdelays),
            'TIMINGS data[2] presentation offset us (median, min, max)':
                [median(d2), min(d2) if d2 else None, max(d2) if d2 else None],
            'TIMINGS data[3] refresh us': sorted(d3), 'TIMINGS data[4]': sorted(d4),
            'late (no FRAME_DRAWN within 1 s)': sum(1 for e in ev if e[1] == 'frame_drawn_late')}


def map_metrics(j, ev, desk_log, title, x11):
    m0 = next(e[0] for e in ev if e[1] == 'map')
    drawn, timings = frame_msgs(ev)
    # the window's first buffer at the desktop: its first size, which mutter sets when it applies that commit
    t_map = j['mono_t0_us'] + m0 * 1000
    sizes = [e['t'] for e in desk_log if e['title'] == title and e['x11'] == x11 and e['ev'] == 'size'
             and e['t'] >= t_map]
    m = {'FRAME_DRAWN after map': [[e[2], rnd(e[0] - m0)] for e in drawn][:4],
         'FRAME_TIMINGS after map': [[e[2], rnd(e[0] - m0), e[3:]] for e in timings][:4],
         'buffer at the desktop after map ms': rnd((sizes[0] - t_map) / 1000) if sizes else None}
    # a dialog of the window (--dialog-at): its own first buffer and first frame after its map
    dm = next((e[0] for e in ev if e[1] == 'dlg_map'), None)
    if dm is not None:
        t_dlg = j['mono_t0_us'] + dm * 1000
        dlg = [e for e in desk_log if e['title'] == title + '-dlg' and e['x11'] == x11 and e['t'] >= t_dlg]
        size = next((e['t'] for e in dlg if e['ev'] == 'size'), None)
        ff = next((e['t'] for e in dlg if e['ev'] == 'first-frame'), None)
        m['dialog buffer at the desktop after its map ms'] = rnd((size - t_dlg) / 1000) if size else None
        m['dialog first-frame after its map ms'] = rnd((ff - t_dlg) / 1000) if ff else None
    return m


def menu_metrics(j, ev, desk_log, x11):
    """--menu-at / --ortop-at (v_popupframe): each menu's first frame and first buffer at the desktop after its map.
    The desktop's windows are told apart by their frame size (a popup has no title on B), among the events of this
    target after the map and before the next one."""
    opts = j.get('opts') or []
    size = [173, 97] if '--menu-at' in opts else [161, 89]
    maps = [e[0] for e in ev if e[1] == 'menu_map']
    ffs, bufs, types = [], [], []
    for i, m in enumerate(maps):
        t0 = j['mono_t0_us'] + m * 1000
        t1 = j['mono_t0_us'] + maps[i + 1] * 1000 if i + 1 < len(maps) else float('inf')
        mine = [e for e in desk_log if e['x11'] == x11 and [e.get('w'), e.get('h')] == size and t0 <= e['t'] < t1]
        ff = next((e for e in mine if e['ev'] == 'first-frame'), None)
        sz = next((e for e in mine if e['ev'] == 'size'), None)
        ffs.append(rnd((ff['t'] - t0) / 1000) if ff else None)
        bufs.append(rnd((sz['t'] - t0) / 1000) if sz else None)
        if ff:
            types.append(ff.get('type'))
    got = [v for v in ffs if v is not None]
    return {'menus mapped': len(maps), 'menu first-frame after its map ms (each)': ffs,
            'menu first-frame after its map ms (median)': median(got),
            'menu first-frame after its map ms (mean, max)': [rnd(sum(got) / len(got)) if got else None,
                                                              rnd(max(got)) if got else None],
            'menu buffer at the desktop after its map ms (each)': bufs,
            'menu first frame never seen': len(ffs) - len(got),
            'menu desktop window type': sorted(set(types))}


def first_frame_ms(j, ev, desk_log, title, x11):
    m0 = next(e[0] for e in ev if e[1] == 'map')
    t_map = j['mono_t0_us'] + m0 * 1000
    ff = [e['t'] for e in desk_log if e['title'] == title and e['x11'] == x11 and e['ev'] == 'first-frame']
    return rnd((ff[0] - t_map) / 1000) if ff else None, m0


def odd_metrics(j, ev, desk_log, title, x11):
    ff, m0 = first_frame_ms(j, ev, desk_log, title, x11)
    even = next((e for e in ev if e[1] == 'counter' and e[2] % 2 == 0), None)
    drawn, timings = frame_msgs(ev)
    m = {'first-frame after map ms': ff,
         'even write after map ms': rnd(even[0] - m0) if even else None,
         'FRAME_DRAWN (serial, ms after map)': [[e[2], rnd(e[0] - m0)] for e in drawn][:4],
         'FRAME_TIMINGS (serial, ms after map, data[2..4])': [[e[2], rnd(e[0] - m0), e[3:]] for e in timings][:4]}
    allow = [[rnd(e[0] - m0), e[3]] for e in ev if e[1] == 'allow_commits']
    if allow:
        m['_XWAYLAND_ALLOW_COMMITS (ms after map, value)'] = allow
    return m


def never_metrics(ev):
    reqs = [e for e in ev if e[1] == 'request']
    cfg = [e for e in ev if e[1] == 'configure']
    writes = [e for e in ev if e[1] == 'counter']
    m = {'requests': len(reqs)}
    if not reqs:
        return m
    r0 = reqs[0][0]
    c0 = next((c for c in cfg if c[0] >= r0), None)
    c1 = next((c for c in cfg if c0 and c[0] > c0[0]), None)
    m['next resize after the first request ms'] = rnd(c1[0] - r0) if c1 else None
    w = writes[-1][0] if writes else None
    m['counter write after the first request ms'] = rnd(w - r0) if w else None
    m['requests before that write'] = sum(1 for r in reqs if w is None or r[0] < w)
    nxt = next((r for r in reqs if w is not None and r[0] > w), None)
    m['first request after the write ms'] = rnd(nxt[0] - w) if nxt else None
    m['resizes before the write'] = sum(1 for c in cfg if w is None or c[0] < w)
    return m


FOCUSED = 128  # GDK_WINDOW_STATE_FOCUSED


def gtk3_first_commit(blog, title):
    """B's first content commit of the window called title: the serial of its first "committed a sync frame" line
    (the window's id from its "showing" line), or None."""
    wid, serial = None, None
    try:
        lines = open(blog, errors='replace')
    except OSError:
        return None
    for line in lines:
        if wid is None:
            m = re.search(r'-showwindows: showing (0x[0-9a-f]+) "' + re.escape(title) + '"', line)
            if m:
                wid = m.group(1)
            continue
        m = re.search(r'-showwindows: ' + wid + r' committed a sync frame \S+ \(serial (\d+)\)', line)
        if m:
            serial = int(m.group(1))
            break
    return serial


def gtk3_draws(j, desk_log, title, x11, blog):
    """GTK 3's draws at map, from the show (the map-event comes after mutter's manage on R, review C7): the first
    frame on the desktop after the show, the draws before the drag and their GDK state, and on B which frame the
    bridge committed first."""
    ev = j['events']
    s0 = next((e[0] for e in ev if e[1] == 'show'), None)
    if s0 is None:
        return {}
    t_show = j['mono_t0_us'] + s0 * 1000
    ff = [e['t'] for e in desk_log if e['title'] == title and e['x11'] == x11 and e['ev'] == 'first-frame']
    drag = next((e[0] for e in ev if e[1] == 'configure' and e[0] >= s0 and e[2:4] != [400, 300]), 1e18)
    dstates = [e for e in ev if e[1] == 'dstate' and s0 <= e[0] < drag]
    draws = [e for e in ev if e[1] == 'draw' and s0 <= e[0] < drag]
    gstates = [[rnd(e[0] - s0), e[2]] for e in ev if e[1] == 'gstate' and e[0] < drag]
    focused_off = next((e[0] for e in ev if e[1] == 'gstate' and e[0] >= s0 and not e[2] & FOCUSED), None)
    layout = next((e[0] for e in ev if e[1] == 'layout' and e[0] >= s0), None)
    m = {'first-frame after show ms': rnd((ff[0] - t_show) / 1000) if ff else None,
         'draws before the drag': len(draws),
         'draws (ms after show, GDK state, GTK flags)': [[rnd(e[0] - s0), e[2], e[3]] for e in dstates][:8],
         'first draw focused': bool(dstates[0][2] & FOCUSED) if dstates else None,
         'focused -> not focused between draws': any(a[2] & FOCUSED and not b[2] & FOCUSED
                                                      for a, b in zip(dstates, dstates[1:])),
         'GDK window states (ms after show, state)': gstates[:6],
         'FOCUSED off ms after show': rnd(focused_off - s0) if focused_off is not None else None,
         'first layout ms after show': rnd(layout - s0) if layout is not None else None}
    if blog:
        serial = gtk3_first_commit(blog, title)
        m['first commit serial'] = serial
        focused = None
        if serial is not None:
            # the counter the bridge's serial is (the extended one: the last GTK names) reaching that value ends
            # the frame whose draw it carries
            idx = len(j.get('counters') or [1]) - 1
            at = next((e[0] for e in ev if e[1] in ('alarm', 'sample') and e[2] == idx and e[3] == serial), None)
            if at is not None:
                before = [e for e in ev if e[1] == 'dstate' and e[0] <= at]
                focused = bool(before[-1][2] & FOCUSED) if before else None
        m['first commit focused'] = focused
    return m


def gtk3_metrics(j, desk_log, title, x11, blog=None):
    ev = j['events']
    vals = [e for e in ev if e[1] == 'alarm'] or [e for e in ev if e[1] == 'sample' and e[2] == 1]
    m0 = next((e[0] for e in ev if e[1] == 'map'), 0)
    cfg = [e for e in ev if e[1] == 'configure']
    drag0 = next((b[0] for a, b in zip(cfg, cfg[1:]) if b[2:4] != a[2:4]), None)
    return {'counters': j.get('counters'), 'watcher events': j.get('watcher_events'),
            'final values': [e[3] for e in ev if e[1] == 'final'],
            'values in the first 300 ms after map': [[rnd(e[0] - m0), e[2], e[3]] for e in vals if e[0] - m0 < 300][:10],
            'values from the first resize on (ms after it, value)': [
                [rnd(e[0] - drag0), e[3]] for e in vals if drag0 is not None and e[0] >= drag0 - 5][:12],
            'value writes': len(vals), 'odd': sum(1 for e in vals if e[3] % 2), 'configures': len(cfg),
            'longest gap between configures ms': rnd(max([b[0] - a[0] for a, b in zip(cfg, cfg[1:])] or [0])),
            'desktop size changes': sum(1 for e in desk_log if e['title'] == title and e['x11'] == x11 and e['ev'] == 'size'),
            **gtk3_draws(j, desk_log, title, x11, blog)}


def png_rows(path):
    """(width, height, bytes per pixel, rows) of an 8-bit non-interlaced RGB or RGBA PNG (gnome-shell's
    screenshots), unfiltered, without image libraries (as png_pixel.py)."""
    data = open(path, 'rb').read()
    if data[:8] != b'\x89PNG\r\n\x1a\n':
        raise ValueError(f'{path}: not a PNG')
    at, idat, hdr = 8, b'', None
    while at < len(data):
        n = struct.unpack('>I', data[at:at + 4])[0]
        what, body = data[at + 4:at + 8], data[at + 8:at + 8 + n]
        if what == b'IHDR':
            hdr = struct.unpack('>IIBBBBB', body)
        elif what == b'IDAT':
            idat += body
        elif what == b'IEND':
            break
        at += 12 + n
    w, h, depth, ctype, _, _, interlace = hdr
    if depth != 8 or interlace != 0 or ctype not in (2, 6):
        raise ValueError(f'{path}: unsupported PNG')
    bpp = 3 if ctype == 2 else 4
    stride = w * bpp
    raw, rows, prev = zlib.decompress(idat), [], bytearray(stride)
    at = 0
    for _ in range(h):
        kind, line = raw[at], bytearray(raw[at + 1:at + 1 + stride])
        at += 1 + stride
        if kind == 2:
            line = bytearray((a + b) & 0xff for a, b in zip(line, prev))
        elif kind in (1, 3, 4):
            for i in range(stride):
                a = line[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                if kind == 1:
                    line[i] = (line[i] + a) & 0xff
                elif kind == 3:
                    line[i] = (line[i] + (a + b) // 2) & 0xff
                else:
                    p = a + b - c
                    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                    line[i] = (line[i] + (a if pa <= pb and pa <= pc else (b if pb <= pc else c))) & 0xff
        rows.append(line)
        prev = line
    return w, h, bpp, rows


def colour_px(path, colours):
    """How many pixels of each colour (rrggbb) the screenshot has, sampled every second pixel each way and
    counted x4 (the review's count), or None without the shot."""
    try:
        w, h, bpp, rows = png_rows(path)
    except (OSError, ValueError, TypeError, zlib.error, struct.error):
        return None
    want = {bytes.fromhex(c): c for c in colours}
    n = dict.fromkeys(colours, 0)
    for y in range(0, h, 2):
        r = rows[y]
        for x in range(0, w * bpp, 2 * bpp):
            c = want.get(bytes(r[x:x + 3]))
            if c:
                n[c] += 4
    return [n[c] for c in colours]


def dlg_metrics(j, ev, desk_log, title, x11, out, click):
    """The dialog cases (sync_probe.py --dialog-at: the dialog TITLE-dlg of the window TITLE): when the dialog is
    shown and its first frame comes after its own map, its offset from centred on the parent's first-frame rect
    (place.c: the parent's centre across, a third of the height difference down), its rect relative to the parent's
    at the last state row (an attached modal dialog is centred on both axes instead), the final focus, the parent's
    FRAME_DRAWN after its even write, and the screenshot's dialog (cc6633) and parent (3366cc) pixels. With click
    (oddclick): the parent's input notes, ct_input.py's marks and the focus around the even write."""
    t0 = j['mono_t0_us']
    m0 = next(e[0] for e in ev if e[1] == 'map')
    dm = next((e[0] for e in ev if e[1] == 'dlg_map'), None)
    even = next((e[0] for e in ev if e[1] == 'counter' and e[2] % 2 == 0), None)
    par, dlg = title, title + '-dlg'
    rows = [e for e in desk_log if e.get('title') in (par, dlg) and e.get('x11') == x11]
    ms = lambda e: (e['t'] - t0) / 1000  # the probe's clock (ms since its start)
    first = lambda name, kind: next((e for e in rows if e['title'] == name and e['ev'] == kind), None)
    ff, pff = first(dlg, 'first-frame'), first(par, 'first-frame')
    states = [e for e in rows if e['ev'] == 'state']
    shown = next((e for e in states if e['title'] == dlg and e['state'][0]), None)
    last = {}
    for e in states:
        last[e['title']] = e['state']
    lp, ld = last.get(par), last.get(dlg)
    focus = 'dialog' if ld and ld[3] else ('parent' if lp and lp[3] else None)
    off = None
    if ff and pff and ff.get('frame') and pff.get('frame'):
        px, py, pw, ph = pff['frame']
        dx, dy, dw, dh = ff['frame']
        off = [dx - (px + pw // 2 - dw // 2), dy - (py + int((ph - dh) / 3))]
    drawn, _ = frame_msgs(ev)
    m = {'dialog shown after its map ms': rnd(ms(shown) - dm) if shown and dm is not None else None,
         'dialog first-frame after its map ms': rnd(ms(ff) - dm) if ff and dm is not None else None,
         'parent first-frame after map ms': rnd(ms(pff) - m0) if pff else None,
         'dialog offset from centred on the parent': off,
         'dialog rect from the parent at the end (dx, dy)':
             [ld[4][0] - lp[4][0], ld[4][1] - lp[4][1]] if ld and lp else None,
         'final focus': focus,
         'even write after map ms': rnd(even - m0) if even is not None else None,
         'parent FRAME_DRAWN after the even write (serial, ms)':
             [[e[2], rnd(e[0] - even)] for e in drawn if even is not None and e[0] >= even][:2],
         'parent FRAME_DRAWN before the even write': len([e for e in drawn if even is None or e[0] < even])}
    for name in ('freeze', 'before', 'shown'):
        shot = os.path.join(out, f'{title}-{name}.png')
        if os.path.exists(shot):
            m[f'{name} shot px (dialog cc6633, parent 3366cc)'] = colour_px(shot, ['cc6633', '3366cc'])
            break
    if not click:
        return m
    marks = {}
    try:
        for line in open(os.path.join(out, f'input-{title}.log')):
            p = line.split()
            if len(p) == 3 and p[0] == 'mark':
                marks[p[1]] = rnd(float(p[2]) * 1000 - t0 / 1000 - m0)
    except OSError:
        pass
    thaw = even if even is not None else float('inf')
    dfocus = next((ms(e) for e in states if e['title'] == dlg and e['state'][3]), None)
    notes = [e for e in ev if e[1] in ('press', 'focus_in', 'focus_out', 'key')]
    frozen_states = [e for e in states if e['title'] == dlg and ms(e) < thaw]
    m.update({
        'input marks (ms after map)': {k: marks[k] for k in ('click1', 'click2', 'key', 'click3') if k in marks},
        'parent notes (ms after map, kind)': [[rnd(e[0] - m0), e[1]] for e in notes],
        'dialog focused after map ms': rnd(dfocus - m0) if dfocus is not None else None,
        'parent ButtonPress during the freeze': len([e for e in notes if e[1] == 'press' and e[0] < thaw]),
        'parent FocusIn after the dialog focused, during the freeze': len(
            [e for e in notes if e[1] == 'focus_in' and dfocus is not None and dfocus <= e[0] < thaw]),
        'dialog has the keyboard at the even write': bool(frozen_states and frozen_states[-1]['state'][3]),
        'parent ButtonPress after the even write': len([e for e in notes if e[1] == 'press' and e[0] >= thaw]),
        'click3 mark before the probe ended': (marks.get('click3') is not None and ev
                                               and marks['click3'] < ev[-1][0] - m0)})
    return m


def blanks_logged(blog, title):
    """How many invisible first commits B's log has for the window called title: [placed, committed again]."""
    wid, n = None, [0, 0]
    for line in open(blog, errors='replace'):
        m = re.search(r'-showwindows: showing (0x[0-9a-f]+) "([^"]*)"', line)
        if m:
            wid = m.group(1) if m.group(2) == title else (None if m.group(1) == wid else wid)
        elif wid and f'-showwindows: {wid} is frozen by its sync counter before its first frame: placed' in line:
            n[0] += 1
        elif wid and f"-showwindows: {wid}'s invisible first commit again" in line:
            n[1] += 1
    return n


def fmap_metrics(j, desk_log, title, x11, out, blog=None):
    """v_frozenmap's cases: a window (TITLE, painting 3366cc) mapped over a big one that has the keyboard
    (under-TITLE, 888888) and frozen at its map, or slow to draw. All times are ms after its map: when the desktop
    places, shows, focuses and lists it, what its client and the other one receive, its map effect (ANIM=1), when its
    content arrives, and which window gets the keys and the click made meanwhile (ct_input.py's marks)."""
    ev, t0 = j['events'], j['mono_t0_us']
    m0 = next(e[0] for e in ev if e[1] in ('map', 'show'))
    t_map = t0 + m0 * 1000
    me, under = title + ('/R' if x11 else '/B'), 'under-' + title
    rel = lambda t: rnd((t - t_map) / 1000)
    own = [e for e in desk_log if e.get('title') == title and e.get('x11') == x11]
    states = [e for e in own if e['ev'] == 'state']
    worlds = [e for e in desk_log if e['ev'] == 'world' and e['t'] >= t_map]
    try:
        uj = json.load(open(os.path.join(out, under + '.json')))
    except (OSError, ValueError):
        uj = {'mono_t0_us': t0, 'events': []}
    uev = [[(uj['mono_t0_us'] + e[0] * 1000 - t_map) / 1000] + e[1:] for e in uj['events']]  # on the window's clock
    mine = [[e[0] - m0] + e[1:] for e in ev]
    at = lambda rows, kind, *v: next((rnd(e[0]) for e in rows if e[1] == kind and e[0] >= 0 and list(e[2:2 + len(v)]) == list(v)), None)
    world_at = lambda f: next((rel(e['t']) for e in worlds if f(e)), None)
    state_at = lambda f: next((rel(e['t']) for e in states if f(e['state'])), None)
    # the first content: the even write that ends the freeze, or the end of the first draw
    ready = next((e[0] for e in mine if e[1] == 'counter' and e[2] % 2 == 0 and e[0] > 0), None)
    if ready is None:
        ready = next((e[0] for e in mine if e[1] in ('draw', 'draw_end') and e[0] >= 0), None)
    paints, dmg, _, fx, drawn = load_trace(os.path.join(out, 'trace.jsonl'), fx=True)
    drawn = drawn.get((title, x11), [])
    # the first commit after that which the next paint shows as more than the bridge's invisible first commit (its
    # 1x1 buffer: one of them can still come just after the end of a short freeze)
    # (a window another one covers is not repainted: its last commit then, and nothing on the stage)
    late = [t for t in dmg.get((title, x11), []) if t >= t_map + (ready or 0) * 1000]
    first_dmg, content = late[-1] if late else None, None
    for t in late:
        paint = after(paints, t)
        until = after(paints, (paint or 0) + 1) or float('inf')  # (a paint's drawn rows are logged after it)
        shown = [e for e in drawn if e[0] < until]
        if paint is not None and (x11 or not shown or shown[-1][1] != 1):
            first_dmg, content = t, paint
            break
    fxs = [e for e in fx if e[1] == title and e[2] == x11 and e[0] >= t_map]
    moving = [e for e in fxs if e[3:] != [1, 1, 255]]
    still = next((e for e in fxs if moving and e[0] > moving[0][0] and e[3:] == [1, 1, 255]), None)
    frozen = [e for e in worlds if ready is None or rel(e['t']) < ready]
    ff = next((e for e in own if e['ev'] == 'first-frame'), None)
    m = {'content ready (even write, or drawn)': rnd(ready),
         'placed: frame': next(([rel(e['t']), e['state'][4]] for e in states if e['state'][4][2] > 0), None),
         'mapped by mutter': state_at(lambda s: s[0]), 'actor visible': state_at(lambda s: s[1]),
         'focused on the desktop': world_at(lambda e: e['focus'] == me),
         'client FocusIn': at(mine, 'focus_in'), 'the other window FocusOut': at(uev, 'focus_out'),
         '_NET_ACTIVE_WINDOW names it': at(mine, 'active', 'self'),
         'top of _NET_CLIENT_LIST_STACKING': at(mine, 'stacking', 0),
         'top of the desktop stack': world_at(lambda e: bool(e['stack']) and e['stack'][-1] == me),
         'in alt-tab': world_at(lambda e: me in e['tab']), 'first in alt-tab': world_at(lambda e: e['tab'][:1] == [me]),
         'its app runs (dash)': world_at(lambda e: me in e['apps']),
         'desktop during the freeze: focus, top, alt-tab': [frozen[-1]['focus'], (frozen[-1]['stack'] or [None])[-1],
                                                            frozen[-1]['tab']] if frozen else None,
         'overview during the freeze': next((e['overview'] for e in reversed(frozen) if 'overview' in e), None),
         'map effect: first and last scaled paint': [rel(moving[0][0]), rel(still[0]) if still else None] if moving else None,
         'content applied': rel(first_dmg) if first_dmg is not None else None,
         'content on the stage': rel(content) if content is not None else None,
         'content on the stage after it was ready': rnd(rel(content) - ready) if content is not None and ready is not None else None,
         'first-frame': rel(ff['t']) if ff else None,
         'first frame rect': ff['frame'] if ff else None,
         'FRAME_DRAWN': [[e[2], rnd(e[0])] for e in mine if e[1] == 'frame_drawn'][:3]}
    marks = []
    try:
        for line in open(os.path.join(out, 'kbd.log')):
            p = line.split()
            if len(p) == 3 and p[0] == 'mark' and p[1].endswith('-' + title):
                marks.append((p[1][:-len(title) - 1], (float(p[2]) * 1e6 - t_map) / 1000))
    except OSError:
        pass
    for i, (name, t) in enumerate(marks):
        # until the next mark: a GTK 3 client reads its events after its slow draw
        t1 = marks[i + 1][1] if i + 1 < len(marks) else float('inf')
        got = [who for who, rows in (('it', mine), ('the other window', uev))
               for e in rows if e[1] in ('key', 'press') and t <= e[0] < t1 and (e[1] == 'press') == (name[:5] == 'click')]
        m[f'{name[:-1]} {name[-1]}: when, who got it'] = [rnd(t), got]
    if worlds:
        m['at the end: focus, top'] = [worlds[-1]['focus'], (worlds[-1]['stack'] or [None])[-1]]
        # (the rows after the probe's end are of its closing)
        end = next((e for e in reversed(worlds) if rel(e['t']) < mine[-1][0] and me in e['stack']), worlds[-1])
        m['at the end: focus, top'] = [end['focus'], end['stack'][-1] if end['stack'] else None]
    if blog:
        m['invisible first commits (bridge log)'] = blanks_logged(blog, title)
    # mutter's black background over the monitor (B only): from which paint (true) to which (false)
    black = [[rel(e[0]), e[2]] for i, e in enumerate(drawn) if e[2] != (i > 0 and drawn[i - 1][2])]
    if not x11:
        m['black background painted'] = black
    if '--fullscreen-after' in j.get('opts', []):
        m['asks'] = [[e[2], rnd(e[0])] for e in mine if e[1] == 'ask']
        m['_NET_WM_STATE, as it changes'] = [[rnd(e[0]), e[2]] for e in mine if e[1] == 'wm_state']
        m['the client is configured'] = [[rnd(e[0]), e[2:]] for e in mine if e[1] == 'configure' and e[0] >= 0]
        rects = []
        for e in states:
            if not rects or rects[-1][1] != e['state'][4]:
                rects.append([rel(e['t']), e['state'][4]])
        m['frame on the desktop, as it changes'] = rects
    m['demands attention'] = any(len(e['state']) > 7 and e['state'][7] for e in states)
    shot = next((rel(e['t']) for e in desk_log if e['ev'] == 'shot' and e['title'].endswith(f'/{title}-freeze.png')), None)
    m['the freeze shot, taken while the counter was odd'] = [shot, '--odd-at-map' in j.get('opts', []) and None not in (shot, ready)
                                                             and shot < ready]
    for name in ('freeze', 'thawed'):
        shot = os.path.join(out, f'{title}-{name}.png')
        if os.path.exists(shot):
            m[f'{name} shot px (3366cc, 888888, 000000)'] = colour_px(shot, ['3366cc', '888888', '000000'])
    return m


def load_trace(path, fx=False):
    """The probe extension's stage trace: paints (us, sorted), damaged times by window title (sorted) and presented
    times (us, sorted); empty when there is no trace (TRACE=0). With fx, damaged times by (title, x11), the map
    effect's rows [us, title, x11, scale x, scale y, opacity] and, by (title, x11), what the paints had of each window
    as it changed ([us, its buffer's width, mutter's black background]) as well."""
    paints, dmg, pres, fxs, drawn = [], {}, [], [], {}
    try:
        f = open(path, errors='replace')
    except OSError:
        return (paints, dmg, pres, fxs, drawn) if fx else (paints, dmg, pres)
    with f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                e = json.loads(line)
            except ValueError:
                continue  # the extension appends batches: a line cut by a kill is not a frame
            if e[1] == 'paint':
                paints.append(e[0])
            elif e[1] == 'presented':
                pres.append(e[0])
            elif e[1] == 'damaged':
                dmg.setdefault((e[2], e[3]) if fx else e[2], []).append(e[0])
            elif e[1] == 'drawn':
                drawn.setdefault((e[2], e[3]), []).append([e[0]] + e[4:])
            elif e[1] == 'fx':
                fxs.append([e[0]] + e[2:])
    for v in dmg.values():
        v.sort()
    return (sorted(paints), dmg, sorted(pres), fxs, drawn) if fx else (sorted(paints), dmg, sorted(pres))


def after(a, t):
    """The first element of the sorted list a after t."""
    i = bisect.bisect_right(a, t)
    return a[i] if i < len(a) else None


def pct(xs, q):
    if not xs:
        return None
    xs = sorted(xs)
    return rnd(xs[min(len(xs) - 1, int(len(xs) * q))])


def pacing(m, ev, rate_rows=False):
    """How the target paces a window's frames: its FRAME_DRAWN delay in refresh intervals and how many frames were
    presented before their FRAME_DRAWN; with rate_rows (the animation) also whether the display paces them at all
    (C0a: an unpaced R is mutter's virtual monitor presenting every frame at once, a fake swap)."""
    # the window's own serials only: serial 0 is the compositor's presentation of the window at its map (the message
    # goes to the event window, so a client reads every window's)
    drawn = [e for e in ev if e[1] == 'frame_drawn' and e[2] > 0]
    timings = [e for e in ev if e[1] == 'frame_timings' and e[2] > 0]
    refresh = [e[4] for e in timings if e[4]]
    us = statistics.median(refresh) if refresh else None
    first = {}
    for e in drawn:
        first.setdefault(e[2], e[0])
    # the probe's event times are ms (sync_probe.py's ms()); the delays are ms and the rate per second
    writes = [e for e in ev if e[1] == 'counter' and e[2] % 2 == 0]
    delay = [first[e[2]] - e[0] for e in writes if e[2] in first]
    m['refresh us (median of nonzero TIMINGS data[3])'] = int(round(us)) if us else None
    m['FRAME_DRAWN delay in refresh intervals (median)'] = rnd(1000.0 * statistics.median(delay) / us, 1) \
        if delay and us else None
    t2 = [e[3] for e in timings]
    m['presented before FRAME_DRAWN (data[2] <= 0) n/N'] = '%d/%d' % (
        sum(1 for v in t2 if v is not None and v <= 0), len(t2))
    if not rate_rows:
        return
    rate = None
    if len(writes) > 1:
        span = (writes[-1][0] - writes[0][0]) / 1000.0
        rate = (len(writes) - 1) / span if span > 0 else None
    m['even writes/s'] = rnd(rate)
    pace = None if rate is None or not us else rate <= 1.5e6 / us
    m['paced by the display'] = pace
    m['pacing'] = None if pace is None else ('paced' if pace else 'unpaced: mutter-paced virtual monitor (fake swap)')


def probe_us(j):
    """The probe's events on the desktop's clock: sync_probe.py records ms since its start and the JSON's
    mono_t0_us is that start as GLib.get_monotonic_time() (us) — the domain of trace.jsonl and desk.json. The
    conversion t0 + e[0] * 1000, then the kind and data."""
    t0 = j['mono_t0_us']
    return [[t0 + e[0] * 1000] + e[1:] for e in j['events']]


def gtk_animation_draws(ev_us):
    """A GTK 3 probe's animated draws (its events on the desktop clock): those after START_MS (500 ms) past
    its map."""
    map_t = next((e[0] for e in ev_us if e[1] == 'map'), 0)
    return [e for e in ev_us if e[1] == 'draw' and e[0] > map_t + 500000]


def spaced_metrics(j, paints, dmg, title):
    """Timer-driven gtk-like frames: per frame its even write, its FRAME_DRAWN, and when its content is on the stage
    (the first stage paint after the window's content commit that follows the frame's odd write: the rule of
    v_fdlate's analysis)."""
    ev = probe_us(j)
    counters = [(e[0], e[2]) for e in ev if e[1] == 'counter']
    odd = {v: t for t, v in counters if v % 2 == 1}
    drawn = {}
    for e in ev:
        if e[1] == 'frame_drawn':
            drawn.setdefault(e[2], e[0])
    evens = [(t, v) for t, v in counters if v % 2 == 0 and v > 0]
    gaps = [(b[0] - a[0]) / 1000 for a, b in zip(evens, evens[1:])]  # the cadence the probe made (--frame-every)
    dm = dmg.get(title, [])
    fd, firstpaint, content, empty = [], [], [], 0
    for t, v in evens:
        if v in drawn:
            fd.append((drawn[v] - t) / 1000)
        dk = after(dm, odd.get(v - 1, t))
        fp = after(paints, t)
        if fp is not None:
            firstpaint.append((fp - t) / 1000)
        if dk is not None:
            cp = after(paints, max(dk, t))
            if cp is not None:
                content.append((cp - t) / 1000)
                if fp is not None and cp > fp:
                    empty += 1
    out = {'frames': len(evens),
           'even write interval ms (median, p90)': [median(gaps), pct(gaps, 0.9)],
           'FRAME_DRAWN delay ms (median, p90)': [median(fd), pct(fd, 0.9)],
           'even write -> first stage paint ms (median)': median(firstpaint),
           'even write -> frame on the stage ms (median, p90)': [median(content), pct(content, 0.9)],
           'first paint after the even write without the frame (n/N)': '%d/%d' % (empty, len(evens)) if paints else None}
    pacing(out, j['events'])
    return out


def gtk3anim_metrics(j, paints, dmg, title):
    """A GTK 3 animation (its draws on the desktop clock): its draws per second and their interval, the stage paints
    while it runs (and how many of them show no new frame of the window: no 'damaged' since the paint before), the
    interval from a stage paint to the next draw, from a draw to the window's next content commit ('damaged', within
    50 ms) and from that draw to the first stage paint after that commit (the C0b row: when the frame is on the
    stage)."""
    ev = probe_us(j)
    draws = [e[0] for e in gtk_animation_draws(ev)]
    dm = dmg.get(title, [])
    span = (draws[-1] - draws[0]) / 1e6 if len(draws) > 1 else 0
    # the stage paints while the animation runs
    first = bisect.bisect_left(paints, draws[0]) if draws else len(paints)
    runs = [k for k in range(first, len(paints)) if paints[k] <= draws[-1]]
    noframe = sum(1 for k in runs
                  if bisect.bisect_right(dm, paints[k]) == bisect.bisect_right(dm, paints[k - 1] if k else 0))
    p2d, d2dmg, d2stage = [], [], []
    for x in draws:
        fp = after(paints, x)
        if fp is not None:
            p2d.append((fp - x) / 1000)
        dk = after(dm, x)
        if dk is not None and dk - x < 50000:
            d2dmg.append((dk - x) / 1000)
            cp = after(paints, dk)
            if cp is not None:
                d2stage.append((cp - x) / 1000)
    # the frame timings the client got: gtk3_anim_probe.py's own list [counter, frame time us, presented us, refresh us]
    refresh = [e[3] for e in j.get('timings', []) if e[0] > 0 and len(e) > 3 and e[3]]
    return {'draws (after START_MS)': len(draws),
            'frames/s inside the animation window': rnd(len(draws) / span) if span else None,
            'draw interval ms (median)': median([(b - a) / 1000 for a, b in zip(draws, draws[1:])]),
            'host stage paints/s inside the window': rnd(len(runs) / span) if span and paints else None,
            'host paints without a new frame (n/N)': '%d/%d' % (noframe, len(runs)) if paints else None,
            'stage paint -> next draw ms (median, p90)': [median(p2d), pct(p2d, 0.9)],
            'draw -> next damaged ms (median, p90)': [median(d2dmg), pct(d2dmg, 0.9)],
            'draw -> frame on the stage ms (median, p90)': [median(d2stage), pct(d2stage, 0.9)],
            'refresh us (median of frame timings)': int(round(statistics.median(refresh))) if refresh else None}


def gtk3spaced_metrics(j, paints, dmg, title):
    """A GTK 3 timed redraw: when the frame each draw makes reaches the stage (its next content commit within 50 ms,
    then the first stage paint after it), and the draw to the first stage paint."""
    ev = probe_us(j)
    draws = [e[0] for e in gtk_animation_draws(ev)]
    dm = dmg.get(title, [])
    lat, fpl = [], []
    for x in draws:
        dk = after(dm, x)
        if dk is not None and dk - x < 100000:
            cp = after(paints, dk)
            if cp is not None:
                lat.append((cp - x) / 1000)
        fp = after(paints, x)
        if fp is not None:
            fpl.append((fp - x) / 1000)
    return {'draws (after START_MS)': len(draws), 'queued': sum(1 for e in ev if e[1] == 'queued'),
            'draw -> first stage paint ms (median)': median(fpl),
            'draw -> frame on the stage ms (median, p90)': [median(lat), pct(lat, 0.9)]}


KINDS = ('drag', 'frames', 'anim', 'map', 'none', 'odd', 'never', 'gtk3', 'menu', 'spaced', 'gtk3anim', 'gtk3spaced',
         'dlg', 'dlgclick', 'fmap')


def cmd_case(log, desk, x11, kind, blog=None):
    if kind not in KINDS:  # every kind is dispatched below: an unknown one must not fall into another's metrics
        sys.exit('frame_sync_report.py: unknown case kind %r (one of %s)' % (kind, ', '.join(KINDS)))
    j = json.load(open(log))
    ev = j['events']
    title = j['title']
    case = title.rsplit('-', 1)[0]
    x11 = x11 == 'true'
    dl = load_desk(desk)['log']
    paints, dmg = [], {}
    if kind in ('spaced', 'gtk3anim', 'gtk3spaced'):  # the stage trace: the run's, beside the case log
        paints, dmg, _ = load_trace(os.path.join(os.path.dirname(os.path.abspath(log)), 'trace.jsonl'))
    if kind == 'drag':
        m = drag_metrics(j, ev, dl, title, x11)
    elif kind == 'frames':
        m = frames_metrics(ev)
        pacing(m, ev)
    elif kind == 'anim':
        m = drag_metrics(j, ev, dl, title, x11)
        m.update(frames_metrics(ev))
        pacing(m, ev, rate_rows=True)
    elif kind in ('map', 'none'):
        m = map_metrics(j, ev, dl, title, x11)
    elif kind == 'odd':
        m = odd_metrics(j, ev, dl, title, x11)
    elif kind == 'menu':
        m = menu_metrics(j, ev, dl, x11)
    elif kind == 'never':
        m = never_metrics(ev)
    elif kind in ('dlg', 'dlgclick'):
        m = dlg_metrics(j, ev, dl, title, x11, os.path.dirname(os.path.abspath(log)), kind == 'dlgclick')
    elif kind == 'fmap':
        if j.get('backend', 'X11Display') != 'X11Display':
            print(json.dumps({'case': case, 'error': 'not on X11 (GDK backend %s)' % j.get('backend')}))
            return
        m = fmap_metrics(j, dl, title, x11, os.path.dirname(os.path.abspath(log)), blog)
    elif kind == 'gtk3':
        m = gtk3_metrics(j, dl, title, x11, blog)
    elif kind == 'spaced':
        m = spaced_metrics(j, paints, dmg, title)
    elif kind in ('gtk3anim', 'gtk3spaced'):
        if j.get('backend') != 'X11Display':  # run_frame_sync.sh runs them with GDK_BACKEND=x11: say so if not
            print(json.dumps({'case': case, 'error': 'not on X11 (GDK backend %s)' % j.get('backend')}))
            return
        m = (gtk3anim_metrics if kind == 'gtk3anim' else gtk3spaced_metrics)(j, paints, dmg, title)
    else:
        raise SystemExit(f'frame_sync_report.py: unknown case kind {kind}')
    if kind in ('drag', 'anim', 'never', 'map', 'frames', 'none', 'menu'):
        ff, _ = first_frame_ms(j, ev, dl, title, x11)
        m['first-frame after map ms'] = ff
    print(json.dumps({'case': case, **m}))


def cmd_table(out, targets):
    rows = {}
    order = []
    for t in targets:
        for line in open(f'{out}/metrics.{t}.jsonl'):
            line = line.strip()
            if not line:
                continue
            m = json.loads(line)
            case = m.pop('case')
            for k, v in m.items():
                key = (case, k)
                if key not in rows:
                    rows[key] = {}
                    order.append(key)
                rows[key][t] = v
    print('| case | metric | ' + ' | '.join(targets) + ' |')
    print('|---|---|' + '---|' * len(targets))
    for key in order:
        cells = [json.dumps(rows[key].get(t)) if t in rows[key] else '-' for t in targets]
        print(f'| {key[0]} | {key[1]} | ' + ' | '.join(cells) + ' |')


def cmd_black(out):
    """v_frozenmap: mutter paints the whole monitor black behind a window that acked a fullscreen configure and has no
    opaque content (meta-window-actor-wayland.c, maybe_configure_black_background), so B's invisible first commit must
    never ack one. Fails when a paint had that background behind one of the fmap windows of B (the stage trace), or
    when more than half of the desktop is black in the screenshot taken while the window's counter was odd."""
    shot, frozen = 'freeze shot px (3366cc, 888888, 000000)', 'the freeze shot, taken while the counter was odd'
    bad = n = 0
    try:
        rows = [json.loads(x) for x in open(f'{out}/metrics.B.jsonl') if x.strip()]
    except OSError:
        return 0
    for m in rows:
        if frozen not in m:
            continue
        n += 1
        if m.get('black background painted'):
            bad += 1
            print(f"FAIL {m['case']}-B: mutter painted its black background: {m['black background painted']} (ms after the map, on or off)")
        elif m[frozen][1] and m.get(shot):
            with open(f"{out}/{m['case']}-B-freeze.png", 'rb') as f:
                w, h = struct.unpack('>II', f.read(24)[16:])
            if 2 * m[shot][2] > w * h:
                bad += 1
                print(f"FAIL {m['case']}-B: the desktop is black during the freeze ({m[shot][2]} of {w * h} px)")
    if n and not bad:
        print(f'ok   no black background behind a window of B ({n} windows)')
    return 1 if bad else 0


def cmd_blog(path):
    """A request pending when its window goes away goes with it: the next window may get the same id."""
    outstanding, bad = {}, []
    n = {'requests': 0, 'answers': 0, 'timeouts': 0, 'gone with the window': 0, 'sync commits': 0}
    for i, line in enumerate(open(path, errors='replace'), 1):
        m = re.search(r'-showwindows: (0x[0-9a-f]+) (sync request: wait|sync request answered|sync request timed out|committed a sync frame|went away after)', line)
        if not m:
            continue
        w, what = m.groups()
        if what == 'sync request: wait':
            n['requests'] += 1
            outstanding[w] = i
        elif what == 'sync request answered':
            n['answers'] += 1
            outstanding.pop(w, None)
        elif what == 'sync request timed out':
            n['timeouts'] += 1
            outstanding.pop(w, None)
        elif what == 'went away after':
            n['gone with the window'] += outstanding.pop(w, None) is not None
        else:
            n['sync commits'] += 1
            if w in outstanding:
                bad.append(f'line {i}: {line.strip()} (request at line {outstanding[w]})')
    print('  ' + ', '.join(f'{k} {v}' for k, v in n.items()))
    for b in bad[:20]:
        print('FAIL a content commit inside a request:', b)
    if not bad:
        print('ok   no content commit of a sync window between a request and its answer')
    return 1 if bad else 0


if __name__ == '__main__':
    c, a = sys.argv[1], sys.argv[2:]
    if c == 'frame':
        cmd_frame(*a)
    elif c == 'supported':
        cmd_supported(*a)
    elif c == 'case':
        cmd_case(*a)
    elif c == 'table':
        cmd_table(a[0], a[1:])
    elif c == 'black':
        sys.exit(cmd_black(a[0]))
    elif c == 'blog':
        sys.exit(cmd_blog(a[0]))
    else:
        sys.exit(__doc__)
