#!/usr/bin/env python3
# The primary monitor on the bridge's engine display, as RandR has it (DISPLAY), printed as
# x,y,width,height:
#   primary_x.py output    the rectangle of RandR's primary output (RRGetOutputPrimary), or "none"
#   primary_x.py monitor   the rectangle of the primary RandR 1.5 monitor (RRGetMonitors), or "none"
# For run_bridge_sync.sh's primary mode: on Xvnc the output itself must carry the primary, while an
# engine whose single output cannot move (Xvfb) reports it on the monitor. Needs python3-xlib.
# SPDX-License-Identifier: MIT
import sys

from Xlib import display

mode = sys.argv[1] if len(sys.argv) > 1 else 'output'
d = display.Display()
root = d.screen().root

if mode == 'monitor':
    for m in root.xrandr_get_monitors(True).monitors:
        if m.primary:
            print(f'{m.x},{m.y},{m.width_in_pixels},{m.height_in_pixels}')
            sys.exit(0)
    print('none')
    sys.exit(0)

resources = root.xrandr_get_screen_resources_current()
output = root.xrandr_get_output_primary().output
if not output:
    print('none')
    sys.exit(0)
info = d.xrandr_get_output_info(output, resources.config_timestamp)
if not info.crtc:
    print('none')
    sys.exit(0)
crtc = d.xrandr_get_crtc_info(info.crtc, resources.config_timestamp)
print(f'{crtc.x},{crtc.y},{crtc.width},{crtc.height}')
