#!/bin/bash
# The Debian package's window extension end to end, against a real headless gnome-shell (GNOME 49/50): the package
# installed system-wide, fresh users, and the service's start (xwlbridge-ctl run, which the user units run; there
# is no systemd user manager here) in a scratch session per user (own D-Bus session bus, XDG_RUNTIME_DIR and a
# private system bus). The bridge runs with -showwindows, so its log says whether it found the extension.
# It installs and removes the package and adds users: run it as root in a disposable container, never elsewhere:
#
#   packaging/build-deb.sh                     # -> target/debian/xwlbridge_<version>-1_<arch>.deb
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/debian":/deb:ro IMAGE \
#     bash /src/contrib/gnome-shell/tests/run_deb_flow.sh /deb/xwlbridge_<version>-1_<arch>.deb [BUNDLE_DIR]
#
# BUNDLE_DIR (an unpacked release bundle, packaging/make-bundle.sh) adds a user of install.sh beside the package; it
# must be readable for every user. Each user's part ends with a line that counts its checks, and one without that line
# (it did not start, or stopped half way) is a failed check. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
UUID=xwlbridge-windows@xwlbridge
SYSEXT=/usr/share/gnome-shell/extensions/$UUID
SELF=$(readlink -f "${BASH_SOURCE[0]}")
PASS=0 FAILN=0
check() { local name=$1; shift; if "$@"; then PASS=$((PASS + 1)); echo "ok   $name"; else FAILN=$((FAILN + 1)); echo "FAIL $name"; fi; }

# ------------------------------------------------------------------ one user's part (runs as that user)
if [ "${1:-}" = --user ]; then
  SCEN=$2
  [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_deb_flow.sh --user: run it under dbus-run-session" >&2; exit 2; }
  export XDG_RUNTIME_DIR; XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
  unset WAYLAND_DISPLAY DISPLAY XDG_STATE_HOME XDG_DATA_HOME XDG_CONFIG_HOME
  GS="" SYSBUS="" N=0
  trap 'kill $GS $SYSBUS 2>/dev/null; wait $GS 2>/dev/null; rm -rf "$XDG_RUNTIME_DIR"' EXIT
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
  ME=$(id -un) MK=$HOME/.local/state/xwlbridge/extension-enabled
  EXTV=$(sed -n 's/.*"version-name": "\([^"]*\)".*/\1/p' "$SYSEXT/metadata.json" 2>/dev/null)   # the package's extension
  ROLE="the window integration of -showwindows (it also tells the bridge GNOME's primary monitor on mutter 50.1)"
  version_call() { gdbus call --session --dest org.xwlbridge.Windows --object-path /org/xwlbridge/Windows --method org.xwlbridge.Windows1.Version 2>/dev/null; }
  ext_state() { gnome-extensions info "$UUID" 2>/dev/null | sed -n 's/^ *State: *//p' | head -1; }
  in_list() { gsettings get org.gnome.shell "$1" | grep -qF "'$UUID'"; }
  marker() { cat "$MK" 2>/dev/null; }
  lists() { echo "     enabled-extensions $(gsettings get org.gnome.shell enabled-extensions), disabled-extensions $(gsettings get org.gnome.shell disabled-extensions), state ${1:-$(ext_state)}, marker: $(marker || true)"; }
  # a login: GNOME Shell starts (and finds the extensions installed now)
  login() {
    gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x800 >>"$HOME/gs.log" 2>&1 &
    GS=$!
    for _ in $(seq 150); do
      gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell --method org.freedesktop.DBus.Properties.Get \
        org.gnome.Shell ShellVersion >/dev/null 2>&1 && break
      sleep 0.2
    done
    [ -S "$XDG_RUNTIME_DIR/wayland-0" ] || { echo "FAIL gnome-shell did not start"; tail -30 "$HOME/gs.log"; exit 1; }
    # once it has scanned the extensions installed now (none: nothing to wait for)
    if [ -f "$SYSEXT/metadata.json" ] || [ -f "$HOME/.local/share/gnome-shell/extensions/$UUID/metadata.json" ]; then
      for _ in $(seq 100); do [ -n "$(ext_state)" ] && [ "$(ext_state)" != ACTIVATING ] && break; sleep 0.2; done
    fi
  }
  logout() { kill $GS 2>/dev/null; wait $GS 2>/dev/null; GS=""; }
  # one start of the service: xwlbridge-ctl [MODE] run, until the bridge looked for the extension (or exited).
  # The ctl's lines all come before its exec of the bridge; how soon the bridge gets there (60 s at most here) is
  # the bridge's business, so the checks of the two are separate
  svc() {
    N=$((N + 1)); SVCLOG=$HOME/svc$N.log
    WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland /usr/bin/xwlbridge-ctl "$@" run >"$SVCLOG" 2>&1 &
    local p=$! t0=$SECONDS why="no line from the bridge after 60 s"
    for _ in $(seq 300); do
      grep -qE "window sync with the desktop|$UUID is not running" "$SVCLOG" && { why=""; break; }
      kill -0 $p 2>/dev/null || { why="exited"; break; }
      sleep 0.2
    done
    sleep 0.3; kill -TERM $p 2>/dev/null; wait $p 2>/dev/null
    grep -E "^xwlbridge-ctl: (enabled|the GNOME|warning|starting)|window sync with the desktop" "$SVCLOG" | cut -c1-300 | sed "s/^/     svc$N | /"
    # the bridge's own trouble, for the record (not a check of the ctl)
    [ -z "$why" ] || { echo "     svc$N | ($why, $((SECONDS - t0)) s; its last lines:)"; tail -8 "$SVCLOG" | cut -c1-300 | sed "s/^/     svc$N |   /"; }
  }
  said() { grep -qF -- "$1" "$SVCLOG"; }
  ext_lines() { grep -c "^xwlbridge-ctl: .*GNOME Shell extension" "$SVCLOG"; }   # the ctl's own lines about it
  doctor() { /usr/bin/xwlbridge-ctl --display doctor --json 2>/dev/null | python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="gnome.windows_extension"]; print(c[0]["status"], c[0]["summary"], "|", c[0]["detail"].replace("\n", " / ")) if c else print("missing")'; }
  ctl() { /usr/bin/xwlbridge-ctl "$@" 2>/dev/null; }
  case $SCEN in
    first)   # the package installed before this login: enabled at once, then turned off by the user
      ctl config set bridge_args -showwindows
      login; lists
      check "[$ME] before the first start: not enabled, no marker; GNOME found it at login (INITIALIZED)" \
        bash -c '! gsettings get org.gnome.shell enabled-extensions | grep -qF "$1" && [ ! -e "$2" ] && [ "$3" = INITIALIZED ]' _ "'$UUID'" "$MK" "$(ext_state)"
      svc --display; lists
      check "[$ME] first start: one line, enabled, GNOME runs it now" \
        said "xwlbridge-ctl: enabled the GNOME Shell extension $UUID ($SYSEXT) for $ME, $ROLE: GNOME runs it now."
      check "  ...the marker: enabled, through the shell" bash -c '[[ $1 == "enabled "*" $2 shell" ]]' _ "$(marker)" "$SYSEXT"
      check "  ...enabled-extensions holds it" in_list enabled-extensions
      check "  ...ACTIVE without a new login (Version() answers)" bash -c '[ "$1" = ACTIVE ] && [ "$2" = "(uint32 1,)" ]' _ "$(ext_state)" "$(version_call)"
      check "  ...the bridge started right after it found it" said "window sync with the desktop: extension version 1"
      d=$(doctor); echo "     doctor: $d"
      check "  ...doctor: ok, active, the system-wide copy" grep -q "^ok window extension $UUID $EXTV is active (API v1) ($SYSEXT)" <<<"$d"
      svc --display
      check "[$ME] second start: nothing about the extension (the marker settles it)" test "$(ext_lines)" = 0
      check "  ...the bridge finds it" said "window sync with the desktop: extension version 1"
      gnome-extensions disable "$UUID"; sleep 1; lists
      check "[$ME] turned off by the user (gnome-extensions disable): its service is gone" bash -c '[ -z "$1" ]' _ "$(version_call)"
      svc --display; lists
      check "[$ME] next start: kept off (no line; not in enabled-extensions, in disabled-extensions)" \
        bash -c '[ "$1" = 0 ] && ! gsettings get org.gnome.shell enabled-extensions | grep -qF "$2" && gsettings get org.gnome.shell disabled-extensions | grep -qF "$2"' _ "$(ext_lines)" "'$UUID'"
      check "  ...the bridge runs without it" said "the GNOME Shell extension $UUID is not running"
      check "  ...GNOME still has it off (INACTIVE)" test "$(ext_state)" = INACTIVE
      d=$(doctor); echo "     doctor: $d"
      check "  ...doctor: info, the user's choice is kept" grep -q "^info window extension $UUID $EXTV is installed ($SYSEXT) and turned off for $ME, which the service keeps" <<<"$d"
      logout; login; svc --display; lists
      check "[$ME] after a new login and a start: still off" bash -c '[ "$1" = 0 ] && [ "$2" != ACTIVE ] && [ -z "$3" ]' _ "$(ext_lines)" "$(ext_state)" "$(version_call)"
      ;;
    extoff)   # extension=off: left alone; back on auto, the next start enables it
      ctl config set bridge_args -showwindows; ctl config set extension off
      login; svc --display; lists
      check "[$ME] extension=off: no line, no marker, not enabled" \
        bash -c '[ "$1" = 0 ] && [ ! -e "$2" ] && ! gsettings get org.gnome.shell enabled-extensions | grep -qF "$3"' _ "$(ext_lines)" "$MK" "'$UUID'"
      check "  ...the bridge leaves it alone" said "window sync with the desktop is off (extension=off)"
      d=$(doctor); echo "     doctor: $d"
      check "  ...doctor: info, the next start enables it once back on auto" grep -q "^info .*turned off (extension=off); still installed in $SYSEXT | .*config set extension auto, then xwlbridge-ctl --display restart: the service's next start enables it" <<<"$d"
      ctl config set extension auto; svc --display; lists
      check "[$ME] back on auto: the next start enables it, GNOME runs it now" bash -c 'grep -qF "for $1, $4: GNOME runs it now." "$2" && [ "$3" = "(uint32 1,)" ]' _ "$ME" "$SVCLOG" "$(version_call)" "$ROLE"
      ;;
    realvnc)   # the RealVNC service's start (xwlbridge-realvnc.service: run without --display) does it too
      ctl config set bridge_args -showwindows; ctl config set server /usr/bin/true
      login; svc; lists
      check "[$ME] xwlbridge-realvnc.service's start: enabled, GNOME runs it now" bash -c 'grep -qF "for $1, $5: GNOME runs it now." "$2" && [ "$3" = "(uint32 1,)" ] && [ -e "$4" ]' _ "$ME" "$SVCLOG" "$(version_call)" "$MK" "$ROLE"
      ;;
    late)   # the package installed during this session: enabled for the next login
      login; : >"$SYNC/late_shell_up"
      for _ in $(seq 300); do [ -e "$SYNC/late_installed" ] && break; sleep 0.2; done
      check "[$ME] the package was installed after this login" test -e "$SYNC/late_installed"
      ctl config set bridge_args -showwindows
      svc --display; lists
      check "[$ME] first start: one line, enabled from the next login" \
        said "xwlbridge-ctl: enabled the GNOME Shell extension $UUID ($SYSEXT) for $ME, $ROLE: GNOME runs it from the next login (log out and in once)."
      check "  ...the marker: enabled, through the settings" bash -c '[[ $1 == "enabled "*" $2 settings" ]]' _ "$(marker)" "$SYSEXT"
      check "  ...enabled-extensions holds it; this session has not loaded it" bash -c 'gsettings get org.gnome.shell enabled-extensions | grep -qF "$1" && [ -z "$2" ]' _ "'$UUID'" "$(version_call)"
      d=$(doctor); echo "     doctor: $d"
      check "  ...doctor: log out and in once" grep -q "^warn .*installed and enabled, but this GNOME session has not loaded it: log out and in once" <<<"$d"
      logout; login; lists
      check "[$ME] after the next login: ACTIVE" bash -c '[ "$1" = ACTIVE ] && [ "$2" = "(uint32 1,)" ]' _ "$(ext_state)" "$(version_call)"
      svc --display
      check "  ...the next start: nothing about the extension" test "$(ext_lines)" = 0
      check "  ...the bridge finds it" said "window sync with the desktop: extension version 1"
      ;;
    locked)   # an administrator's dconf lock on enabled-extensions (GNOME's lockdown): said, nothing settled; lifted
      # during the session, the next start enables it at once
      ctl config set bridge_args -showwindows
      login; lists
      check "[$ME] the administrator's lock is in place (gsettings writable: false)" test "$(gsettings writable org.gnome.shell enabled-extensions)" = false
      svc --display; lists
      check "[$ME] first start: one warning that names the lock" bash -c '[ "$(grep -c "^xwlbridge-ctl: warning: the window extension $1 is not enabled for $2: an administrator locked GNOME" "$3")" = 1 ]' _ "$UUID" "$ME" "$SVCLOG"
      check "  ...nothing claimed, no marker, not enabled, GNOME has not started it" bash -c '! grep -q "enabled the GNOME Shell extension" "$1" && [ ! -e "$2" ] && ! gsettings get org.gnome.shell enabled-extensions | grep -qF "$3" && [ "$4" != ACTIVE ] && [ -z "$5" ]' _ "$SVCLOG" "$MK" "'$UUID'" "$(ext_state)" "$(version_call)"
      check "  ...the bridge runs without it" said "the GNOME Shell extension $UUID is not running"
      d=$(doctor); echo "     doctor: $d"
      check "  ...doctor: warn, the lock (not the user's choice)" grep -q "^warn window extension $UUID $EXTV is installed ($SYSEXT) but not enabled, and can't be: an administrator locked GNOME's list of enabled extensions" <<<"$d"
      : >"$SYNC/locked_up"
      for _ in $(seq 300); do [ -e "$SYNC/unlocked" ] && break; sleep 0.2; done
      check "[$ME] the administrator lifted the lock during the session" test "$(gsettings writable org.gnome.shell enabled-extensions)" = true
      svc --display; lists
      check "  ...the next start enables it, GNOME runs it now (no new login)" bash -c 'grep -qF "for $1, $4: GNOME runs it now." "$2" && [ "$3" = "(uint32 1,)" ]' _ "$ME" "$SVCLOG" "$(version_call)" "$ROLE"
      check "  ...the marker: enabled, through the shell" bash -c '[[ $1 == "enabled "*" $2 shell" ]]' _ "$(marker)" "$SYSEXT"
      ;;
    installsh)   # a user of install.sh on a machine with the package: install.sh's copy, left to install.sh
      out=$(bash "$BUNDLE/install.sh" --no-start 2>&1); rc=$?
      check "[$ME] install.sh (the package installed too) rc 0, its own copy enabled" bash -c '[ $1 -eq 0 ] && [ -f "$2/.local/share/gnome-shell/extensions/$3/extension.js" ] && gsettings get org.gnome.shell enabled-extensions | grep -qF "'"'"'$3'"'"'"' _ $rc "$HOME" "$UUID"
      "$HOME/.local/bin/xwlbridge-ctl" config set bridge_args -showwindows 2>/dev/null
      login
      check "  ...after login GNOME runs the user's copy, not the system-wide one" bash -c 'gnome-extensions info "$1" | grep -qE "^ *Path: *$2/.local/share/gnome-shell/extensions/$1\$" && [ "$3" = "(uint32 1,)" ]' _ "$UUID" "$HOME" "$(version_call)"
      for c in "$HOME/.local/bin/xwlbridge-ctl" /usr/bin/xwlbridge-ctl; do
        N=$((N + 1)); SVCLOG=$HOME/svc$N.log
        WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland "$c" --display run >"$SVCLOG" 2>&1 & p=$!
        for _ in $(seq 300); do grep -q "window sync with the desktop" "$SVCLOG" && break; kill -0 $p 2>/dev/null || break; sleep 0.2; done
        sleep 0.3; kill -TERM $p 2>/dev/null; wait $p 2>/dev/null
        check "  ...$c run: leaves it to install.sh (no line, no marker)" bash -c '[ "$1" = 0 ] && [ ! -e "$2" ]' _ "$(ext_lines)" "$MK"
        check "  ...the bridge finds it" said "window sync with the desktop: extension version 1"
      done
      gnome-extensions disable "$UUID"; sleep 1
      out=$(bash "$BUNDLE/install.sh" --no-start 2>&1)
      check "  ...turned off, an upgrade keeps it off (install.sh's own rule)" bash -c 'grep -q "kept disabled" <<<"$1" && ! gsettings get org.gnome.shell enabled-extensions | grep -qF "'"'"'$2'"'"'"' _ "$out" "$UUID"
      ;;
  esac
  if grep -q "JS ERROR" "$HOME/gs.log" && grep -B2 -A8 "JS ERROR" "$HOME/gs.log" | grep -q "$UUID"; then
    echo "FAIL [$ME] JS errors from $UUID:"; grep -A8 "JS ERROR" "$HOME/gs.log"; FAILN=$((FAILN + 1))
  fi
  echo "[$ME] $PASS passed, $FAILN failed"
  [ $FAILN -eq 0 ]
  exit
fi

# ------------------------------------------------------------------ root: the package, the users
DEB=${1:?usage: run_deb_flow.sh PACKAGE.deb [BUNDLE_DIR]}; BUNDLE=${2:-}
[ "$(id -u)" = 0 ] || { echo "run_deb_flow.sh: run it as root in a disposable container" >&2; exit 2; }
[ -f /.dockerenv ] || [ -f /run/.containerenv ] || { echo "run_deb_flow.sh: refusing: this is not a container (it installs a package and adds users)" >&2; exit 2; }
for t in gnome-shell gnome-extensions gsettings gdbus dbus-run-session dbus-daemon dpkg runuser useradd python3; do
  command -v $t >/dev/null || { echo "run_deb_flow.sh: $t is not installed here" >&2; exit 2; }
done
SYNC=$(mktemp -d); chmod 1777 "$SYNC"
# (the users run a copy of this file: they may not be able to read it where it is)
install -m 644 "$SELF" "$SYNC/run_deb_flow.sh" || exit 2
as_user() {  # as_user NAME SCENARIO: a fresh user, its own scratch session
  useradd -m -s /bin/bash "$1" || return 1
  runuser -u "$1" -- env -i HOME="/home/$1" USER="$1" LOGNAME="$1" SHELL=/bin/bash PATH=/usr/local/bin:/usr/bin:/bin \
    LANG=C.UTF-8 SYNC="$SYNC" BUNDLE="$BUNDLE" dbus-run-session -- bash "$SYNC/run_deb_flow.sh" --user "$2"
}
USERS=0 REPORTED=0
tally() {  # tally NAME SCENARIO: the checks of that user's part, and whether it got to its end
  local out=$SYNC/$2.out
  PASS=$((PASS + $(grep -c '^ok ' "$out"))); FAILN=$((FAILN + $(grep -c '^FAIL' "$out"))); USERS=$((USERS + 1))
  if grep -qE "^\[$1\] [0-9]+ passed, [0-9]+ failed\$" "$out"; then REPORTED=$((REPORTED + 1))
  else FAILN=$((FAILN + 1)); echo "FAIL [$1] its part ($2) did not start, or not get to its end"; fi
}
dpkg -i "$DEB" >"$SYNC/dpkg1.log" 2>&1; rc=$?
check "dpkg -i $(basename "$DEB") rc 0" test $rc -eq 0; [ $rc -eq 0 ] || cat "$SYNC/dpkg1.log"
check "  ...the extension installed system-wide ($SYSEXT)" test -f "$SYSEXT/metadata.json" -a -f "$SYSEXT/extension.js"
check "  ...the units and xwlbridge-ctl" test -x /usr/bin/xwlbridge-ctl -a -f /usr/lib/systemd/user/xwlbridge-realvnc.service -a -f /usr/lib/systemd/user/xwlbridge.service
for s in first:debfirst extoff:deboff realvnc:debrvnc; do
  echo "--- ${s%%:*} (user ${s#*:})"
  as_user "${s#*:}" "${s%%:*}" | tee "$SYNC/${s%%:*}.out"; tally "${s#*:}" "${s%%:*}"
done
if [ -n "$BUNDLE" ]; then
  echo "--- installsh (user debinst)"
  as_user debinst installsh | tee "$SYNC/installsh.out"; tally debinst installsh
fi
echo "--- locked (user deblock): an administrator's dconf lock on enabled-extensions, lifted during the session"
mkdir -p /etc/dconf/profile /etc/dconf/db/local.d/locks
printf 'user-db:user\nsystem-db:local\n' >/etc/dconf/profile/user
printf '[org/gnome/shell]\nenabled-extensions=@as []\n' >/etc/dconf/db/local.d/50-xwlbridge-test
printf '/org/gnome/shell/enabled-extensions\n' >/etc/dconf/db/local.d/locks/50-xwlbridge-test
dconf update
as_user deblock locked >"$SYNC/locked.out" 2>&1 &
lp=$!
for _ in $(seq 600); do [ -e "$SYNC/locked_up" ] && break; kill -0 $lp 2>/dev/null || break; sleep 0.2; done
rm -f /etc/dconf/db/local.d/50-xwlbridge-test /etc/dconf/db/local.d/locks/50-xwlbridge-test; dconf update
: >"$SYNC/unlocked"
wait $lp; cat "$SYNC/locked.out"; tally deblock locked
rm -rf /etc/dconf/profile/user /etc/dconf/db/local.d /etc/dconf/db/local; dconf update 2>/dev/null
echo "--- late (user deblate): the package installed during the session"
dpkg -r xwlbridge >"$SYNC/dpkg2.log" 2>&1
check "dpkg -r: the extension is gone" test ! -e "$SYSEXT/metadata.json"
as_user deblate late >"$SYNC/late.out" 2>&1 &
lp=$!
for _ in $(seq 300); do [ -e "$SYNC/late_shell_up" ] && break; kill -0 $lp 2>/dev/null || break; sleep 0.2; done
dpkg -i "$DEB" >"$SYNC/dpkg3.log" 2>&1; rc=$?
check "dpkg -i during deblate's session rc 0" test $rc -eq 0
: >"$SYNC/late_installed"
wait $lp; cat "$SYNC/late.out"; tally deblate late
echo; echo "$REPORTED of $USERS users' parts got to their end"
echo "$PASS passed, $FAILN failed"
[ $FAILN -eq 0 ]
