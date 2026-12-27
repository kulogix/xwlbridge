#!/bin/bash
# The clipboard and primary-selection relay end to end: a headless gnome-shell (GNOME 49/50) with a private
# session, the bridge given as $1 with -showwindows on the engine $2 (Xvfb) and -clipboard xwayland, and the desktop's own
# Xwayland as the relay's other end. Both directions are fed by real clients: wl-copy/wl-paste (Wayland) and
# bridge_clip_x.py, an Xlib owner on the bridge's display (X). Cell 1: Wayland -> X for CLIPBOARD and PRIMARY,
# 0 B to 64 MiB + 1 (text and image/png), read with xclip (TARGETS too), sha256 compared. Cell 2: X -> Wayland,
# the same sizes and types, read with wl-paste. Cell 3: a Wayland reader stops after 64 KiB of a 16 MiB X value
# and goes away; the next reader must still get the whole value, also when the owner has changed it since; and two
# readers at once each get all of it. Cell 4: the X owner
# destroys its window after the first INCR chunk; wl-paste must fail, not end cleanly with no data. Cell 5: a
# 0-byte Wayland value must be answered to X at once (under 2 s), not time out. Cell 6: p50/p95 of a 1 KiB copy
# each way over 20 copies. Cell 7: an 80 MiB value over the relay's cap each way, CLIPBOARD and PRIMARY,
# byte-exact within 60 s each (streamed, not refused). Cell 8: a program on the bridge's display and one on the
# desktop's Xwayland copy right after each other: the later one's text is pasted on both. Cell 9: a program that
# copied and ended: the desktop still has its text, as with one on its own Xwayland. Cell 10: a program copies while the
# one before it still hands over its text: the desktop gets the new one. (8 to 10: copy_race.py.) Cell 11: a program
# that keeps the selection and changes its text and its TARGETS (x11vnc, Tk): each of three copies is pasted, both
# ways, CLIPBOARD and PRIMARY.
# Run it in a container or VM with gnome-shell 50.1, wl-clipboard, xclip, python3-xlib, Xvfb and (for the
# keyboard a headless seat lacks) python3-gi, never inside your own desktop session:
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_clipboard.sh /xwlbridge [xvfb|xvnc|xwayland]
#
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
START=$(date +%s)
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_clipboard.sh /path/to/xwlbridge [xvfb|xvnc|xwayland]}; ENGINE=${2:-xvfb}
for t in gnome-shell wl-copy wl-paste xclip python3 Xvfb; do
  command -v $t >/dev/null || { echo "run_clipboard.sh: $t is not installed here" >&2; exit 2; }
done
python3 -B -c 'import Xlib, gi' 2>/dev/null || { echo "run_clipboard.sh: python3-xlib and python3-gi are needed" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_clipboard.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_clipboard.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=$(mktemp -d); unset WAYLAND_DISPLAY DISPLAY
PIDS=""; OWNER_PID=""; declare -A WLOWNER=()
cleanup() {
  for p in ${WLOWNER[@]} ${OWNER_PID:-} $PIDS; do kill "$p" 2>/dev/null; done
  sleep 0.3
  for p in ${WLOWNER[@]} ${OWNER_PID:-} $PIDS; do kill -9 "$p" 2>/dev/null; done
  rm -rf "$HOME" "$XDG_RUNTIME_DIR"
}
trap cleanup EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/focus@test"
echo '{"uuid": "focus@test", "name": "focus", "description": "clipboard test focus", "shell-version": ["49", "50"]}' \
  >"$EX/focus@test/metadata.json"
cat >"$EX/focus@test/extension.js" <<J
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
export default class Focus extends Extension {
    enable() {
        // A headless gnome-shell gives wl-clipboard no keyboard focus, so wl-copy waits for it and wl-paste gets no
        // offer. Activate the window whose title is named in $OUT/focus (written atomically by the suite).
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 20, () => {
            if (!GLib.file_test('$OUT/focus', GLib.FileTest.EXISTS))
                return GLib.SOURCE_CONTINUE;
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/focus');
                if (!ok) return GLib.SOURCE_CONTINUE;
                const title = new TextDecoder().decode(c).trim();
                const wins = global.display.sort_windows_by_stacking(
                    global.get_window_actors().map(a => a.meta_window));
                const w = wins.find(w => w.get_title() === title && !w.minimized);
                if (w) Main.activateWindow(w, global.get_current_time());
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() { GLib.source_remove(this._id); }
}
J
# gnome-shell needs a system bus; an empty private one will do
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['focus@test']"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.gnome.Shell >/dev/null 2>&1 && break; sleep 0.1; done
# a keyboard for the headless seat (no wl_keyboard otherwise, see rd_devices.py)
env -u WAYLAND_DISPLAY python3 -B "$HERE/rd_devices.py" >"$OUT/rd.log" 2>&1 & PIDS="$PIDS $!"
# mutter starts its Xwayland at shell start; its display number is in the log
DESK=""
for i in $(seq 100); do
  N=$(sed -n 's/.*Using public X11 display :\([0-9][0-9]*\).*/\1/p' "$OUT/shell.log" | head -1)
  [ -n "$N" ] && { DESK=":$N"; break; }
  sleep 0.1
done
if [ -z "$DESK" ]; then echo "run_clipboard.sh: the desktop's Xwayland did not start" >&2; tail -30 "$OUT/shell.log"; exit 2; fi
sleep 1
env -u DISPLAY "$BRIDGE" -verbose -cliptrace -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap \
  -clipboard xwayland -xwayland "$DESK" >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 20
for i in $(seq 100); do grep -q 'clipboard relayed with' "$OUT/bridge.log" && break; sleep 0.1; done
if ! grep -q 'clipboard relayed with' "$OUT/bridge.log"; then
  echo "run_clipboard.sh: the clipboard relay did not start (desktop $DESK)" >&2; tail -40 "$OUT/bridge.log"; exit 2
fi
echo "desktop Xwayland $DESK, bridge ($ENGINE) on :20, relay: $(grep -m1 'clipboard relayed with' "$OUT/bridge.log")"
export DISPLAY=:20
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
report() { echo "     $1"; }
same() { if cmp -s "$2" "$3"; then PASS=$((PASS+1)); echo "ok   $1 ($(wc -c <"$2") B, $(sha256sum "$2" | cut -c1-16))"; \
  else FAIL=$((FAIL+1)); echo "FAIL $1: got $(wc -c <"$3") B $(sha256sum "$3" | cut -c1-16), want $(wc -c <"$2") B $(sha256sum "$2" | cut -c1-16)"; fi; }
focus() { printf '%s\n' "$1" >"$OUT/focus.tmp"; mv "$OUT/focus.tmp" "$OUT/focus"; }
timeout_s=60
selarg() { [ "$1" = primary ] && echo "--primary" || true; }

# wl-copy --foreground keeps the value offered; focus it until the selection is visible on the bridge's display.
wlcopy() { # FILE clipboard|primary TYPE
  local file=$1 sel=$2 type=$3 p i ts ts0=""
  if [ -n "${WLOWNER[$sel]:-}" ]; then
    kill "${WLOWNER[$sel]}" 2>/dev/null; wait "${WLOWNER[$sel]}" 2>/dev/null
    # wait until the old owner is gone on the bridge's display: TARGETS from the old selection would otherwise
    # answer at once and the call below would return before the new value is visible
    for i in $(seq 100); do
      timeout 0.5 xclip -selection "$sel" -o -t TARGETS >/dev/null 2>&1 || break
      sleep 0.02
    done
    ts0=$(timeout 0.5 xclip -selection "$sel" -o -t TIMESTAMP 2>/dev/null | od -An -tx1 | tr -d ' \n')
  fi
  # shellcheck disable=SC2046 # selarg is at most one word
  ( env -u DISPLAY wl-copy --foreground $(selarg "$sel") --type "$type" <"$file" ) >"$OUT/wlcopy.log" 2>&1 &
  p=$!; WLOWNER[$sel]=$p
  # TARGETS may still be the previous value for a moment: wait for the selection timestamp to change as well
  for i in $(seq 250); do
    focus wl-clipboard
    kill -0 "$p" 2>/dev/null || { report "wl-copy exited: $(tail -2 "$OUT/wlcopy.log")"; return 1; }
    ts=$(timeout 1 xclip -selection "$sel" -o -t TIMESTAMP 2>/dev/null | od -An -tx1 | tr -d ' \n')
    if [ -n "$ts" ] && [ "$ts" != "$ts0" ] && timeout 1 xclip -selection "$sel" -o -t TARGETS >/dev/null 2>&1; then
      sleep 0.05
      return 0
    fi
    sleep 0.02
  done
  report "wl-copy did not take the $sel selection: $(tail -2 "$OUT/wlcopy.log")"; return 1
}

# wl-paste into OUT; focus it while it runs. MAX is passed to head after the pipe (the reader closes early).
wlread() { # OUT clipboard|primary TYPE [MAX]
  local out=$1 sel=$2 type=$3 max=${4:-} p rcfile="$1.rc"
  # shellcheck disable=SC2046
  ( if [ -n "$max" ]; then
      env -u DISPLAY wl-paste --no-newline $(selarg "$sel") --type "$type" 2>"$out.err" | head -c "$max" >"$out"
      echo ${PIPESTATUS[0]} >"$rcfile"
    else
      timeout "$timeout_s" env -u DISPLAY wl-paste --no-newline $(selarg "$sel") --type "$type" >"$out" 2>"$out.err"
      echo $? >"$rcfile"
    fi ) &
  p=$!
  for i in $(seq 400); do focus wl-clipboard; kill -0 "$p" 2>/dev/null || break; sleep 0.02; done
  wait "$p" 2>/dev/null
  cat "$rcfile" 2>/dev/null || echo 124
}

xowner() { # FILE clipboard|primary TYPE [FLAGS...] (on the display XOWNER_ON, the bridge's if unset)
  local file=$1 sel=$2 type=$3; shift 3
  xowner_stop
  env -u WAYLAND_DISPLAY DISPLAY="${XOWNER_ON:-:20}" python3 -B "$HERE/bridge_clip_x.py" --value "$file" --selection "$sel" --type "$type" "$@" \
    >"$OUT/owner.log" 2>&1 & OWNER_PID=$!
  for i in $(seq 100); do grep -q READY "$OUT/owner.log" && return 0; kill -0 "$OWNER_PID" 2>/dev/null || break; sleep 0.05; done
  report "the X owner did not start: $(tail -3 "$OUT/owner.log")"; return 1
}
xowner_stop() { if [ -n "$OWNER_PID" ]; then kill "$OWNER_PID" 2>/dev/null; wait "$OWNER_PID" 2>/dev/null; OWNER_PID=""; fi; }

CAP=$((64 << 20))
TXT='text/plain;charset=utf-8'
: >"$OUT/zero"
printf 'x' >"$OUT/one"
for size in 4096 1048576 16777216 67108864 67108865; do head -c "$size" /dev/urandom >"$OUT/data-$size"; done
echo "== 1. Wayland -> X (CLIPBOARD, PRIMARY), xclip on :20"
for sel in clipboard primary; do
  for spec in zero:0 one:1 data-4096:4096 data-1048576:1048576 data-16777216:16777216 data-67108864:67108864 data-67108865:67108865; do
    file=${spec%%:*}; size=${spec##*:}
    if ! wlcopy "$OUT/$file" "$sel" "$TXT"; then FAIL=$((FAIL+1)); echo "FAIL $sel $size B: wl-copy"; continue; fi
    S=$(date +%s%N)
    timeout "$timeout_s" xclip -selection "$sel" -o -t UTF8_STRING >"$OUT/x-$sel-$size" 2>"$OUT/x-$sel-$size.err"; rc=$?
    E=$(date +%s%N); ms=$(( (E-S)/1000000 )); bytes=$(wc -c <"$OUT/x-$sel-$size")
    if [ "$size" -le "$CAP" ]; then
      check "wl-copy -> xclip $sel $size B exit" "$rc" 0
      same "wl-copy -> xclip $sel $size B" "$OUT/$file" "$OUT/x-$sel-$size"
      report "  $size B in ${ms} ms"
    else
      report "  over the $CAP-byte cap: xclip rc=$rc, $bytes B, ${ms} ms, err=[$(head -c 160 "$OUT/x-$sel-$size.err" | tr '\n' ' ')]"
      check "over-cap wl-copy -> xclip $sel: did not hang" "$([ "$ms" -lt 55000 ] && echo yes || echo no)" yes
      OVER_X_RC=$rc; OVER_X_BYTES=$bytes; OVER_X_ERR=$(head -c 160 "$OUT/x-$sel-$size.err" | tr '\n' ' ')
    fi
    [ "$file" = data-1048576 ] && { timeout 5 xclip -selection "$sel" -o -t TARGETS >"$OUT/x-$sel-targets" 2>/dev/null; check "xclip $sel TARGETS offers UTF8_STRING" "$(grep -cx UTF8_STRING "$OUT/x-$sel-targets")" 1; }
  done
done
head -c 1048576 /dev/urandom >"$OUT/image"
if wlcopy "$OUT/image" clipboard image/png; then
  timeout "$timeout_s" xclip -selection clipboard -o -t image/png >"$OUT/x-image" 2>"$OUT/x-image.err"; rc=$?
  check "wl-copy image/png -> xclip exit" "$rc" 0
  same "wl-copy image/png -> xclip" "$OUT/image" "$OUT/x-image"
  timeout 5 xclip -selection clipboard -o -t TARGETS >"$OUT/x-image-targets" 2>/dev/null
  check "xclip TARGETS offers image/png" "$(grep -cx image/png "$OUT/x-image-targets")" 1
else FAIL=$((FAIL+1)); echo "FAIL wl-copy image/png"; fi

echo "== 2. X -> Wayland (CLIPBOARD, PRIMARY), wl-paste"
for sel in clipboard primary; do
  for spec in zero:0 one:1 data-4096:4096 data-1048576:1048576 data-16777216:16777216 data-67108864:67108864 data-67108865:67108865; do
    file=${spec%%:*}; size=${spec##*:}
    xowner "$OUT/$file" "$sel" "$TXT" || { FAIL=$((FAIL+1)); continue; }
    S=$(date +%s%N); rc=$(wlread "$OUT/w-$sel-$size" "$sel" "$TXT"); E=$(date +%s%N)
    ms=$(( (E-S)/1000000 )); bytes=$(wc -c <"$OUT/w-$sel-$size")
    xowner_stop
    if [ "$size" -le "$CAP" ]; then
      check "X owner -> wl-paste $sel $size B exit" "$rc" 0
      same "X owner -> wl-paste $sel $size B" "$OUT/$file" "$OUT/w-$sel-$size"
      report "  $size B in ${ms} ms"
    else
      report "  over the $CAP-byte cap: wl-paste rc=$rc, $bytes B, ${ms} ms, err=[$(head -c 160 "$OUT/w-$sel-$size.err" | tr '\n' ' ')]"
      check "over-cap X owner -> wl-paste $sel: did not hang" "$([ "$ms" -lt 55000 ] && echo yes || echo no)" yes
      OVER_W_RC=$rc; OVER_W_BYTES=$bytes; OVER_W_ERR=$(head -c 160 "$OUT/w-$sel-$size.err" | tr '\n' ' ')
    fi
  done
done
xowner "$OUT/image" clipboard image/png
rc=$(wlread "$OUT/w-image" clipboard image/png); xowner_stop
check "X owner image/png -> wl-paste exit" "$rc" 0
same "X owner image/png -> wl-paste" "$OUT/image" "$OUT/w-image"

echo "== 3. X2: a Wayland reader that closes after 64 KiB"
xowner "$OUT/data-16777216" clipboard "$TXT"
rc=$(wlread "$OUT/x2-first" clipboard "$TXT" 65536)
report "  first reader rc=$rc, $(wc -c <"$OUT/x2-first") B read"
rc=$(wlread "$OUT/x2-second" clipboard "$TXT"); xowner_stop
check "full reader after an early-closing one exit" "$rc" 0
same "full reader after an early-closing one" "$OUT/data-16777216" "$OUT/x2-second"
head -c 12582912 /dev/urandom >"$OUT/data-12m"; cp "$OUT/data-16777216" "$OUT/live"
xowner "$OUT/live" clipboard "$TXT" --live
wlread "$OUT/x2-first" clipboard "$TXT" 65536 >/dev/null
cp "$OUT/data-12m" "$OUT/live.new"; mv "$OUT/live.new" "$OUT/live"
rc=$(wlread "$OUT/x2-second" clipboard "$TXT"); xowner_stop
check "the same with a value that changed in between, exit" "$rc" 0
same "the same with a value that changed in between" "$OUT/data-12m" "$OUT/x2-second"
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
deskclip() { env -u WAYLAND_DISPLAY DISPLAY="$DESK" XAUTHORITY="$RAUTH" timeout "$timeout_s" xclip -o "$@"; }
for owner in "one that forgets its first answer" xclip; do
  if [ "$owner" = xclip ]; then
    # (once mutter is done with keeping the text of the owner before, which would count as the later copy)
    sleep 1; xclip -selection clipboard -i "$OUT/data-16777216" >/dev/null 2>&1; sleep 0.5
  else xowner "$OUT/data-16777216" clipboard "$TXT"; fi
  deskclip -selection clipboard -t UTF8_STRING >"$OUT/two-1" 2>/dev/null & R1=$!
  deskclip -selection clipboard -t UTF8_STRING >"$OUT/two-2" 2>/dev/null & R2=$!
  wait $R1 $R2
  same "two readers at once, owner: $owner, the first" "$OUT/data-16777216" "$OUT/two-1"
  same "two readers at once, owner: $owner, the second" "$OUT/data-16777216" "$OUT/two-2"
  xowner_stop
done

echo "== 4. X3: the X owner goes away after the first INCR chunk"
xowner "$OUT/data-16777216" clipboard "$TXT" --vanish
rc=$(wlread "$OUT/x3-read" clipboard "$TXT"); xowner_stop
bytes=$(wc -c <"$OUT/x3-read")
report "  wl-paste rc=$rc, $bytes B, err=[$(head -c 160 "$OUT/x3-read.err" | tr '\n' ' ')]"
if [ "$rc" != 0 ]; then PASS=$((PASS+1)); echo "ok   a vanished owner fails the Wayland reader (rc=$rc, $bytes B)"; \
else FAIL=$((FAIL+1)); echo "FAIL a vanished owner ended the Wayland reader cleanly with $bytes B"; fi

echo "== 5. D4: a 0-byte Wayland value to X"
if wlcopy "$OUT/zero" clipboard "$TXT"; then
  S=$(date +%s%N); timeout 5 xclip -selection clipboard -o >"$OUT/d4" 2>"$OUT/d4.err"; rc=$?; E=$(date +%s%N)
  ms=$(( (E-S)/1000000 ))
  report "  xclip rc=$rc, $(wc -c <"$OUT/d4") B, ${ms} ms"
  check "0-byte wl-copy -> xclip exit" "$rc" 0
  check "0-byte wl-copy -> xclip bytes" "$(wc -c <"$OUT/d4")" 0
  check "0-byte wl-copy -> xclip under 2 s" "$([ "$ms" -lt 2000 ] && echo yes || echo no)" yes
else FAIL=$((FAIL+1)); echo "FAIL 0-byte wl-copy"; fi

echo "== 6. latency of a 1 KiB copy each way (20 copies)"
LATW=""; LATX=""; LATWF=""; LATXF=""
head -c 1024 /dev/urandom >"$OUT/kib"
for i in $(seq 20); do
  S0=$(date +%s%N)
  wlcopy "$OUT/kib" clipboard "$TXT" || break
  S=$(date +%s%N)
  timeout "$timeout_s" xclip -selection clipboard -o -t UTF8_STRING >/dev/null 2>&1; E=$(date +%s%N)
  LATWF="$LATWF $(( (E-S0)/1000000 ))"; LATW="$LATW $(( (E-S)/1000000 ))"
done
for i in $(seq 20); do
  S0=$(date +%s%N)
  xowner "$OUT/kib" clipboard "$TXT" || break
  S=$(date +%s%N)
  rc=$(wlread "$OUT/lat" clipboard "$TXT"); E=$(date +%s%N)
  xowner_stop
  [ "$rc" = 0 ] && { LATXF="$LATXF $(( (E-S0)/1000000 ))"; LATX="$LATX $(( (E-S)/1000000 ))"; }
done
pctl() { echo "$1" | tr ' ' '\n' | grep -v '^$' | sort -n | awk -v p="$2" '{a[NR]=$1} END{if(!NR){print "none";exit} i=int((NR-1)*p); if (int((NR-1)*p) < (NR-1)*p) i++; print a[i+1]}'; }
report "  Wayland -> X set+read (wl-copy, xclip): n=$(echo $LATWF | wc -w) p50=$(pctl "$LATWF" 0.5) ms p95=$(pctl "$LATWF" 0.95) ms samples:$LATWF"
report "  Wayland -> X read only (xclip): n=$(echo $LATW | wc -w) p50=$(pctl "$LATW" 0.5) ms p95=$(pctl "$LATW" 0.95) ms samples:$LATW"
report "  X -> Wayland set+read (owner, wl-paste): n=$(echo $LATXF | wc -w) p50=$(pctl "$LATXF" 0.5) ms p95=$(pctl "$LATXF" 0.95) ms samples:$LATXF"
report "  X -> Wayland read only (wl-paste): n=$(echo $LATX | wc -w) p50=$(pctl "$LATX" 0.5) ms p95=$(pctl "$LATX" 0.95) ms samples:$LATX"
check "latency samples both ways" "$(echo $LATW | wc -w):$(echo $LATX | wc -w)" "20:20"

echo "== 7. an 80 MiB value over the relay's $CAP-byte cap, streamed both ways"
head -c $((80 << 20)) /dev/urandom >"$OUT/data-80m"
for sel in clipboard primary; do
  if wlcopy "$OUT/data-80m" "$sel" "$TXT"; then
    S=$(date +%s%N)
    timeout "$timeout_s" xclip -selection "$sel" -o -t UTF8_STRING >"$OUT/x7-$sel" 2>"$OUT/x7-$sel.err"; rc=$?
    E=$(date +%s%N); ms=$(( (E-S)/1000000 ))
    check "over-cap wl-copy -> xclip $sel exit" "$rc" 0
    same "over-cap wl-copy -> xclip $sel" "$OUT/data-80m" "$OUT/x7-$sel"
    check "over-cap wl-copy -> xclip $sel under 60 s" "$([ "$ms" -lt 60000 ] && echo yes || echo no)" yes
    report "  80 MiB Wayland -> X $sel in ${ms} ms"
  else FAIL=$((FAIL+1)); echo "FAIL over-cap wl-copy $sel"; fi

  xowner "$OUT/data-80m" "$sel" "$TXT" || { FAIL=$((FAIL+1)); continue; }
  S=$(date +%s%N); rc=$(wlread "$OUT/w7-$sel" "$sel" "$TXT"); E=$(date +%s%N)
  ms=$(( (E-S)/1000000 )); xowner_stop
  check "over-cap X owner -> wl-paste $sel exit" "$rc" 0
  same "over-cap X owner -> wl-paste $sel" "$OUT/data-80m" "$OUT/w7-$sel"
  check "over-cap X owner -> wl-paste $sel under 60 s" "$([ "$ms" -lt 60000 ] && echo yes || echo no)" yes
  report "  80 MiB X -> Wayland $sel in ${ms} ms"
done

xowner_stop
for sel in clipboard primary; do kill "${WLOWNER[$sel]:-}" 2>/dev/null; done
racer() { env -u WAYLAND_DISPLAY XAUTHORITY="$RAUTH" python3 -B "$HERE/copy_race.py" "$@"; }
echo "== 8. a program on the bridge's display and one on the desktop's Xwayland copy at once"
for sel in CLIPBOARD PRIMARY; do
  racer race :20 "$DESK" "$sel" "${RACES:-40}" >"$OUT/race-$sel" 2>&1; head -5 "$OUT/race-$sel"
  check "$sel, two programs at once: the later one's text on both displays" "$(tail -1 "$OUT/race-$sel")" \
    "race $sel: ${RACES:-40} of ${RACES:-40} right"
done

echo "== 9. a program that ends after it copied"
for d in "$DESK" :20; do
  racer ends "$d" "copied on $d"; sleep 0.5
  wlread "$OUT/ended" clipboard "$TXT" >/dev/null
  check "the text of a program that has ended, on the desktop (its display: $d)" "$(cat "$OUT/ended")" "copied on $d"
  check "and on the bridge's display" "$(timeout 5 xclip -selection clipboard -o -t UTF8_STRING 2>/dev/null)" "copied on $d"
done

echo "== 10. a program copies while the one before it still hands over its text"
racer slow :20 >"$OUT/slow" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 200); do grep -q READY "$OUT/slow" && break; sleep 0.1; done
wlread "$OUT/slow-read" clipboard "$TXT" >/dev/null
check "the desktop pastes the text that was copied last" "$(cat "$OUT/slow-read")" "new text"

echo "== 11. a program that keeps the selection and changes what it has"
for sel in clipboard primary; do
  for on in :20 "$DESK"; do
    got="" offers="" want="" wanted=""
    for n in 1 2 3; do
      echo "text/x-copy-$n" >"$OUT/again.targets"; printf 'copy %s' "$n" >"$OUT/again.new"; mv "$OUT/again.new" "$OUT/again"
      [ $n = 1 ] && { XAUTHORITY="$RAUTH" XOWNER_ON=$on xowner "$OUT/again" "$sel" "$TXT" --live; sleep 0.5; }
      if [ "$on" = :20 ]; then
        wlread "$OUT/again-read" "$sel" "$TXT" >/dev/null; t=$(deskclip -selection "$sel" -t TARGETS 2>/dev/null)
      else
        timeout 5 xclip -selection "$sel" -o -t UTF8_STRING >"$OUT/again-read" 2>/dev/null
        t=$(timeout 5 xclip -selection "$sel" -o -t TARGETS 2>/dev/null)
      fi
      got="$got[$(cat "$OUT/again-read")]"; offers="$offers[$(echo "$t" | grep -x 'text/x-copy-.')]"
      want="$want[copy $n]"; wanted="$wanted[text/x-copy-$n]"
    done
    xowner_stop
    check "$sel, copied three times on $on: each text pasted on the other display" "$got" "$want"
    check "$sel, copied three times on $on: each list of targets there" "$offers" "$wanted"
  done
done

ELAPSED=$(( $(date +%s) - START ))
echo
check "the whole suite under ten minutes" "$([ "$ELAPSED" -lt 600 ] && echo yes || echo no)" yes
echo "elapsed ${ELAPSED} s"
echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
