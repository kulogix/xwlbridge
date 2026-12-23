#!/bin/bash
# install.sh -> login -> doctor -> uninstall.sh with the window extension, against a real headless gnome-shell
# (GNOME 49/50) in a scratch session (own D-Bus session bus, HOME and XDG_RUNTIME_DIR). Run it in a container
# or VM with gnome-shell, never inside your own desktop session (it refuses where org.gnome.Shell is owned):
#
#   packaging/make-bundle.sh --out /tmp/b && tar xzf /tmp/b/xwlbridge-*.tar.gz -C /tmp/b
#   docker run --rm --network none -v /tmp/b:/b:ro -v "$PWD":/src:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_install_flow.sh /b/xwlbridge-<version>-<arch>
#
# OLD_EXT=dir (the xwlbridge-windows@xwlbridge directory of an earlier release, e.g. from git archive v0.3.0) adds the
# upgrade: that one runs in the session when install.sh replaces it, and the doctor must ask for a new login until
# there was one.
# SPDX-License-Identifier: MIT
set -u
BUNDLE=${1:?usage: run_install_flow.sh BUNDLE_DIR}
UUID=xwlbridge-windows@xwlbridge
PASS=0 FAILN=0
check() { local name=$1; shift; if "$@"; then PASS=$((PASS + 1)); echo "ok   $name"; else FAILN=$((FAILN + 1)); echo "FAIL $name"; fi; }
command -v gnome-shell >/dev/null || { echo "run_install_flow.sh: gnome-shell is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_install_flow.sh: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_install_flow.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) XDG_CONFIG_HOME= XDG_DATA_HOME=
chmod 700 "$XDG_RUNTIME_DIR"; unset WAYLAND_DISPLAY DISPLAY
GS="" SYSBUS=""
trap 'kill $GS $SYSBUS 2>/dev/null; wait $GS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
cat >"$XDG_RUNTIME_DIR/sysbus.conf" <<EOC
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>system</type>
  <listen>unix:path=$XDG_RUNTIME_DIR/sysbus</listen>
  <auth>EXTERNAL</auth>
  <policy context="default"><allow user="*"/><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy>
</busconfig>
EOC
SYSBUS=$(dbus-daemon --config-file="$XDG_RUNTIME_DIR/sysbus.conf" --fork --nopidfile --print-pid) || exit 2
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/sysbus
dbus-update-activation-environment HOME XDG_RUNTIME_DIR DBUS_SYSTEM_BUS_ADDRESS 2>/dev/null
version_call() { gdbus call --session --dest org.xwlbridge.Windows --object-path /org/xwlbridge/Windows --method org.xwlbridge.Windows1.Version 2>/dev/null; }
E=$HOME/.local/share/gnome-shell/extensions/$UUID
ext_version() { sed -n 's/.*"version-name": "\([^"]*\)".*/\1/p' "$1/metadata.json"; }
login() {  # GNOME Shell starts, and loads the extension's files as they are now
  gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x800 >>"$HOME/gs.log" 2>&1 &
  GS=$!
  for _ in $(seq 100); do version_call >/dev/null && break; sleep 0.2; done
}
logout() { kill $GS; wait $GS 2>/dev/null; GS=""; for _ in $(seq 50); do version_call >/dev/null || break; sleep 0.1; done; }
doctor() {  # the doctor's line about the extension
  "$HOME/.local/bin/xwlbridge-ctl" --display doctor --json 2>/dev/null |
    python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="gnome.windows_extension"]; print(c[0]["status"], c[0]["summary"])'
}

# 1. install (no systemd user manager here: the service part is skipped, the extension is not)
out=$(bash "$BUNDLE/install.sh" --no-start 2>&1); rc=$?
check "install.sh rc 0" test $rc -eq 0
check "  ...extension files in ~/.local/share/gnome-shell/extensions" test -f "$E/extension.js" -a -f "$E/metadata.json"
check "  ...enabled in org.gnome.shell enabled-extensions" bash -c 'gsettings get org.gnome.shell enabled-extensions | grep -qF "'"'$UUID'"'"'
check "  ...tells the user to log out and in once" grep -q "It starts after you log out and in once" <<<"$out"

# 2. "log in": GNOME Shell starts and loads it
login
check "after login: the extension's service answers Version() = 1" bash -c '[ "$(gdbus call --session --dest org.xwlbridge.Windows --object-path /org/xwlbridge/Windows --method org.xwlbridge.Windows1.Version 2>/dev/null)" = "(uint32 1,)" ]'
st=$(doctor); V=$(ext_version "$E")
echo "     doctor: $st"
check "doctor: ok, active, API v1" grep -q "^ok window extension $UUID $V is active (API v1)" <<<"$st"

# 3. uninstall: disabled at once in the running shell, files and settings entries gone. Nothing is written to the empty
# list of disabled extensions: GNOME Shell stores a change of its own (gnome-extensions disable) after uninstall.sh's
gsettings monitor org.gnome.shell disabled-extensions >"$HOME/disabled.log" & MON=$!; sleep 1
out=$(bash "$HOME/.local/share/xwlbridge/uninstall.sh" 2>&1); rc=$?
check "uninstall.sh rc 0" test $rc -eq 0
check "  ...said it disabled the extension" grep -q "disabled the GNOME Shell extension $UUID" <<<"$out"
sleep 1
check "  ...the running shell stopped it (name gone)" bash -c '! gdbus call --session --dest org.xwlbridge.Windows --object-path /org/xwlbridge/Windows --method org.xwlbridge.Windows1.Version >/dev/null 2>&1'
ls -A "$HOME/.local/share/gnome-shell" 2>/dev/null | sed 's/^/     left by GNOME in ~\/.local\/share\/gnome-shell: /'
check "  ...extension files removed (and the extensions dir the installer created)" test ! -e "$E" -a ! -e "$HOME/.local/share/gnome-shell/extensions"
check "  ...not left in enabled-extensions or disabled-extensions" bash -c '! gsettings get org.gnome.shell enabled-extensions | grep -qF "$1" && ! gsettings get org.gnome.shell disabled-extensions | grep -qF "$1"' _ "$UUID"
kill $MON; wait $MON 2>/dev/null
check "  ...disabled-extensions not written at all" test ! -s "$HOME/disabled.log"

# 4. an upgrade over an earlier release's extension
if [ -n "${OLD_EXT:-}" ]; then
  logout; mkdir -p "$E"; cp "$OLD_EXT/metadata.json" "$OLD_EXT/extension.js" "$E/"; OV=$(ext_version "$E")
  gsettings set org.gnome.shell enabled-extensions "['$UUID']"; login
  check "upgrade: the earlier extension ($OV) runs" version_call
  out=$(bash "$BUNDLE/install.sh" --no-start 2>&1); rc=$?
  check "  ...install.sh rc 0, and says to log out and in" bash -c '[ "$1" = 0 ] && grep -q "updated; GNOME runs the new version after you log out and in once" <<<"$2"' _ $rc "$out"
  st=$(doctor); echo "     doctor: $st"
  check "  ...doctor: warn, GNOME Shell still runs $OV" grep -qxF "warn window extension $UUID $V is installed ($E), but GNOME Shell still runs version $OV: log out and in once" <<<"$st"
  logout; login; st=$(doctor); echo "     doctor: $st"
  check "  ...after the next login: ok, $V" grep -q "^ok window extension $UUID $V is active (API v1)" <<<"$st"
fi
if grep -q "JS ERROR" "$HOME/gs.log" && grep -B2 -A8 "JS ERROR" "$HOME/gs.log" | grep -q "$UUID"; then
  echo "FAIL JS errors from $UUID:"; grep -A8 "JS ERROR" "$HOME/gs.log"; FAILN=$((FAILN + 1))
fi
echo; echo "$PASS passed, $FAILN failed"
[ $FAILN -eq 0 ]
