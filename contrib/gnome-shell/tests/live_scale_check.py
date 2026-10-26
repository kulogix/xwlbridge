#!/usr/bin/env python3
"""live_scale_check.py: the checks of run_live_scale.sh, from its snapshots and the shell's frame timeline.

  live_scale_check.py OUT START STEP...

For the snapshot after each live scale change (snap.N-SCALE.json) and every toolkit kind, with R = the window on
GNOME's own Xwayland, B = the same toolkit's window on the bridge (shown since the session started at START), F = a
window of that kind opened on the bridge at this scale:
  - B's X size is its client's: no X window is resized by the change (xlib, xterm, Qt 5 and Qt 6 keep theirs, as
    when the bridge starts at this scale with the window up), and GTK 3, which follows XSETTINGS' scale, has the
    size a GTK window opened at this scale has (F's);
  - B's toolkit scale is R's (the same XSETTINGS and Xft.dpi);
  - B's buffer is its X size plus the frame the bridge draws (F's), and its logical size is the buffer / S;
  - B's logical size on the desktop is F's when they have the same X size, and R's for xlib (no frame on either
    side, no toolkit that rescales);
  - B's surface was at the new S within one frame of R's (timeline.N-SCALE.json: frames the shell painted after
    its monitors changed);
  - the desktop's pointer on B's content is in B's X window, at the X point it maps to;
  - every position B's X window took for the change (xwatch.B.jsonl) is one the desktop gave the window in the new
    layout, at the new S (the timeline's frame rectangles: each position-changed and each painted frame; mutter may
    move a window twice before it paints, to its place in the new layout and then by its constraints, or put it
    in the new layout at its old logical place for a moment): it went straight to its place in the new X space, and
    followed the desktop if the desktop moved it again (to keep a window that grew on the screen). With a 0.3.0
    window extension, which sends MonitorsChanged after the desktop's reports, it is first placed at the old scale.
    Checked where S changes; a layout change at the same S (2 -> 1.25) keeps 0.3.0's way through the X screen's
    resize (the sync waits for the X screen, and a window outside the old X screen is fitted into it meanwhile).
R's X size is printed, not checked: mutter 50.1 resizes an X window it frames (and a GTK one) to keep its logical
size when the scale changes, while the window's surface stays the old buffer at 1/S until the client draws again,
and GTK 3 then scales itself once more (docs/hidpi.md).
Prints one "ok ..."/"FAIL ..." line per check and a table of what was measured.
SPDX-License-Identifier: MIT
"""
import json
import math
import os
import sys

out, start, steps = sys.argv[1], sys.argv[2], sys.argv[3:]
KINDS = os.environ.get('KINDS', 'xlib xterm gtk3 gtk3csd qt6 qt5').split()
# no window manager's frame on either side and no toolkit that rescales: the surfaces are the same size (GTK's are
# not: on GNOME's Xwayland mutter resizes a GTK window and GTK then scales it once more)
UNFRAMED = ('xlib',)
# toolkits that follow XSETTINGS' Gdk/WindowScalingFactor live: they resize themselves
RESCALING = ('gtk3', 'gtk3csd')
fails = 0


def check(name, got, want):
    global fails
    if got == want:
        print(f'ok   {name}')
    else:
        fails += 1
        print(f'FAIL {name}: got [{got}], want [{want}]')


def geom(snap, title):
    g = snap['x'].get(title, {}).get('geom', '')
    return [int(v) for v in g.split()] if g else None


def surf(snap, title):
    return next((w for w in snap['surfaces'] if w['title'] == title), None)


def final_paint(timeline, title, want):
    """The frame (counted from the monitors change) at which `title` got its final buffer and logical size."""
    seen_change = False
    paint = None
    for e in timeline:
        if e.get('event') == 'monitors':
            seen_change = True
            paint = None
            continue
        if not seen_change or e.get('title') != title or not e.get('buf'):
            continue
        if (e['buf'], e['dst']) == want:
            if paint is None:
                paint = e['paint']
        else:
            paint = None
    return paint


def first_at_scale(timeline, title, S):
    """The frame (counted from the last monitors change) at which `title`'s surface was first at S: its logical
    size its buffer / S."""
    paint = None
    for e in timeline:
        if e.get('event') == 'monitors':
            paint = None
            continue
        if e.get('title') != title or paint is not None or not e['buf'] or not e['dst']:
            continue
        if all(abs(d * S - b) < S for d, b in zip(e['dst'], e['buf'])):
            paint = e['paint']
    return paint


def positions(path, title, t0, t1):
    """The positions X window `title` moved to between monotonic times t0 and t1 (xwatch.py's log)."""
    try:
        seq = [json.loads(line) for line in open(path)]
    except OSError:
        return None
    seq = [e for e in seq if e['title'] == title]
    before = [e for e in seq if e['t'] < t0]
    last = tuple(before[-1]['geom'][:2]) if before else None
    out = []
    for e in seq:
        if t0 <= e['t'] < t1 and tuple(e['geom'][:2]) != last:
            last = tuple(e['geom'][:2])
            out.append(last)
    return out


def desk_positions(timeline, title, offset):
    """The content positions (logical) the desktop gave `title` after the last monitors change (every
    position-changed and every painted frame): its frame rectangle's origin plus `offset` (the bridge's frame around
    the content)."""
    pos = []
    for e in timeline:
        if e.get('event') == 'monitors':
            pos = []
        elif e.get('title') == title and e.get('frame'):
            pos.append((e['frame'][0] + offset[0], e['frame'][1] + offset[1]))
    return pos


try:
    step_times = [float(line.split()[1]) for line in open(f'{out}/steps.log')]
except (OSError, ValueError, IndexError):
    step_times = []

rows = []
try:
    prev = json.load(open(f'{out}/snap.start-{start}.json'))
except (OSError, ValueError):
    prev = None
for n, s in enumerate(steps, 1):
    name = f'{n}-{s}'
    try:
        snap = json.load(open(f'{out}/snap.{name}.json'))
    except (OSError, ValueError) as e:
        check(f'scale {s}: snapshot', str(e), 'present')
        continue
    try:
        timeline = json.load(open(f'{out}/timeline.{name}.json'))
    except (OSError, ValueError):
        timeline = []
    S = math.ceil(float(s))
    for k in KINDS:
        r, b, f = f'ls-{k}-R', f'ls-{k}-B', f'ls-{k}-F{n}'
        gr, gb, gf = geom(snap, r), geom(snap, b), geom(snap, f)
        sr, sb, sf = surf(snap, r), surf(snap, b), surf(snap, f)
        tr = snap['x'].get(r, {}).get('toolkit_scale')
        tb = snap['x'].get(b, {}).get('toolkit_scale')
        rows.append((s, k, gr, sr and sr['buf'], sr and sr['dst'], tr, gb, sb and sb['buf'], sb and sb['dst'], tb,
                     gf, sf and sf['buf'], sf and sf['dst']))
        tag = f'scale {s} (S = {S}), {k}'
        if not (gr and gb and sb and sb['buf'] and sb['dst']):
            check(f'{tag}: R and B are shown', (bool(gr), bool(gb), bool(sb)), (True, True, True))
            continue
        before = geom(prev, b) if prev else None
        print(f'     {tag}: X size R {gr[2:]}, B {gb[2:]} (before the change {before and before[2:]}), '
              f'opened at this scale {gf and gf[2:]}')
        if k in RESCALING:
            if gf:
                check(f'{tag}: B has the X size its toolkit gives a window opened at this scale', gb[2:], gf[2:])
        elif before:
            check(f'{tag}: B keeps its X size (no X window is resized by a scale change)', gb[2:], before[2:])
        check(f'{tag}: B\'s toolkit scale is R\'s', tb, tr)
        bw, bh = sb['buf']
        dw, dh = sb['dst']
        check(f'{tag}: B\'s logical size is its buffer / S',
              (abs(dw * S - bw) < S, abs(dh * S - bh) < S), (True, True))
        if gf and sf and sf['buf']:
            check(f'{tag}: B\'s buffer is its X size plus the frame of a window opened at this scale',
                  (bw - gb[2], bh - gb[3]), (sf['buf'][0] - gf[2], sf['buf'][1] - gf[3]))
        if gf and sf and sf['dst'] and gb[2:] == gf[2:]:
            check(f'{tag}: B\'s logical size on the desktop is that of a window of its X size opened at this scale',
                  sb['dst'], sf['dst'])
        if k in UNFRAMED and sr and sr['dst']:
            check(f'{tag}: B\'s logical size on the desktop is R\'s', sb['dst'], sr['dst'])
        if timeline:
            pr, pb = first_at_scale(timeline, r, S), first_at_scale(timeline, b, S)
            fr = final_paint(timeline, r, (sr['buf'], sr['dst'])) if sr and sr['buf'] else None
            fb = final_paint(timeline, b, (sb['buf'], sb['dst']))
            print(f'     {tag}: at the new S from frame R {pr}, B {pb}; final surface from frame R {fr}, B {fb}')
            if pr is not None:
                check(f'{tag}: B\'s surface is at the new S within one frame of R\'s', pb is not None and pb <= pr + 1,
                      True)
        prev_s = math.ceil(float(steps[n - 2])) if n > 1 else math.ceil(float(start))
        if len(step_times) >= n and timeline:
            t0 = step_times[n - 1]
            t1 = step_times[n] if len(step_times) > n else float('inf')
            pb, pr = positions(f'{out}/xwatch.B.jsonl', b, t0, t1), positions(f'{out}/xwatch.R.jsonl', r, t0, t1)
            # the frame the bridge draws around the content (logical): the margin on each side, the header above
            fx, fy, fw, fh = sb['frame']
            m = max((fw - gb[2] / S) / 2, 0)
            offset = (m, fh - m - gb[3] / S) if m else (0, 0)
            desk = desk_positions(timeline, b, offset)
            stray = [p for p in (pb or []) if not any(abs(p[0] - d[0] * S) <= S and abs(p[1] - d[1] * S) <= S
                                                     for d in desk)]
            print(f'     {tag}: X moves for the change: R {pr and len(pr)}, B {pb and len(pb)} {pb}'
                  + ('' if prev_s != S else ' (same S: not checked)'))
            if pb is not None and prev_s != S:
                check(f'{tag}: B\'s X window went only where the desktop had it, at the new S', stray, [])
        p = snap['x'].get(b, {}).get('pointer')
        if not p:
            print(f'     {tag}: no point of B\'s content is uncovered on the desktop: pointer not checked')
            continue
        # the X pointer: B's X origin + (desktop point - content origin) x S, within a pixel of S
        want = [gb[0] + (p['desk'][0] - p['content'][0]) * S, gb[1] + (p['desk'][1] - p['content'][1]) * S]
        at = p['at']
        check(f'{tag}: the desktop pointer on B is in B\'s X window', p.get('under'), b)
        check(f'{tag}: ... at the X point the desktop point maps to (X = origin + local x S)',
              all(v is not None and abs(v - w) <= S for v, w in zip(at, want)), True)
        if not all(v is not None and abs(v - w) <= S for v, w in zip(at, want)):
            print(f'     {tag}: X pointer {at}, want {want} (desktop {p["desk"]}, content at {p["content"]})')

    prev = snap

print()
print('scale kind | R: X geom, buf, dst, tk | B: X geom, buf, dst, tk | F: X geom, buf, dst')
for row in rows:
    print(' | '.join(str(v) for v in row))
sys.exit(1 if fails else 0)
