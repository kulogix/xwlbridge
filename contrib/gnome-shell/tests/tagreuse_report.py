#!/usr/bin/env python3
"""tagreuse_report.py OUT [--baseline OUT2] [--max-ff-delta MS]: the report of one run_tagreuse.sh run.

For each target (R: GNOME's own Xwayland, B: the bridge) and variant of tagreuse_probe.py it prints one line: the new
window's first frame (median and max ms after its map), its frame position there, how many were above, minimised and
skip-taskbar, and the old window's disturbances after the swap (moved, made above or minimised: what a request for
the new window does when it reaches the old one). With the measurement trace (OUT/tr.jsonl, from an extension copy
with XWLB_TR_LOG) it also counts the calls about the new window that ran on the old one. rc (the withdraw-and-map
chain) prints each cycle's frame position.

It checks, for B (R is printed for comparison; its own stale-XID race, mutter's requests on a reused id, is not a
target), and exits 1 when one fails:
  1. no misroute: in no iteration the old window is moved, made above or minimised after the swap, and (trace) no
     call about the new window ran on the old one;
  2. the new window's frame position at its first frame is R's race-free value: xn, xc 100,100; rp 60,400;
     or 700,420; rs the old window's (the window opens where it was); rc every cycle the first show's;
  3. its state: above for xn and xc; above and skip-taskbar for the override-redirect window (the bridge's own
     baseline: it is a toplevel in the above layer); xi minimised with no first frame;
  5. bridge.log: no panic; no "the desktop's window of ... is gone" (a window the bridge shows now); the reports
     about an earlier show of a reused id dropped ("previous window") in a run with a reuse variant, none with xn
     alone.
With --baseline OUT2 (another run of the same variants, e.g. the binary before a change, in the same session) it
also checks that B's first-frame median per variant is within --max-ff-delta ms (default 2) of OUT2's (4).
SPDX-License-Identifier: MIT
"""
import json
import os
import statistics
import sys
from collections import defaultdict

EXPECT_POS = {'xn': (100, 100), 'xc': (100, 100), 'rp': (60, 400), 'or': (700, 420)}
ABOVE = {'xn', 'xc', 'or'}
REUSE = {'xc', 'xi', 'rs', 'rp', 'or', 'rc'}


def jl(path):
    rows = []
    if os.path.exists(path):
        for line in open(path, errors='replace'):
            line = line.strip()
            if line:
                try:
                    rows.append(json.loads(line))
                except ValueError:
                    pass
    return rows


def med(v):
    return round(statistics.median(v), 1) if v else None


class Run:
    def __init__(self, out):
        self.out = out
        desk = jl(os.path.join(out, 'desk.jsonl'))
        self.tr = jl(os.path.join(out, 'tr.jsonl'))
        self.stalls = []
        start = None
        title_of = {}
        for e in desk:
            if e.get('ev') == 'stall':
                start = e['t']
            elif e.get('ev') == 'stalled':
                if start is not None:
                    self.stalls.append((start, e['t']))
                start = None
            elif e.get('title'):
                title_of[(e['x11'], e['seq'])] = e['title']
        self.by_title = defaultdict(list)
        for e in desk:
            if e.get('ev') in ('stall', 'stalled'):
                continue
            t = title_of.get((e.get('x11'), e.get('seq')))
            if t:
                self.by_title[t].append(e)
        self.probes = {}
        for name in sorted(os.listdir(out)):
            if name.startswith('probe-') and name.endswith('.json'):
                p = json.load(open(os.path.join(out, name)))
                self.probes[(name[:-5].split('-')[-1], p['variant'])] = p
        bl = os.path.join(out, 'bridge.log')
        self.bridge_log = open(bl, errors='replace').read().splitlines() if os.path.exists(bl) else None

    def events(self, title, x11):
        return [e for e in self.by_title.get(title, []) if e['x11'] == x11]

    def swap(self, old, new, t_end, t_map, xid, x11):
        """One swap from window `old` to window `new` (titles): the new window's first frame and the old window's
        disturbances after `t_end`."""
        ne, oe = self.events(new, x11), self.events(old, x11)
        ff = next((e for e in ne if e['ev'] == 'first-frame'), None)
        last = ne[-1] if ne else None
        r = {
            'ff_ms': round((ff['t'] - t_map) / 1000, 1) if ff else None,
            'pos': tuple(ff['rect'][:2]) if ff else None,
            'above': bool((ff or last or {}).get('above')),
            'min': bool((last or {}).get('minimized')) and ff is None,
            'skip': bool((ff or last or {}).get('skip')),
            'shown': ff is not None,
            'in_stall': any(a <= t_end <= b for a, b in self.stalls),
        }
        after = [e for e in oe if e['t'] >= t_end]
        r['old_moved'] = [tuple(e['rect'][:2]) for e in after if e['ev'] == 'position-changed']
        r['old_above'] = any(e['ev'] == 'above' and e['above'] for e in after)
        r['old_min'] = any(e['ev'] == 'minimized' and e['minimized'] for e in after)
        # trace: the calls about the new window (its tag) that ran on the old one
        r['to_old'] = []
        if self.tr and not x11:
            old_seqs = {e['seq'] for e in oe}
            new_tag = next((e.get('tag') for e in ne if e.get('tag')), None)
            base = f'xwlbridge:20:{xid:#x}'
            for c in self.tr:
                if c.get('ev') != 'call' or not (t_end - 2000 <= c['t'] <= t_map + 900000):
                    continue
                tag = c.get('tag') or ''
                if not (tag == base or tag.startswith(base + ':')):
                    continue
                if new_tag is not None and tag != new_tag:
                    continue  # a call about the old show itself
                if {h['seq'] for h in c.get('hits', [])} & old_seqs:
                    r['to_old'].append(c['call'])
        r['misrouted'] = bool(r['old_moved'] or r['old_above'] or r['old_min'] or r['to_old'])
        return r

    def rows(self, target, variant):
        p = self.probes.get((target, variant))
        if p is None:
            return None
        x11 = target == 'R'
        out = []
        for it in p['iterations']:
            if variant == 'rc':
                first = self.events(it['old'], x11)
                ff0 = next((e for e in first if e['ev'] == 'first-frame'), None)
                cycles = []
                prev = it['old']
                for c in it['chain']:
                    cycles.append(self.swap(prev, c['title'], c['t_end'], c['t_map'], it['new_xid'], x11))
                    prev = c['title']
                out.append({'i': it['i'], 'first': tuple(ff0['rect'][:2]) if ff0 else None, 'cycles': cycles})
            else:
                r = self.swap(it['old'], it['new'], it['t_end_old'], it['t_map_new'], it['new_xid'], x11)
                r['i'] = it['i']
                r['reuse'] = it['old_xid'] == it['new_xid']
                oe = self.events(it['old'], x11)
                off = next((e for e in oe if e['ev'] == 'first-frame'), None)
                r['old_pos'] = tuple(off['rect'][:2]) if off else None
                out.append(r)
        return out


def ff_median(rows, variant):
    if rows is None:
        return None
    if variant == 'rc':
        return med([c['ff_ms'] for r in rows for c in r['cycles'] if c['ff_ms'] is not None])
    return med([r['ff_ms'] for r in rows if r['ff_ms'] is not None])


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    run = Run(argv[1])
    baseline = Run(argv[argv.index('--baseline') + 1]) if '--baseline' in argv else None
    max_delta = float(argv[argv.index('--max-ff-delta') + 1]) if '--max-ff-delta' in argv else 2.0
    fails = []

    def fail(msg):
        fails.append(msg)
        print(f'FAIL {msg}')

    order = ['xn', 'xc', 'xi', 'rs', 'rp', 'or', 'rc']
    keys = sorted(run.probes, key=lambda k: (order.index(k[1]) if k[1] in order else 99, k[0]))
    for target, v in keys:
        rows = run.rows(target, v)
        n = len(rows)
        ffm = ff_median(rows, v)
        if v == 'rc':
            pos = defaultdict(int)
            for r in rows:
                for c in r['cycles']:
                    pos[c['pos']] += 1
            mis = sum(c['misrouted'] for r in rows for c in r['cycles'])
            to_old = sum(len(c['to_old']) for r in rows for c in r['cycles'])
            print(f'{target} rc: n {n} x {len(rows[0]["cycles"]) if rows else 0} cycles, first frame ms med {ffm}, '
                  f'frame at each first frame {dict(pos)}, misrouted cycles {mis}, calls on the old window {to_old}')
            for r in rows:
                print(f'    i {r["i"]}: first show {r["first"]}, cycles {[c["pos"] for c in r["cycles"]]}')
            if target != 'B':
                continue
            for r in rows:
                for j, c in enumerate(r['cycles']):
                    if c['misrouted']:
                        fail(f'B rc i {r["i"]} cycle {j}: misrouted {c}')
                    if c['pos'] != r['first']:
                        fail(f'B rc i {r["i"]} cycle {j}: the frame at {c["pos"]}, not where it was ({r["first"]})')
            continue
        ff = [r['ff_ms'] for r in rows if r['ff_ms'] is not None]
        pos = defaultdict(int)
        for r in rows:
            pos[r['pos']] += 1
        print(f'{target} {v}: n {n}, same xid {sum(r["reuse"] for r in rows)}, first frame ms med {ffm} '
              f'max {max(ff) if ff else None} (frames {len(ff)}/{n}), pos {dict(pos)}, '
              f'above {sum(r["above"] for r in rows)}, min {sum(r["min"] for r in rows)}, '
              f'skip {sum(r["skip"] for r in rows)}, swap in a stall {sum(r["in_stall"] for r in rows)}, '
              f'old moved {sum(bool(r["old_moved"]) for r in rows)}, old above {sum(r["old_above"] for r in rows)}, '
              f'old min {sum(r["old_min"] for r in rows)}'
              + (f', calls on the old window {sum(len(r["to_old"]) for r in rows)} '
                 f'(iterations {sum(bool(r["to_old"]) for r in rows)}/{n})' if run.tr and target == 'B' else ''))
        if target != 'B':
            continue
        for r in rows:
            where = f'B {v} i {r["i"]}'
            if r['misrouted']:
                fail(f'{where}: misrouted (old moved {r["old_moved"]}, above {r["old_above"]}, '
                     f'minimised {r["old_min"]}, calls on it {r["to_old"]})')
            if v == 'xi':
                if r['shown'] or not r['min']:
                    fail(f'{where}: not iconic without a first frame (shown {r["shown"]}, minimised {r["min"]})')
                continue
            want = r['old_pos'] if v == 'rs' else EXPECT_POS.get(v)
            if want is not None and r['pos'] != want:
                fail(f'{where}: the frame at {r["pos"]} at its first frame, not {want}')
            if v in ABOVE and not r['above']:
                fail(f'{where}: not above')
            if v == 'or' and not r['skip']:
                fail(f'{where}: not skip-taskbar')
    if run.bridge_log is not None and any(t == 'B' for t, _ in run.probes):
        log = run.bridge_log
        panics = sum('panicked' in x for x in log)
        gone = sum('is gone' in x and "the desktop's window of" in x for x in log)
        stale = sum('previous window' in x and 'dropped' in x for x in log)
        print(f'bridge.log: {panics} panics, {gone} "is gone" of a window shown now, '
              f'{stale} reports about an earlier show dropped')
        if panics:
            fail('the bridge panicked')
        if gone:
            fail('the desktop lost a window the bridge shows ("is gone")')
        variants = {v for t, v in run.probes if t == 'B'}
        if variants & REUSE and not stale:
            fail('no report about an earlier show was dropped in a run with a reused window id')
        if variants == {'xn'} and stale:
            fail('reports about an earlier show dropped in a run without a reused window id')
    if baseline is not None:
        for target, v in keys:
            if target != 'B' or ('B', v) not in baseline.probes:
                continue
            a, b = ff_median(run.rows('B', v), v), ff_median(baseline.rows('B', v), v)
            if a is None or b is None:
                continue
            print(f'B {v}: first frame ms med {a} against {b} in {baseline.out} ({a - b:+.1f})')
            if a - b > max_delta:
                fail(f'B {v}: first frame median {a} ms is {a - b:.1f} ms over the baseline\'s {b}')
    print('tagreuse_report: ' + (f'{len(fails)} check(s) failed' if fails else 'every check passed'))
    return 1 if fails else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv))
