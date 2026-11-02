#!/usr/bin/env python3
"""uxdesk.py DESK QUERY...: read uxprobe's desk.json for uxsession.sh (prints nothing when it cannot answer).

  uxdesk.py DESK ready                 "yes" once the shell's startup is over and the overview is hidden
  uxdesk.py DESK scale                 the monitor's scale (an integer when it is one)
  uxdesk.py DESK mon | work            "x y w h" of the primary monitor / its work area (logical px)
  uxdesk.py DESK win TITLE             "id x y w h max focus" of the window titled TITLE (its frame rect)
  uxdesk.py DESK at TITLE X Y W H      "yes" if TITLE's frame rect is exactly X Y W H
SPDX-License-Identifier: MIT
"""
import json
import sys


def main():
    try:
        d = json.load(open(sys.argv[1]))
    except (OSError, ValueError):
        return 1
    q = sys.argv[2]
    if q == 'ready':
        print('yes' if d.get('started') and not d.get('overview') else 'no')
    elif q == 'scale':
        s = d.get('scale')
        print(int(s) if s == int(s) else s)
    elif q in ('mon', 'work'):
        if d.get(q):
            print(' '.join(str(v) for v in d[q]))
    elif q in ('win', 'at'):
        w = next((w for w in d.get('windows', []) if w.get('title') == sys.argv[3]), None)
        if w is None:
            return 1
        if q == 'win':
            print(w['id'], *w['frame'], int(bool(w['max'])), int(bool(w['focus'])))
        else:
            print('yes' if w['frame'] == [int(v) for v in sys.argv[4:8]] else 'no')
    return 0


if __name__ == '__main__':
    sys.exit(main())
