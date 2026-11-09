#!/usr/bin/env python3
"""frame_sync_report.py: the numbers of run_frame_sync.sh, from sync_probe.py's and gtk3_sync_probe.py's JSON logs,
the probe extension's desk.json and the bridge's -verbose log.

  frame_sync_report.py frame DESK TITLE X11          the window's frame "x y w h" (nothing while it is not there)
  frame_sync_report.py supported XPROP_OUTPUT        the sync atoms of _NET_SUPPORTED, as one JSON line
  frame_sync_report.py case LOG DESK X11 KIND [BLOG] one case's metrics as one JSON line (KIND: drag, anim, frames,
                                                     map, odd, never, gtk3; BLOG: B's -verbose log, for gtk3's
                                                     first commit)
  frame_sync_report.py table OUT TARGET...           the R/B table of OUT/metrics.TARGET.jsonl
  frame_sync_report.py blog BRIDGE_LOG               exit 1 when a sync window's content was committed between one
                                                     of its requests and its answer (other than at the timeout)
SPDX-License-Identifier: MIT
"""
import json
import re
import statistics
import sys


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


def cmd_case(log, desk, x11, kind, blog=None):
    j = json.load(open(log))
    ev = j['events']
    title = j['title']
    case = title.rsplit('-', 1)[0]
    x11 = x11 == 'true'
    dl = load_desk(desk)['log']
    if kind == 'drag':
        m = drag_metrics(j, ev, dl, title, x11)
    elif kind == 'frames':
        m = frames_metrics(ev)
    elif kind == 'anim':
        m = drag_metrics(j, ev, dl, title, x11)
        m.update(frames_metrics(ev))
    elif kind == 'map':
        m = map_metrics(j, ev, dl, title, x11)
    elif kind == 'odd':
        m = odd_metrics(j, ev, dl, title, x11)
    elif kind == 'never':
        m = never_metrics(ev)
    else:
        m = gtk3_metrics(j, dl, title, x11, blog)
    if kind in ('drag', 'anim', 'never', 'map', 'frames'):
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


def cmd_blog(path):
    outstanding, bad = {}, []
    n = {'requests': 0, 'answers': 0, 'timeouts': 0, 'sync commits': 0}
    for i, line in enumerate(open(path, errors='replace'), 1):
        m = re.search(r'-showwindows: (0x[0-9a-f]+) (sync request: wait|sync request answered|sync request timed out|committed a sync frame)', line)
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
    elif c == 'blog':
        sys.exit(cmd_blog(a[0]))
    else:
        sys.exit(__doc__)
