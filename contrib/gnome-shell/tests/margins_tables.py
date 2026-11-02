#!/usr/bin/env python3
"""margins_tables.py OUT: README-margins.md's tables (Markdown) from a run_margins.sh run kept in OUT.

Each cell is what happened at that point: the resize edge (W, NE, ...), `move`, `max` (maximised),
`client` (the X client got the press; for a GTK 4 window `app`, its own press), `dead` (the window
took the press and nothing happened), `through` (the press went past the window, to the desktop).
Python 3 standard library only. SPDX-License-Identifier: MIT
"""
import csv
import os
import re
import sys

WHO = {'R': 'R (GNOME\'s Xwayland)', 'B': 'B (bridge)', 'G': 'GTK 4 header bar', 'P': 'GTK 4 plain'}


def rows(path):
    if not os.path.exists(path):
        return []
    with open(path) as f:
        r = list(csv.reader(f, delimiter='\t'))
    if r and r[0] and r[0][0] == 'who':
        r = r[1:]
    keys = ['who', 'point', 'x', 'y', 'press', 'pressxy', 'drag', 'pick', 'cursor', 'before', 'after', 'blog']
    return [dict(zip(keys, x)) for x in r if len(x) >= 8]


def code(r):
    d = r['drag']
    if d.startswith('resize '):
        return d[7:]
    if d in ('move', 'gone'):
        return d
    if d == 'maximize':
        return 'max'
    if r['press'] != '0':
        return 'app' if r['who'] in 'GP' else 'client'
    return 'dead' if r['pick'] == 'win' else 'through'


def table(head, lines):
    out = ['| ' + ' | '.join(head) + ' |', '|' + '---|' * len(head)]
    out += ['| ' + ' | '.join(str(c) for c in line) + ' |' for line in lines]
    return '\n'.join(out) + '\n'


def by_window(rs):
    w = {}
    for r in rs:
        w.setdefault(r['who'], {})[r['point']] = r
    return w


def main():
    out = sys.argv[1]
    zones = by_window(rows(f'{out}/zones.tsv'))
    who = [k for k in 'RBGP' if k in zones]
    head = ['point'] + [WHO[k] for k in who]
    cell = lambda k, p: code(zones[k][p]) if p in zones.get(k, {}) else '-'
    print('### f. Mid-edge, pixel centres (d px outside; 0 = the frame\'s outermost pixel, < 0 inside)\n')
    for side, name in (('L', 'left'), ('R', 'right'), ('T', 'top'), ('B', 'bottom')):
        pts = sorted({p for k in who for p in zones[k] if re.fullmatch(side + r'[+-]\d+c', p)},
                     key=lambda p: int(p[1:-1]))
        if pts:
            print(f'{name}:\n')
            print(table(['d'] + [WHO[k] for k in who], [[p[1:-1]] + [cell(k, p) for k in who] for p in pts]))
    pts = [p for p in zones.get('R', {}) if re.fullmatch(r'[LRTB][+-]\d+i', p)]
    if pts:
        print('### f. Mid-edge, exact integer positions (a pixel\'s top-left corner)\n')
        print(table(head, [[p] + [cell(k, p) for k in who] for p in pts]))
    corner = [p for p in zones.get('R', {}) if re.fullmatch(r'(NW|NE|SW|SE)\.[TLRB]\+3@\d+c', p)]
    if corner:
        print('### f. Along each edge near its corners, 3 px outside, k px from the corner\n')
        print(table(head, [[p] + [cell(k, p) for k in who] for p in corner]))
    diag = [p for p in zones.get('R', {}) if re.fullmatch(r'(NW|NE|SW|SE)\.D\+\d+[ci]', p)]
    if diag:
        print('### f. On the diagonal, d px outside both edges\n')
        print(table(head, [[p] + [cell(k, p) for k in who] for p in diag]))
    hdr = [p for p in zones.get('R', {}) if re.fullmatch(r'(H[LR][+-]\d+c|HB\+\d+,[+-]\d+c|Cc)', p)]
    if hdr:
        print('### f. In the header (HL/HR: k px in from its left/right edge at row 20; HB: k rows above its '
              'bottom row) and the centre\n')
        print(table(head, [[p] + [cell(k, p) for k in who] for p in hdr]))
    at = {p for k in who for p in zones[k] if re.fullmatch(r'@\+\d+,\+\d+c', p)}
    if at:
        print('### f. The header\'s top corners, pixel by pixel (rows down, columns across; the frame\'s '
              'own pixels)\n')
        for k in who:
            pk = {p for p in zones[k] if p in at}
            if not pk:
                continue
            xs = sorted({int(p[2:].split(',')[0]) for p in pk})
            ys = sorted({int(p.split(',')[1][1:-1]) for p in pk})
            left = [x for x in xs if x < 160]
            right = [x for x in xs if x >= 160]
            for part, cols in (('left', left), ('right', right)):
                if not cols:
                    continue
                print(f'{WHO[k]}, top {part}:\n')
                lines = []
                for y in ys:
                    lines.append([y] + [cell(k, f'@+{x},+{y}c') if f'@+{x},+{y}c' in pk else ''
                                        for x in cols])
                print(table(['row'] + [str(x) for x in cols], lines))
    dbl = [p for p in zones.get('R', {}) if p.startswith('dbl:')]
    if dbl:
        print('### f. A double click in the header\n')
        print(table(head, [[p[4:]] + [cell(k, p) for k in who] for p in dbl]))
    for name, title in (('fixed', 'A window that cannot be resized (WM_NORMAL_HINTS min = max)'),
                        ('tiled', 'Tiled with Super+Left / Super+Right')):
        t = by_window(rows(f'{out}/{name}.tsv'))
        if not t:
            continue
        ws = [k for k in 'RB' if k in t]
        print(f'### {title}\n')
        print(table(['point'] + [WHO[k] for k in ws], [[p] + [code(t[k][p]) if p in t[k] else '-' for k in ws]
                                                       for p in t.get('R', {})]))
    pr = {k: by_window(rows(f'{out}/probe-{k}.tsv')) for k in ('main', 'subsurface', 'plane')}
    if any(pr.values()):
        print('### a/b/c. Raw Wayland probes (geometry_probe.py): the first enter (surface-local point and '
              'surface), the press\n')
        names = []
        for k in pr:
            for w in pr[k].values():
                names += [p for p in w if p not in names]
        lines = []
        for p in names:
            line = [p]
            for k in pr:
                r = next((w[p] for w in pr[k].values() if p in w), None)
                if r is None:
                    line.append('-')
                    continue
                m = re.match(r'enter (\S+) (\S+) surface=(\w+)', r['pressxy'])
                line.append(f'{m.group(3)} {m.group(1)},{m.group(2)}' + (' press' if r['press'] != '0' else '')
                            if m else 'none')
            lines.append(line)
        print(table(['point', 'main', 'subsurface', 'plane'], lines))


if __name__ == '__main__':
    main()
