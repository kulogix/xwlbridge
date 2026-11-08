#!/bin/bash
# Keyboard grabs that GNOME's own Xwayland (R) grants: does the bridge (B) also keep GNOME's "Allow inhibiting
# shortcuts" dialog away, and does Super_L reach the grabbing X client? A headless GNOME Shell 50 session with
# the extension, its own Xwayland (R) and the bridge on xvnc (B) are probed one display at a time, as
# run_grab_policy.sh's B11 note says. For each case grab_probe.py holds an X keyboard grab and receives a real
# Super_L (evdev 125) from a persistent seat keyboard; gnome-shell's Eval reports the modal dialog, the focus
# window and the overview.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_inhibit_grant.sh /xwlbridge
#
# ONLY=name,... runs only the named cases. OUT=dir keeps the logs there.
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_inhibit_grant.sh /path/to/xwlbridge}
for t in gnome-shell Xvnc python3 gsettings; do
  command -v $t >/dev/null || { echo "run_inhibit_grant.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus' 2>/dev/null || { echo "run_inhibit_grant.sh: python3-xlib or python3-dbus is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_inhibit_grant.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_inhibit_grant.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) LANG=C.UTF-8 LC_ALL=C.UTF-8; chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; FIFO=$XDG_RUNTIME_DIR/keys
trap 'exec 7>&- 2>/dev/null; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR LANG LC_ALL
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
rm -f /tmp/.X11-unix/X* /tmp/.X*-lock 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
MUTTER_DEBUG=wayland gnome-shell --headless --wayland --unsafe-mode --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# a keyboard on the seat (GNOME's Xwayland asks mutter for keyboard grabs only through a seat keyboard)
mkfifo "$FIFO"
python3 "$HERE/keymap_probe.py" inject "$FIFO" "$OUT/inject.ready" >"$OUT/inject.log" 2>&1 & PIDS="$PIDS $!"
exec 7>"$FIFO"
for i in $(seq 100); do [ -e "$OUT/inject.ready" ] && break; sleep 0.1; done
echo "key 42" >&7; echo "mark $OUT/inject.key" >&7
for i in $(seq 100); do [ -e "$OUT/inject.key" ] && break; sleep 0.1; done
"$BRIDGE" -verbose -engine xvnc -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
for i in $(seq 100); do grep -q "mutter's rules for X keyboard grabs" "$OUT/bridge.log" && break; sleep 0.1; done
for i in $(seq 100); do grep -q "features .*shortcuts-inhibit" "$OUT/bridge.log" && break; sleep 0.1; done
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine xvnc; R=${RX:-none}"
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
picked() { [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *",$1,"* ]]; }
# gnome-shell's Eval: "dialog|focus title|overview" (--unsafe-mode makes it answer)
state() {
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.gnome.Shell.Eval "(() => { const St = imports.gi.St; const walk = a => { if (!a.visible) return false; if (a instanceof St.Label && a.text === 'Allow inhibiting shortcuts') return true; for (const c of a.get_children()) if (walk(c)) return true; return false; }; const w = global.display.focus_window; return [walk(Main.layoutManager.modalDialogGroup) ? 1 : 0, w ? w.get_title() : '', Main.overview.visible ? 1 : 0].join('|'); })()" \
    2>/dev/null | sed -e "s/^(true, '//" -e "s/')$//" -e 's/^"//' -e 's/"$//'
}
# hide the overview a previous case (or the session start) may have left showing
hide_overview() {
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell     --method org.gnome.Shell.Eval 'Main.overview.hide()' >/dev/null 2>&1
}
hide_overview
sleep 0.3
# $1 R|B, $2 case, $3 grab-gap, rest: grab_probe.py arguments. Prints "dialog|focus|overview|key|overview-after".
probe() {
  local d=$1 name=$2 gap=$3; shift 3
  local stop=$OUT/stop.$name.$d out=$OUT/probe.$name.$d key=$OUT/key.$name.$d
  rm -f "$stop" "$key"
  hide_overview
  sleep 0.3
  if [ "$d" = R ]; then
    env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/grab_probe.py" \
      --title "gp-$name-$d" --stop "$stop" --hold --grab-gap "$gap" --grab "$@" >"$out" 2>&1 &
  else
    env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/grab_probe.py" \
      --title "gp-$name-$d" --stop "$stop" --hold --grab-gap "$gap" --grab "$@" >"$out" 2>&1 &
  fi
  local p=$!
  for i in $(seq 150); do grep -q '^grab' "$out" && break; sleep 0.1; done
  # the grab line can come before the desktop has focused the probe (under load R had no focus window when the
  # state was read): wait (bounded, 10 s) until the XI2 focus of the probe client's paired keyboard is the probe
  # window or one of its children (x_focus_wait.py: XIGetFocus on the keyboard paired with its ClientPointer)
  local wid
  # the grab line is printed after the window line, but keep a bounded wait for the id as well
  for i in $(seq 200); do
    wid=$(awk '/^window /{print $2; exit}' "$out")
    [ -n "$wid" ] && break
    sleep 0.05
  done
  if [ -n "$wid" ]; then
    if [ "$d" = R ]; then
      env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/x_focus_wait.py" \
        "$wid" 10000 "gp-$name-$d" || true
    else
      env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/x_focus_wait.py" \
        "$wid" 10000 "gp-$name-$d" || true
    fi
  else
    echo "gp-$name-$d: no window line in $out: cannot wait for the keyboard focus"
  fi
  sleep 0.8
  local before after superline seen tabkey tab=no
  before=$(state)
  echo "key 125" >&7; echo "mark $key" >&7
  for i in $(seq 100); do [ -e "$key" ] && break; sleep 0.05; done
  for i in $(seq 60); do grep -q '^key ' "$out" && break; sleep 0.05; done
  sleep 1.0
  after=$(state)
  # read Super from the lines printed before Alt+Tab (tail -1 of all keys
  # would be Alt_L or Tab afterwards)
  superline=$(grep '^key ' "$out" | tail -1 | sed 's/^key //')
  seen=$(grep -c '^key ' "$out" || true)
  # Alt+Tab is consumed by GNOME unless the focused X grab inhibits the
  # shortcuts: only Tab (not Alt_L) discriminates.
  echo "key 56+15" >&7; echo "mark $key.tab" >&7
  for i in $(seq 100); do [ -e "$key.tab" ] && break; sleep 0.05; done
  for i in $(seq 20); do
    if grep '^key ' "$out" | tail -n +$((seen + 1)) | grep -qx 'key Tab'; then tab=yes; break; fi
    sleep 0.05
  done
  touch "$stop"; wait $p 2>/dev/null
  echo "$before|${superline:-none}|$after|$tab"
}
# $1 case, $2 want key, $3 grab-gap, rest: grab_probe arguments
case_() {
  picked "$1" || return 0
  local name=$1 want=$2 gap=$3; shift 3
  local rb sb bstart bslice
  rb=$(probe R "$name" "$gap" "$@")
  bstart=$(wc -l < "$OUT/bridge.log")
  sb=$(probe B "$name" "$gap" "$@")
  bslice=$(tail -n +$((bstart + 1)) "$OUT/bridge.log")
  echo "--- $name: R"; printf '%s\n' "$rb"
  echo "--- $name: B"; printf '%s\n' "$sb"
  local rline=${rb##*$'\n'} bline=${sb##*$'\n'}
  # R's own Xwayland logs the grant (MUTTER_DEBUG=wayland)
  local rgrant
  rgrant=$(grep 'has a grab granted' "$OUT/shell.log" | grep -c "gp-$name-R" || true)
  if [ "$name" = control ]; then
    check "$name: R does not log a grant" "$rgrant" 0
  else
    check "$name: R logs the grant ($rgrant)" "$([ "$rgrant" -ge 1 ] && echo yes || echo no)" yes
  fi
  check "$name: the dialog is visible on R" "$(cut -d'|' -f1 <<<"$rline")" "$(cut -d'|' -f1 <<<"$bline")"
  if [ "$want" = Super_L ]; then
    check "$name: the focus window is the probe on R and B" \
      "$(cut -d'|' -f2 <<<"$rline" | grep -c "^gp-$name-R$")/$(cut -d'|' -f2 <<<"$bline" | grep -c "^gp-$name-B$")" "1/1"
    check "$name: the overview before the key is R's" "$(cut -d'|' -f3 <<<"$rline")" "$(cut -d'|' -f3 <<<"$bline")"
    check "$name: Super reaches the grabbing client on R and B (delivery only)" \
      "$(cut -d'|' -f4 <<<"$rline")/$(cut -d'|' -f4 <<<"$bline")" "$want/$want"
    check "$name: the overview after the key is R's" "$(cut -d'|' -f7 <<<"$rline")" "$(cut -d'|' -f7 <<<"$bline")"
    check "$name: Tab (Alt+Tab) reaches the grabbing client on R and B (the discriminating check)" \
      "$(cut -d'|' -f8 <<<"$rline")/$(cut -d'|' -f8 <<<"$bline")" "yes/yes"
  else
    # control: not granted. Compare every field against R (GNOME keeps the
    # shortcut); Tab must reach neither.
    check "$name: not granted: dialog, overviews and Super are R's" \
      "$(cut -d'|' -f1,3,4,5,7 <<<"$rline")" "$(cut -d'|' -f1,3,4,5,7 <<<"$bline")"
    check "$name: not granted: the focus window is the probe on R and B" \
      "$(cut -d'|' -f2 <<<"$rline" | grep -c "^gp-$name-R$")/$(cut -d'|' -f2 <<<"$bline" | grep -c "^gp-$name-B$")" "1/1"
    check "$name: not granted: Tab reaches neither" \
      "$(cut -d'|' -f8 <<<"$rline")/$(cut -d'|' -f8 <<<"$bline")" "no/no"
    echo "note $name: key on R=$(cut -d'|' -f4 <<<"$rline") B=$(cut -d'|' -f4 <<<"$bline"), Tab R=$(cut -d'|' -f8 <<<"$rline") B=$(cut -d'|' -f8 <<<"$bline"), overview after R=$(cut -d'|' -f7 <<<"$rline") B=$(cut -d'|' -f7 <<<"$bline")"
  fi
  # each case's own bridge lines: its latency and whether it waited
  local active ms waits
  active=$(printf '%s\n' "$bslice" | grep -c 'keyboard shortcuts are inhibited now' || true)
  ms=$(printf '%s\n' "$bslice" | grep -o 'keyboard shortcuts are inhibited now ([0-9.]* ms after the grab fact)' | grep -oE '[0-9.]+' | tail -1)
  waits=$(printf '%s\n' "$bslice" | grep -c "waiting for the extension's grant" || true)
  case "$name" in
    viewer|announce)
      check "$name: exactly one active line on B" "$active" 1
      check "$name: B's inhibitor active within 16.7 ms of the grab fact (${ms:-none} ms)" \
        "$(awk -v m="${ms:-999}" 'BEGIN { print (m <= 16.7) ? "yes" : "no" }')" yes
      if [ "$name" = viewer ]; then
        check "$name: B logged no waiting for the extension's grant" "$waits" 0
      else
        echo "note $name: waited for the extension's grant $waits time(s) (allowed)"
      fi
      ;;
    control)
      check "$name: no inhibitor on B" \
        "$(printf '%s\n' "$bslice" | grep -c 'keyboard shortcuts inhibited' || true)" 0
      ;;
  esac
  hide_overview
  sleep 0.3
}
H_VIEWER=$(printf '%b' 'remote-viewer\0Remote-viewer\0' | od -An -tx1 | tr -d ' \n')
H_GAME=$(printf '%b' 'game\0Game\0' | od -An -tx1 | tr -d ' \n')
H_CTRL=$(printf '%b' 'control\0Control\0' | od -An -tx1 | tr -d ' \n')
case_ viewer Super_L 300 --class-hex "$H_VIEWER"
case_ announce Super_L 0 --class-hex "$H_GAME" --announce 32:0
case_ control none 300 --class-hex "$H_CTRL"
check "B equals R in every case" "$FAIL" 0
echo "run_inhibit_grant.sh: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (grabs)"; grep -i 'grab\|shortcut' "$OUT/bridge.log" | cut -c1-300 | tail -40; }
[ $FAIL -eq 0 ]
