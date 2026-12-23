#!/bin/bash
# Unit tests for xwlbridge-ctl: settings parsing/editing, the command it builds,
# and the engine binary guard (RealVNC's set-uid Xvnc must never be chosen, nor
# executed). Needs only bash + coreutils; runs as an ordinary user.
#   bash packaging/tests/test_ctl.sh
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
CTL=$HERE/../xwlbridge-ctl
T=$(mktemp -d); HOSTLIKE=""; trap 'kill $HOSTLIKE 2>/dev/null; rm -rf "$T"' EXIT
TR=$(cd "$T" && pwd -P)
PASS=0; FAILN=0
ok() { PASS=$((PASS + 1)); printf 'ok   %s\n' "$1"; }
bad() { FAILN=$((FAILN + 1)); printf 'FAIL %s\n' "$1"; [ $# -gt 1 ] && printf '     %s\n' "${@:2}"; }
check() { local name=$1; shift; if "$@"; then ok "$name"; else bad "$name"; fi; }

export HOME=$T/home XDG_CONFIG_HOME=$T/home/.config XDG_RUNTIME_DIR=$T/run
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"
unset XWLBRIDGE_CONFIG XWLBRIDGE_RECORDMONITOR DISPLAY
# the desktop session of the user running the tests is not the scripts' business here (CI has none)
unset DBUS_SESSION_BUS_ADDRESS WAYLAND_DISPLAY XDG_SESSION_TYPE XDG_CURRENT_DESKTOP XDG_SESSION_DESKTOP XDG_DATA_HOME
# nor the user's own state directory (run writes a marker there), nor the bridge's own switch for the extension
unset XDG_STATE_HOME XWLBRIDGE_WINDOWS_EXTENSION
# nor are the machine's system data directories: GNOME Shell (and so run's first-start enable and the doctor) finds
# system-wide extensions in XDG_DATA_DIRS, and this project's .deb puts the window extension in /usr/share
export XDG_DATA_DIRS=$T/xdgdata
# What the scripts still read from the machine, and the tests cannot keep from them without a hook in the scripts:
# the system-wide settings (when a user has none of their own) and RealVNC's system-wide parameters. Said when
# present, as the checks that read settings or RealVNC's parameters may then differ.
for f in /etc/xwlbridge/xwlbridge.conf /etc/vnc/config.d/common /etc/vnc/config.d/common.custom \
         /etc/vnc/config.d/vncserver-x11 /etc/vnc/config.d/vncserver-x11.custom /etc/vnc/policy.d/common \
         /etc/vnc/policy.d/vncserver-x11; do
  [ -r "$f" ] && grep -qvE '^[[:space:]]*($|#)' "$f" 2>/dev/null && printf 'note this machine has settings in %s\n' "$f"
done
MARK=$T/EXECUTED
export BRIDGE_RAN=$T/BRIDGE_RAN

# fake bridge: prints its argv and what "Xvnc"/"Xvfb" resolve to on its PATH
mkdir -p "$T/pkg/bin"
cat >"$T/pkg/bin/xwlbridge" <<'EOF'
#!/bin/bash
[ "${1:-}" = -version ] && { echo "xwlbridge 0.0.8"; exit 0; }
[ "${1:-}" = -help ] && { echo " -backend auto|wlr|gnome"; echo " -engine builtin|xvfb|xvnc"; echo " -uidisplay display|auto"; exit 0; }
touch "$BRIDGE_RAN"
printf 'ARG=%s\n' "$@"
printf 'XVNC=%s\n' "$(readlink -f "$(command -v Xvnc)" 2>/dev/null)"
printf 'XVFB=%s\n' "$(readlink -f "$(command -v Xvfb)" 2>/dev/null)"
printf 'ENV_WINDOWS_EXTENSION=%s\n' "${XWLBRIDGE_WINDOWS_EXTENSION-unset}"
EOF
chmod 755 "$T/pkg/bin/xwlbridge"
cp "$CTL" "$T/pkg/bin/xwlbridge-ctl"; chmod 755 "$T/pkg/bin/xwlbridge-ctl"
C=$T/pkg/bin/xwlbridge-ctl

# fake RealVNC server programs
mkdir -p "$T/rvnc"
for p in vncserver-x11 vncserver-x11-core; do printf '#!/bin/sh\necho %s "$@"\n' "$p" >"$T/rvnc/$p"; chmod 755 "$T/rvnc/$p"; done

# decoys: RealVNC's Xvnc look-alikes that record any execution
mkdir -p "$T/decoy_suid" "$T/decoy_rvnc" "$T/tiger" "$T/tiger2" "$T/xvfb" "$T/empty"
printf '#!/bin/sh\n# https://www.realvnc.com\ntouch %s\n' "$MARK" >"$T/decoy_suid/Xvnc"; chmod 4755 "$T/decoy_suid/Xvnc"
printf '#!/bin/sh\n# Copyright RealVNC Ltd https://www.realvnc.com\ntouch %s\n' "$MARK" >"$T/decoy_rvnc/Xvnc"; chmod 755 "$T/decoy_rvnc/Xvnc"
printf '#!/bin/sh\n# TigerVNC\ntouch %s\n' "$MARK" >"$T/tiger/Xtigervnc"; chmod 755 "$T/tiger/Xtigervnc"
ln -s Xtigervnc "$T/tiger/Xvnc"
printf '#!/bin/sh\n# Xvnc TigerVNC 1.15 https://www.tigervnc.org\ntouch %s\n' "$MARK" >"$T/tiger2/Xvnc"; chmod 755 "$T/tiger2/Xvnc"
printf '#!/bin/sh\ntouch %s\n' "$MARK" >"$T/xvfb/Xvfb"; chmod 755 "$T/xvfb/Xvfb"
# the system's tools without any X server (the test machine may have TigerVNC/Xvfb installed), and without
# GNOME's own tools: install.sh writes GNOME settings (the extension), so only the fakes below may answer
# (the tests must never change the desktop session of the user running them)
mkdir -p "$T/sys"
for f in /usr/bin/* /bin/*; do
  case ${f##*/} in X|Xorg|Xvnc|Xtigervnc|Xvfb|Xwayland|Xnest|Xephyr|xwlbridge|xwlbridge-ctl|vncserver-x11*) continue;;
    gsettings|dconf|gnome-extensions|gnome-shell|busctl|gdbus|dbus-send) continue;;
    vnclicense|journalctl) continue;;   # the machine's RealVNC licence and the user's journal: not the test's
    ss|pgrep|systemctl|rm|rmdir|find) continue;; esac   # the fakes and guards below
  [ -e "$T/sys/${f##*/}" ] || ln -s "$f" "$T/sys/${f##*/}"
done
SYS=$T/sys

# The machine's own state must not change the results, and the scripts must not change the machine: the user
# running the tests may have this project's live service with its RealVNC Server (which holds the shared
# /tmp/.vnc-UID/vncserver-x11.CtrlComms), a bridge started by hand, RealVNC's system service on port 5900 (root's,
# so ss shows no owner). So in $SYS:
#   ss         reports only the fixture listeners in $T/ss/unix (-x) and $T/ss/tcp (-t); none by default
#   pgrep      sees only the test's own processes (a command line under $T)
#   systemctl  answers as on a machine without a reachable service manager (as in CI)
#   rm, rmdir, find (-delete/-exec)  leave anything outside $T alone and log it in $T/outside.log
mkdir -p "$T/ss"
fake() {  # fake NAME REAL <<'EOS' ...: $SYS/NAME from a quoted here-document, its placeholders filled in
  rm -f -- "$SYS/$1"   # (never written through a link into the system's own program)
  cat >"$SYS/$1"
  sed -i -e "s|@T@|$T|g; s|@TR@|$TR|g; s|@REAL@|$2|g; s|@NAME@|$1|g" -- "$SYS/$1"; chmod 755 "$SYS/$1"
}
fake ss "" <<'EOS'
#!/bin/bash
# test_ctl.sh's ss: the fixture listeners only ($T/ss/unix for -x, $T/ss/tcp for -t), never the machine's
d=@T@/ss flags="" filter="" f="" port="" p=""
for a in "$@"; do case $a in --*) ;; -*) flags+=${a#-};; *) filter+="$a ";; esac; done
case $flags in *x*) f=$d/unix;; *t*) f=$d/tcp;; *) exit 0;; esac
[ -f "$f" ] || exit 0
[[ $filter =~ sport\ =\ :([0-9]+) ]] && port=${BASH_REMATCH[1]}
[[ $flags == *p* ]] && p=1
awk -v port="$port" -v p="$p" 'NF && (port == "" || $4 ~ (":" port "$")) { if (!p) sub(/[[:space:]]+users:.*/, ""); print }' "$f"
EOS
fake pgrep "$(command -v pgrep || true)" <<'EOS'
#!/bin/bash
# test_ctl.sh's pgrep: the real one, keeping only the test's own processes (a command line under the test directory)
real=@REAL@ t=@T@ tr=@TR@ st=1
for a in "$@"; do
  case $a in -c|--count|-l|--list-name|-a|--list-full|-d|-d?*|--delimiter|--delimiter=*|-w|--lightweight|-v|--inverse)
    echo "test_ctl.sh's pgrep: the fake does not support $a" >&2; exit 2;; esac
done
[ -n "$real" ] || exit 1
while read -r pid _; do
  [ "$pid" = $$ ] && continue
  cl=$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null) || continue
  case $cl in *"$0"*) continue;; *"$t/"*|*"$tr/"*) printf '%s\n' "$pid"; st=0;; esac
done < <("$real" "$@")
exit $st
EOS
fake systemctl "" <<'EOS'
#!/bin/bash
# test_ctl.sh's systemctl: no service manager reachable (as in CI); unit files are looked up offline (none)
case " $* " in *" is-enabled "*) echo not-found; exit 4;; esac
echo "System has not been booted with systemd as init system (PID 1). Can't operate." >&2
exit 1
EOS
for n in rm rmdir; do
  fake "$n" "$(command -v "$n")" <<'EOS'
#!/bin/bash
# test_ctl.sh's @NAME@: an operand outside the test directory is left alone and logged in $T/outside.log
real=@REAL@ t=@TR@ end=0
opts=() ops=() keep=()
for a in "$@"; do
  if [ $end = 0 ] && [ "$a" = -- ]; then end=1
  elif [ $end = 0 ] && [[ $a == -?* ]]; then opts+=("$a")
  else ops+=("$a"); fi
done
for o in "${ops[@]}"; do
  p=$(realpath -m -- "$(dirname -- "$o")")/$(basename -- "$o")   # the directory entry itself: a link is not followed
  case $p in "$t"/*) keep+=("$o");; *) printf '%s %s\n' @NAME@ "$p" >>"$t/outside.log";; esac
done
[ ${#ops[@]} -gt 0 ] && [ ${#keep[@]} -eq 0 ] && exit 0
exec "$real" "${opts[@]}" -- "${keep[@]}"
EOS
done
fake find "$(command -v find)" <<'EOS'
#!/bin/bash
# test_ctl.sh's find: with -delete or -exec..., a start point outside the test directory is skipped and logged
real=@REAL@ t=@TR@ i=0 n=$# changes=0
args=("$@") pre=() starts=() keep=()
while [ $i -lt $n ]; do
  case ${args[i]} in -H|-L|-P|-O*) pre+=("${args[i]}"); i=$((i + 1));; -D) pre+=("${args[i]}" "${args[i+1]:-}"); i=$((i + 2));; *) break;; esac
done
while [ $i -lt $n ]; do case ${args[i]} in -*|'('|'!'|',') break;; esac; starts+=("${args[i]}"); i=$((i + 1)); done
expr=("${args[@]:i}")
for a in "${expr[@]}"; do case $a in -delete|-exec|-execdir|-ok|-okdir) changes=1;; esac; done
[ $changes = 1 ] || exec "$real" "$@"
[ ${#starts[@]} -gt 0 ] || starts=(.)
for a in "${starts[@]}"; do
  p=$(realpath -m -- "$a")
  case $p in "$t"|"$t"/*) keep+=("$a");; *) printf 'find %s\n' "$p" >>"$t/outside.log";; esac
done
[ ${#keep[@]} -gt 0 ] || exit 0
exec "$real" "${pre[@]}" "${keep[@]}" "${expr[@]}"
EOS
# a process of the machine's (its command line is not under $T) that looks like one of the user's own:
# hostlike NAME starts one, sleeping, named NAME (as pgrep -x sees it) with argv[0] /usr/bin/NAME
mkdir -p "$T/hostlike"
hostlike() {
  cp "$(command -v bash)" "$T/hostlike/$1"
  (exec -a "/usr/bin/$1" "$T/hostlike/$1" -c 'sleep 60 & s=$!; trap "kill $s; exit" TERM; wait') & HOSTLIKE+=" $!"
  sleep 0.2
}
unhostlike() { kill $HOSTLIKE 2>/dev/null; wait $HOSTLIKE 2>/dev/null; HOSTLIKE=""; }

# fake GNOME tools with state in $FAKE_DIR, each call logged in $FAKE_DIR/gnome.log: gsettings (org.gnome.shell's
# extension keys; $FAKE_DIR/gs_memory_backend: writes accepted and never stored; $FAKE_DIR/gs_locked: the keys it
# lists are locked by the administrator, as a dconf lock: not writable, and a write fails; $FAKE_DIR/gs_slow:
# `writable` answers once two callers are in it, or after 5 s), gnome-extensions (the running shell knows the window extension while
# $FAKE_DIR/shell_knows_ext exists: enable/disable then edit the lists as the shell's EnableExtension/
# DisableExtension do, and answer true even when the settings did not keep it, as GNOME does;
# $FAKE_DIR/ext_write_delay: the edit lands 0.3 s after the answer; $FAKE_DIR/shell_own_settings: the shell's
# settings are not the ones gsettings reaches, so its edit is not seen), gnome-shell --version, busctl (ShellVersion
# $FAKE_SHELL_VERSION, default 50.1, while $FAKE_DIR/shell_running exists; the window extension's Version() while
# $FAKE_DIR/ext_active exists: this release's, or the version $FAKE_DIR/ext_running names; with $FAKE_DIR/ext_old
# the one of 0.3.0, which has no VersionName(); with $FAKE_DIR/ext_mute VersionName() gets no answer)
mkdir -p "$T/fakegnome"
cat >"$T/fakegnome/gsettings" <<'EOS'
#!/bin/bash
d=$FAKE_DIR/gsettings.d; mkdir -p "$d"; echo "gsettings $*" >>"$FAKE_DIR/gnome.log"
case "$1 ${2:-}" in
  "get org.gnome.shell")
    case ${3:-} in
      enabled-extensions|disabled-extensions) cat "$d/$3" 2>/dev/null || echo "@as []";;
      disable-user-extensions|disable-extension-version-validation) cat "$d/$3" 2>/dev/null || echo false;;
      *) exit 1;;
    esac;;
  "writable org.gnome.shell") if [ -e "$FAKE_DIR/gs_slow" ]; then
      : >"$FAKE_DIR/gs_slow.$$"
      for _ in $(seq 100); do [ "$(ls "$FAKE_DIR" | grep -c '^gs_slow\.')" -ge 2 ] && break; sleep 0.05; done
    fi
    grep -qxF -- "${3:-}" "$FAKE_DIR/gs_locked" 2>/dev/null && echo false || echo true;;
  "set org.gnome.shell") grep -qxF -- "$3" "$FAKE_DIR/gs_locked" 2>/dev/null && { echo "The key is not writable" >&2; exit 1; }
    [ -e "$FAKE_DIR/gs_memory_backend" ] && exit 0   # accepted, never stored
    printf '%s\n' "$4" >"$d/$3";;
  *) exit 1;;
esac
EOS
cat >"$T/fakegnome/gnome-extensions" <<'EOS'
#!/bin/bash
echo "gnome-extensions $*" >>"$FAKE_DIR/gnome.log"
[ -e "$FAKE_DIR/ext_hang" ] && exec sleep 30   # a shell that does not answer
[ -e "$FAKE_DIR/shell_knows_ext" ] || { echo "Extension “${2:-}” does not exist" >&2; exit 2; }
d=$FAKE_DIR/gsettings.d; mkdir -p "$d"
items() { local v; v=$(cat "$d/$1" 2>/dev/null || echo "@as []"); v=${v#@as }; v=${v#[}; v=${v%]}
  tr ',' '\n' <<<"$v" | sed "s/^[[:space:]]*'//; s/'[[:space:]]*\$//" | grep -v '^$'; }
# global.settings.set_strv: fails on a locked key, and goes nowhere with the memory backend; the shell does not check
put() { local k=$1 out="" it; shift; for it in "$@"; do out+="${out:+, }'$it'"; done; [ -n "$out" ] && out="[$out]" || out="@as []"
  grep -qxF -- "$k" "$FAKE_DIR/gs_locked" 2>/dev/null && return 0
  [ -e "$FAKE_DIR/gs_memory_backend" ] || [ -e "$FAKE_DIR/shell_own_settings" ] && return 0
  printf '%s\n' "$out" >"$d/$k"; }
# extensionSystem.js enableExtension/disableExtension: the UUID leaves one list (written only if it was there)
# and joins the other (written only if it was not)
move() {  # move FROM TO UUID
  local from to
  mapfile -t from < <(items "$1"); mapfile -t to < <(items "$2")
  if printf '%s\n' "${from[@]}" | grep -qxF "$3"; then mapfile -t from < <(printf '%s\n' "${from[@]}" | grep -vxF "$3"); put "$1" "${from[@]}"; fi
  printf '%s\n' "${to[@]}" | grep -qxF "$3" || put "$2" "${to[@]}" "$3"
}
case $1 in
  info) printf '%s\n  State: %s\n' "$2" "$(cat "$FAKE_DIR/ext_state" 2>/dev/null || echo ACTIVE)";;
  enable) if [ -e "$FAKE_DIR/ext_write_delay" ]; then ( sleep 0.3; move disabled-extensions enabled-extensions "$2" ) &
    else move disabled-extensions enabled-extensions "$2"; fi;;
  disable) if [ -e "$FAKE_DIR/ext_write_delay" ]; then ( sleep 0.3; move enabled-extensions disabled-extensions "$2" ) &
    else move enabled-extensions disabled-extensions "$2"; fi;;
esac
EOS
cat >"$T/fakegnome/gnome-shell" <<'EOS'
#!/bin/sh
echo "GNOME Shell ${FAKE_SHELL_VERSION:-50.1}"
EOS
cat >"$T/fakegnome/busctl" <<'EOS'
#!/bin/bash
[ -n "${FAKE_DIR:-}" ] && echo "busctl $*" >>"$FAKE_DIR/gnome.log"
case "$*" in
  *"get-property org.gnome.Shell /org/gnome/Shell org.gnome.Shell ShellVersion") [ -e "$FAKE_DIR/shell_running" ] && echo "s \"${FAKE_SHELL_VERSION:-50.1}\"";;
  *"org.xwlbridge.Windows1 Version") [ -e "$FAKE_DIR/ext_active" ] && echo "u 1";;
  *"org.xwlbridge.Windows1 Features") [ -e "$FAKE_DIR/ext_active" ] || exit 1
    if [ -e "$FAKE_DIR/ext_notags" ]; then echo "as 0"; elif [ -e "$FAKE_DIR/ext_old" ]; then echo 'as 2 "move-resize" "state"'
    else echo 'as 3 "move-resize" "state" "version-name"'; fi;;
  *"org.xwlbridge.Windows1 VersionName") [ -e "$FAKE_DIR/ext_active" ] && [ ! -e "$FAKE_DIR/ext_mute" ] || exit 1
    [ -e "$FAKE_DIR/ext_old" ] && { echo "Call failed: No such method “VersionName”" >&2; exit 1; }
    echo "s \"$(cat "$FAKE_DIR/ext_running" 2>/dev/null || echo "$FAKE_EXT_VERSION")\"";;
  *"GetNameOwner s org.xwlbridge.Windows") [ -e "$FAKE_DIR/ext_active" ] && { [ -e "$FAKE_DIR/ext_squatter" ] && echo 's ":1.73"' || echo 's ":1.5"'; };;
  *"GetNameOwner s org.gnome.Shell") [ -e "$FAKE_DIR/shell_running" ] && echo 's ":1.5"';;
  *"GetConnectionUnixProcessID s "*) echo "u 4242";;
  *) false;;
esac
EOS
chmod 755 "$T/fakegnome"/*

conf() { mkdir -p "$XDG_CONFIG_HOME/xwlbridge"; printf '%s\n' "$@" >"$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf"; }

# a private X socket directory with a live display :5 (the desktop's Xwayland stand-in)
export XWLBRIDGE_X11_UNIX_DIR=$T/x11
mkdir -p "$XWLBRIDGE_X11_UNIX_DIR"
python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1])' "$XWLBRIDGE_X11_UNIX_DIR/X5" 2>/dev/null || \
  { echo "test_ctl.sh needs python3 to make a unix socket" >&2; exit 2; }
cmdline() { PATH=$1 "$C" command 2>"$T/err"; }
has_arg() { grep -qxF -- "$1" <<<"$2"; }
command_option() {
  local command=$1 option=$2 expected=$3 count=0 value="" w i
  local words=()
  # command prints shell-quoted argv; these commands contain only test fixtures.
  eval "words=($command)"
  for ((i = 1; i < ${#words[@]}; i++)); do
    w=${words[i]}
    if [ "${w,,}" = "$option" ]; then count=$((count + 1)); value=${words[i+1]:-}
    elif [[ ${w,,} == "$option="* ]]; then count=$((count + 1)); value=${w#*=}; fi
  done
  [ "$count" -eq 1 ] && [ "$value" = "$expected" ]
}

# ---- settings
conf "engine=builtin" "rfb_port=5901" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "server_log=" "log=verbose"
out=$(cmdline "$T/empty:$SYS")
check "builtin command" grep -q -- "-verbose -backend gnome -engine builtin -uidisplay :5 $T/rvnc/vncserver-x11 -RfbPort=5901\$" <<<"$out"

conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" 'server_args=-DesktopName="my desk" -Encryption=AlwaysOn' 'bridge_args=-fps 30'
out=$(PATH="$T/empty:$SYS" "$C" run 2>/dev/null)
check "quoted server_args keep one word" has_arg "ARG=-DesktopName=my desk" "$out"
check "bridge_args split" grep -qx -- "ARG=30" <<<"$out"
check "default port + journal log" bash -c 'grep -qxF -- "ARG=-RfbPort=5900" <<<"$1" && grep -qxF -- "ARG=-Log=*:stderr:30" <<<"$1"' _ "$out"

# rfb_port=realvnc / empty: the port is RealVNC's own setting (no -RfbPort)
for v in realvnc ""; do
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "rfb_port=$v"
  out=$(cmdline "$T/empty:$SYS"); rc=$?
  check "rfb_port='$v' -> no -RfbPort" bash -c '[ $2 -eq 0 ] && ! grep -q -- -RfbPort <<<"$1"' _ "$out" $rc
done

conf "engine=nope" "capture=x" "rfb_port=70000" "uidisplay=foo" "bogus=1" "no equals sign" "server_args=-a \"unbalanced"
PATH="$T/empty:$SYS" "$C" command >/dev/null 2>"$T/err"; rc=$?
check "bad settings -> exit 78" test $rc -eq 78
for want in "engine: 'nope'" "capture: 'x'" "rfb_port: '70000' is not a TCP port (1-65535), realvnc or empty" "uidisplay: 'foo'" "unknown setting 'bogus'" "expected KEY=value" "server_args: unbalanced"; do
  check "reports: $want" grep -qF -- "$want" "$T/err"
done

rm -f "$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf"
cp "$HERE/../xwlbridge.conf" "$T/pkg/bin/xwlbridge.conf"   # template beside the script (source tree layout)
printf '# test_ctl.sh: the template beside the script\n' >>"$T/pkg/bin/xwlbridge.conf"
PATH="$T/empty:$SYS" "$C" config set rfb_port 5902 2>/dev/null
check "config set creates the file from the template" grep -q '^# xwlbridge: RealVNC Server' "$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf"
check "  ...the script's own template (not a system-wide one from a package)" grep -qx '# test_ctl.sh: the template beside the script' "$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf"
check "config get" test "$(PATH="$T/empty:$SYS" "$C" config get rfb_port)" = 5902
check "config set replaces in place" test "$(grep -c '^rfb_port=' "$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf")" = 1
PATH="$T/empty:$SYS" "$C" config set engine bogus 2>/dev/null; rc=$?
check "config set rejects a bad value" test $rc -ne 0 -a "$(PATH="$T/empty:$SYS" "$C" config get engine)" = auto
PATH="$T/empty:$SYS" "$C" config set server_args '-Authentication=VncAuth -Encryption=AlwaysOn' 2>/dev/null
check "config set multi-word value" test "$(PATH="$T/empty:$SYS" "$C" config get server_args)" = "-Authentication=VncAuth -Encryption=AlwaysOn"
PATH="$T/empty:$SYS" "$C" config unset rfb_port 2>/dev/null
check "config unset -> default" test "$(PATH="$T/empty:$SYS" "$C" config get rfb_port)" = 5900
check "config file mode 0600" test "$(stat -c %a "$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf")" = 600

# ---- every setting: set to another value, unset, and it is at its default again
declare -A OTHER=(
  [engine]=xvfb [capture]=monitor [uidisplay]=none [server]=/opt/vncserver-x11 [rfb_port]=5905 [server_log]=10
  [server_args]=-Encryption=AlwaysOn [log]=quiet [bridge_args]=-nodamage [xvnc]=/opt/Xvnc [xvfb]=/opt/Xvfb [backend]=wlr
  [bridge]=/opt/xwlbridge [display]=20 [extension]=off [tray]=off [decorations]=off [desktopfiles]=off
  [windowbuttons]=:close [hidpi]=off [sessionscripts]=all
)
UCONF=$XDG_CONFIG_HOME/xwlbridge/xwlbridge.conf
defaults=$(XWLBRIDGE_CONFIG=$T/no-such-file "$C" config show 2>/dev/null | grep -v '^#')
check "config show without a settings file lists the defaults" grep -q '^engine=auto$' <<<"$defaults"
while IFS='=' read -r key def; do
  if [[ ! -v OTHER[$key] ]]; then bad "setting $key: no other value to try (add one to OTHER)"; continue; fi
  "$C" config set "$key" "${OTHER[$key]}" 2>"$T/err"; rc=$?
  check "config set $key ${OTHER[$key]}" test "$rc $("$C" config get "$key" 2>&1)" = "0 ${OTHER[$key]}"
  "$C" config unset "$key" 2>"$T/err"; rc=$?
  check "config unset $key -> '$def'" test "$rc $("$C" config get "$key" 2>&1)" = "0 $def"
  check "  ...said, and no line for it left" bash -c 'grep -qF "$1: back to the default ($2)" "$3" && ! grep -q "^$1=" "$4"' _ "$key" "$def" "$T/err" "$UCONF"
done <<<"$defaults"
check "every setting unset: the defaults" test "$("$C" config show 2>/dev/null | grep -v '^#')" = "$defaults"
# the settings file that comes with the package says the same
while IFS='=' read -r key val; do
  check "xwlbridge.conf: $key=$val is the default" grep -qxF -- "$key=$val" <<<"$defaults"
done < <(grep -E '^[a-z_]+=' "$HERE/../xwlbridge.conf")

# ---- the bridge display alone (xwlbridge.service: --display), engine=xwayland
conf "engine=builtin" "display=20" "server=/nonexistent/vncserver-x11" 'bridge_args=-fps 30'
out=$(PATH="$T/empty:$SYS" "$C" --display command 2>"$T/err"); rc=$?
check "--display command: bridge alone on :20 with -nowrap" bash -c '[ $2 -eq 0 ] && grep -q -- "-backend gnome -engine builtin -display 20 -fps 30 -nowrap\$" <<<"$1"' _ "$out" $rc
check "  ...no VNC server and no -uidisplay (RealVNC not needed)" bash -c '! grep -q -- "vncserver\|-uidisplay\|-RfbPort" <<<"$1"' _ "$out"
conf "engine=builtin" "display=auto"
out=$(PATH="$T/empty:$SYS" "$C" --display command 2>/dev/null)
check "--display with display=auto: the bridge picks the number" bash -c 'grep -q -- "-engine builtin -nowrap\$" <<<"$1" && ! grep -q -- "-display" <<<"$1"' _ "$out"
conf "engine=builtin" "sessionscripts=off"
out=$(PATH="$T/empty:$SYS" "$C" --display command 2>/dev/null)
check "sessionscripts=off -> -sessionscripts off" bash -c 'grep -q -- "-sessionscripts off " <<<"$1"' _ "$out"
conf "engine=builtin" "sessionscripts=default"
out=$(PATH="$T/empty:$SYS" "$C" --display command 2>/dev/null)
check "sessionscripts=default -> no -sessionscripts" bash -c '! grep -q -- "-sessionscripts" <<<"$1"' _ "$out"
conf "display=0x" "engine=builtin"
PATH="$T/empty:$SYS" "$C" --display command >/dev/null 2>"$T/err"; rc=$?
check "display=0x -> exit 78" bash -c '[ $1 -eq 78 ] && grep -qF "display: '"'"'0x'"'"' is not auto or a display number" "$2"' _ $rc "$T/err"
conf "engine=xwayland" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
out=$(cmdline "$T/empty:$SYS"); rc=$?
check "engine=xwayland accepted and passed on" bash -c '[ $2 -eq 0 ] && grep -q -- "-engine xwayland -uidisplay :5 " <<<"$1"' _ "$out" $rc

if command -v python3 >/dev/null; then
  conf "engine=builtin" "display=20"
  PATH="$T/empty:$SYS" "$C" --display doctor --json >"$T/doctor_disp.json" 2>/dev/null
  check "--display doctor: no RealVNC checks, the display setting reported" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); ids=[c["id"] for c in d["checks"]]; assert not [i for i in ids if i.startswith("realvnc.") or i=="gnome.appindicator"], ids; assert any(c["id"]=="bridge.config" and "display=20" in c["summary"] for c in d["checks"])' "$T/doctor_disp.json"
fi

# ---- bridge_args overrides generated single-value options in either mode
for mode in --display --realvnc; do
  for args in '-engine xvnc -display=30 -backend wlr -uidisplay :5' '-EnGiNe=xvnc -DiSpLaY 30 -BaCkEnD=wlr -UiDiSpLaY=:5'; do
    conf "engine=builtin" "backend=gnome" "display=20" "uidisplay=:6" "server=$T/rvnc/vncserver-x11" "bridge_args=$args"
    out=$(PATH="$T/tiger:$SYS" "$C" "$mode" command 2>"$T/err"); rc=$?
    check "$mode overrides build successfully: $args" test "$rc" -eq 0
    for pair in 'engine xvnc' 'display 30' 'backend wlr' 'uidisplay :5'; do
      check "$mode: exactly one -${pair% *}, user's value" command_option "$out" "-${pair% *}" "${pair#* }"
    done
    out=$(PATH="$T/tiger:$SYS" "$C" "$mode" run 2>"$T/err"); rc=$?
    check "$mode: override selects the verified TigerVNC PATH" bash -c '[ "$1" -eq 0 ] && grep -qxF "XVNC=$2" <<<"$3"' _ "$rc" "$T/tiger/Xtigervnc" "$out"
  done
  PATH="$T/tiger:$SYS" "$C" "$mode" doctor >"$T/doctor_override" 2>/dev/null
  for pair in 'engine builtin' 'backend gnome' 'display 20' 'uidisplay :6'; do
    check "$mode doctor warns about ${pair% *} and bridge_args precedence" bash -c 'grep -F "[WARN] bridge_args sets -$1 " "$3" | grep -F "overrides setting $1='"'"'$2'"'"'; the bridge_args value is used"' _ "${pair% *}" "${pair#* }" "$T/doctor_override"
  done
  PATH="$T/tiger:$SYS" "$C" "$mode" doctor --json >"$T/doctor_override.json" 2>/dev/null
  check "$mode doctor override warnings in JSON" python3 -c 'import json,sys; c=[c for c in json.load(open(sys.argv[1]))["checks"] if c["id"]=="bridge.args_override"]; assert len(c)==4 and all(x["status"]=="warn" and "bridge_args value is used" in x["summary"] for x in c), c' "$T/doctor_override.json"
done
PATH="$T/tiger:$SYS" "$C" config show >/dev/null 2>"$T/err"; rc=$?
check "config show warns without rejecting overrides" bash -c '[ "$1" -eq 0 ] && grep -qF "warning: bridge_args sets -engine '\''xvnc'\'' and overrides setting engine='\''builtin'\''; the bridge_args value is used" "$2"' _ "$rc" "$T/err"
PATH="$T/tiger:$SYS" "$C" config set display 21 >/dev/null 2>"$T/err"; rc=$?
check "config validation warns about overridden settings" bash -c '[ "$1" -eq 0 ] && grep -qF "overrides setting display='\''21'\''; the bridge_args value is used" "$2"' _ "$rc" "$T/err"

conf "engine=builtin" 'bridge_args=-fps "-engine"'
out=$(PATH="$T/empty:$SYS" "$C" --display command 2>/dev/null)
check "an option name used as another option's value is not an override" grep -q -- '-engine builtin' <<<"$out"
conf "engine=builtin" 'bridge_args=wrapped-command -engine xvnc'
out=$(PATH="$T/empty:$SYS" "$C" --display command 2>/dev/null)
check "wrapped command arguments are not bridge overrides" grep -q -- '-engine builtin' <<<"$out"
conf "engine=xvnc" "uidisplay=none" "server=$T/rvnc/vncserver-x11" 'bridge_args=-engine builtin'
PATH="$T/tiger:$SYS" "$C" --realvnc command >/dev/null 2>"$T/err"; rc=$?
check "effective engine override preserves builtin UI safety checks" test "$rc" -eq 78
conf "engine=builtin" "uidisplay=:5" "server=$T/rvnc/vncserver-x11" 'bridge_args=-uidisplay none'
PATH="$T/empty:$SYS" "$C" --realvnc command >/dev/null 2>"$T/err"; rc=$?
check "effective uidisplay override preserves builtin UI safety checks" test "$rc" -eq 78

# ---- cfg_bridge_args' value-consuming case pattern must match src/config.rs
# (a value()/choice() option missing from that hardcoded list makes the bridge_args
# scan stop early, silently skipping overrides that follow)
CFG_SRC=$HERE/../../src/config.rs
rust_opts=$(awk '/^[[:space:]]+[a-z_][a-z0-9_]*:[^=]*=[[:space:]]*(value|choice)\(/ { line = $0; sub(/^[[:space:]]+/, "", line); sub(/:.*/, "", line); print line }' "$CFG_SRC" | LC_ALL=C sort -u)
ctl_opts=$(awk '/^cfg_bridge_args\(\) \{/ { f = 1; next } !f { next } /case \$name in/ { c = 1; next } c && /^[[:space:]]*-/ { line = $0; sub(/^[[:space:]]+/, "", line); sub(/\)[[:space:]]*$/, "", line); n = split(line, a, "|"); for (i = 1; i <= n; i++) { sub(/^-/, "", a[i]); gsub(/[[:space:]]/, "", a[i]); if (a[i] != "") print a[i] } exit }' "$CTL" | LC_ALL=C sort -u)
if [ -z "$rust_opts" ] || [ -z "$ctl_opts" ]; then
  bad "option lists: extracted from src/config.rs and cfg_bridge_args" "src/config.rs: [${rust_opts:-empty}]" "xwlbridge-ctl: [${ctl_opts:-empty}]"
else
  extra_cfg=$(comm -23 <(printf '%s\n' "$rust_opts") <(printf '%s\n' "$ctl_opts"))
  extra_ctl=$(comm -13 <(printf '%s\n' "$rust_opts") <(printf '%s\n' "$ctl_opts"))
  if [ -z "$extra_cfg" ] && [ -z "$extra_ctl" ]; then
    ok "cfg_bridge_args consumes a value for exactly the value()/choice() options of src/config.rs"
  else
    extra_cfg=${extra_cfg//$'\n'/, }; extra_ctl=${extra_ctl//$'\n'/, }
    bad "cfg_bridge_args' value-consuming options differ from src/config.rs" \
      ${extra_cfg:+"in src/config.rs but not in cfg_bridge_args (the scan stops early there): $extra_cfg"} \
      ${extra_ctl:+"in cfg_bridge_args but not value()/choice() in src/config.rs: $extra_ctl"}
  fi
fi

# ---- engine guard
base=("server=$T/rvnc/vncserver-x11" "uidisplay=:5")
conf "engine=auto" "${base[@]}"
out=$(cmdline "$T/decoy_suid:$T/empty:$SYS")
check "auto + set-uid decoy: engine builtin" grep -q -- '-engine builtin' <<<"$out"
out=$(cmdline "$T/decoy_rvnc:$T/empty:$SYS")
check "auto + non-suid RealVNC Xvnc -> builtin" grep -q -- '-engine builtin' <<<"$out"
conf "engine=xvnc" "${base[@]}"
PATH="$T/decoy_suid:$T/decoy_rvnc:$T/empty:$SYS" "$C" command >/dev/null 2>"$T/err"; rc=$?
check "xvnc + only RealVNC Xvnc -> exit 78" test $rc -eq 78
check "  ...says set-uid never used" grep -q 'set-uid/set-gid' "$T/err"
check "  ...suggests the TigerVNC package" grep -q 'tigervnc-standalone-server' "$T/err"
out=$(PATH="$T/decoy_suid:$T/tiger:$T/empty:$SYS" "$C" run 2>/dev/null)
check "xvnc: TigerVNC found behind a RealVNC Xvnc on PATH" grep -qx -- "XVNC=$T/tiger/Xtigervnc" <<<"$out"
check "xvnc: -engine xvnc passed" grep -qx -- "ARG=xvnc" <<<"$out"
out=$(PATH="$T/decoy_suid:$T/tiger2:$T/empty:$SYS" "$C" run 2>/dev/null)
check "xvnc: a TigerVNC binary named Xvnc (Fedora) is accepted" grep -qx -- "XVNC=$T/tiger2/Xvnc" <<<"$out"
conf "engine=xvnc" "xvnc=$T/decoy_suid/Xvnc" "${base[@]}"
PATH="$T/tiger:$T/empty:$SYS" "$C" command >/dev/null 2>"$T/err"; rc=$?
check "xvnc=<RealVNC path> explicitly -> refused (78)" test $rc -eq 78
conf "engine=auto" "${base[@]}"
out=$(PATH="$T/decoy_suid:$T/tiger:$T/empty:$SYS" "$C" run 2>/dev/null)
check "auto + TigerVNC -> xvnc" grep -qx -- "ARG=xvnc" <<<"$out"
conf "engine=xvfb" "${base[@]}"
out=$(PATH="$T/xvfb:$T/empty:$SYS" "$C" run 2>/dev/null)
check "xvfb engine via private PATH" grep -qx -- "XVFB=$T/xvfb/Xvfb" <<<"$out"
check "private engine dir is 0700" test "$(stat -c %a "$XDG_RUNTIME_DIR/xwlbridge/bin")" = 700
check "no decoy or engine was ever executed by xwlbridge-ctl" test ! -e "$MARK"

# ---- uidisplay: RealVNC never runs on the built-in X server without its windows on the desktop
# (its UI segfaults there every ~2 s); the stock engines may hide them
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=auto"
out=$(DISPLAY= PATH="$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "builtin + uidisplay auto without DISPLAY -> exit 75 (retried), bridge not started" bash -c '[ $1 -eq 75 ] && [ -z "$2" ] && grep -q "waiting for the desktop" "$3"' _ $rc "$out" "$T/err"
out=$(DISPLAY=:987 PATH="$T/empty:$SYS" "$C" command 2>"$T/err"); rc=$?
check "builtin + uidisplay auto, display without socket -> 75" bash -c '[ $1 -eq 75 ] && grep -q "has no socket" "$2"' _ $rc "$T/err"
out=$(DISPLAY=:5 PATH="$T/empty:$SYS" "$C" command 2>/dev/null)
check "builtin + uidisplay auto with a live display" grep -q -- '-engine builtin -uidisplay auto' <<<"$out"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:6"
PATH="$T/empty:$SYS" "$C" command >/dev/null 2>&1; rc=$?
check "builtin + uidisplay=:6 (no socket) -> 75" test $rc -eq 75
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=otherhost:1"
out=$(PATH="$T/empty:$SYS" "$C" command 2>/dev/null)
check "uidisplay on another host is not checked locally" grep -q -- '-uidisplay otherhost:1' <<<"$out"
for e in builtin auto; do
  conf "engine=$e" "server=$T/rvnc/vncserver-x11" "uidisplay=none"
  PATH="$T/decoy_suid:$T/empty:$SYS" "$C" run >"$T/out" 2>"$T/err"; rc=$?
  check "engine=$e (-> builtin) + uidisplay=none -> 78, bridge not started" bash -c '[ $1 -eq 78 ] && [ ! -s "$2" ] && grep -q "uidisplay=none needs engine xvnc, xvfb or xwayland" "$3"' _ $rc "$T/out" "$T/err"
done
conf "engine=xvnc" "server=$T/rvnc/vncserver-x11" "uidisplay=auto"
out=$(DISPLAY= PATH="$T/tiger:$T/empty:$SYS" "$C" command 2>"$T/err")
check "xvnc + uidisplay auto without DISPLAY -> windows hidden + note" bash -c 'grep -q -- "-uidisplay none" <<<"$1" && grep -q "no DISPLAY" "$2"' _ "$out" "$T/err"
conf "engine=xvnc" "server=$T/rvnc/vncserver-x11" "uidisplay=none"
out=$(PATH="$T/tiger:$T/empty:$SYS" "$C" command 2>/dev/null)
check "xvnc + uidisplay=none allowed, and said (the bridge's own default would be auto)" bash -c 'grep -q -- "-engine xvnc -uidisplay none" <<<"$1"' _ "$out"
conf "engine=xwayland" "server=$T/rvnc/vncserver-x11" "uidisplay=none"
out=$(PATH="$T/empty:$SYS" "$C" command 2>/dev/null)
check "xwayland + uidisplay=none allowed too" grep -q -- "-engine xwayland -uidisplay none" <<<"$out"
conf "engine=xvnc" "server=$T/rvnc/vncserver-x11" "uidisplay=none"
out=$(PATH="$T/tiger:$T/empty:$SYS" setpriv --no-new-privs "$C" command 2>/dev/null)
check "no-new-privs + uidisplay=none -> vncserver-x11-core directly" grep -q -- "$T/rvnc/vncserver-x11-core" <<<"$out"

# ---- RealVNC's own settings: realvnc-get, and the doctor's port / IP filter
mkdir -p "$HOME/.vnc/config.d"
printf '%s\n' '_AnlLastConnTime=1' 'RfbPort=5910' 'IpClientAddresses=+192.168.1.0/255.255.255.0,+127.0.0.1,-' 'Authentication=VncAuth' 'Password=0123456789abcdef' >"$HOME/.vnc/config.d/vncserver-x11"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "rfb_port=realvnc"
check "realvnc-get RfbPort" test "$(PATH="$T/empty:$SYS" "$C" realvnc-get RfbPort)" = 5910
check "realvnc-get unset parameter -> exit 1" bash -c '! PATH="$1" "$2" realvnc-get DesktopName >/dev/null' _ "$T/empty:$SYS" "$C"
if command -v python3 >/dev/null; then
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_rv.json" 2>/dev/null
  check "doctor: port 5910 from RealVNC's own settings" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["realvnc.rfb_port"]; assert "port 5910" in c["summary"] and "vncserver-x11" in c["summary"], c' "$T/doctor_rv.json"
  check "doctor: IP filter reported" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["realvnc.ip_filter"]; assert c["status"]=="ok" and "+192.168.1.0/255.255.255.0" in c["summary"], c' "$T/doctor_rv.json"
  check "doctor: VncAuth with a password" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["realvnc.auth"]; assert c["status"]=="ok" and "VncAuth" in c["summary"], c' "$T/doctor_rv.json"
  check "doctor never prints the password hash" bash -c '! grep -q 0123456789abcdef "$1"' _ "$T/doctor_rv.json"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "rfb_port=5902"
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_rv2.json" 2>/dev/null
  check "doctor: rfb_port number beats RealVNC's RfbPort" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["realvnc.rfb_port"]; assert "port 5902 (rfb_port" in c["summary"], c' "$T/doctor_rv2.json"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=auto"
  DISPLAY= PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_rv3.json" 2>/dev/null
  check "doctor: builtin without a desktop X display -> engine.selected fail (service waits)" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["engine.selected"]; assert c["status"]=="fail" and "waits" in c["summary"], c' "$T/doctor_rv3.json"
fi
rm -rf "$HOME/.vnc"

# ---- doctor runs anywhere and emits valid JSON
conf "engine=auto" "server=$T/rvnc/vncserver-x11"
PATH="$T/decoy_suid:$T/empty:$SYS" "$C" doctor --json >"$T/doctor.json" 2>"$T/doctor.err"
if command -v python3 >/dev/null; then
  check "doctor --json parses" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert d["checks"]' "$T/doctor.json"
  # ($SYS has no sbin directory's programs, as a Debian user's PATH)
  libs=$(PATH=$PATH:/usr/sbin:/sbin ldconfig -p 2>/dev/null); want=warn
  grep -q 'libcairo\.so\.2' <<<"$libs" && grep -q 'libpangocairo-1\.0\.so\.0' <<<"$libs" && want=ok
  check "doctor: cairo and pango are looked for also when PATH has no ldconfig ($want on this machine)" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["decor.libs"]; assert c["status"]==sys.argv[2], c' "$T/doctor.json" "$want"
  check "doctor reports the RealVNC Xvnc as never used" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert any(c["id"]=="engine.realvnc_xvnc" and "never used" in c["summary"] for c in d["checks"])' "$T/doctor.json"
fi
check "doctor never executed a decoy" test ! -e "$MARK"

# ---- doctor: the clipboard line asks the bridge with its -clipboardpath option
rm -f "$BRIDGE_RAN"
PATH="$T/empty:$SYS" "$C" --display doctor --json >"$T/doctor_clip_old.json" 2>/dev/null
check "doctor: old bridge without -clipboardpath -> not checked" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d.get("bridge.clipboard"); assert c is not None and c["status"]=="info" and "older than the clipboard query" in c["summary"], c' "$T/doctor_clip_old.json"
check "doctor: old bridge never ran the clipboard query" test ! -e "$BRIDGE_RAN"

mkdir -p "$T/newpkg"
cp "$CTL" "$T/newpkg/xwlbridge-ctl"; chmod 755 "$T/newpkg/xwlbridge-ctl"
cat >"$T/newpkg/xwlbridge" <<'EOF'
#!/bin/bash
[ "${1:-}" = -version ] && { echo "xwlbridge 0.0.9"; exit 0; }
[ "${1:-}" = -help ] && { echo " -backend auto|wlr|gnome"; echo " -engine builtin|xvfb|xvnc"; echo " -uidisplay display|auto"; echo " -clipboardpath"; exit 0; }
if [ "${1:-}" = -clipboardpath ]; then shift; printf 'CLIP:'; printf ' %s' "$@"; printf '\n'; exit 0; fi
touch "$BRIDGE_RAN"
printf 'ARG=%s\n' "$@"
EOF
chmod 755 "$T/newpkg/xwlbridge"; NEWC=$T/newpkg/xwlbridge-ctl
PATH="$T/empty:$SYS" "$NEWC" --display doctor --json >"$T/doctor_clip_new.json" 2>/dev/null
check "doctor: new bridge clipboard line is its answer" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d.get("bridge.clipboard"); assert c is not None and c["status"]=="info" and c["summary"].startswith("CLIP: "), c' "$T/doctor_clip_new.json"
newargs=$(PATH="$T/empty:$SYS" "$NEWC" --display command 2>/dev/null)
newargs=${newargs#"$T/newpkg/xwlbridge"}; newargs=${newargs# }
check "doctor: the clipboard query gets the service's argv" python3 -c 'import json,sys; c=[c for c in json.load(open(sys.argv[1]))["checks"] if c["id"]=="bridge.clipboard"][0]; assert c["summary"]=="CLIP: "+sys.argv[2], (c, sys.argv[2])' "$T/doctor_clip_new.json" "$newargs"

mkdir -p "$T/slowpkg"
cp "$CTL" "$T/slowpkg/xwlbridge-ctl"; chmod 755 "$T/slowpkg/xwlbridge-ctl"
cat >"$T/slowpkg/xwlbridge" <<'EOF'
#!/bin/bash
[ "${1:-}" = -version ] && { echo "xwlbridge 0.0.9"; exit 0; }
[ "${1:-}" = -help ] && { echo " -backend auto|wlr|gnome"; echo " -engine builtin|xvfb|xvnc"; echo " -uidisplay display|auto"; echo " -clipboardpath"; exit 0; }
if [ "${1:-}" = -clipboardpath ]; then sleep 30; echo LATE; exit 0; fi
touch "$BRIDGE_RAN"
EOF
chmod 755 "$T/slowpkg/xwlbridge"; SLOWC=$T/slowpkg/xwlbridge-ctl
clip_start=$SECONDS
PATH="$T/empty:$SYS" "$SLOWC" --display doctor --json >"$T/doctor_clip_slow.json" 2>/dev/null
clip_elapsed=$((SECONDS - clip_start))
check "doctor: a bridge that hangs on -clipboardpath -> not checked in t5" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d.get("bridge.clipboard"); assert c is not None and c["status"]=="info" and "not checked" in c["summary"] and "did not answer" in c["summary"] and "LATE" not in c["summary"], c' "$T/doctor_clip_slow.json"
check "doctor: the hanging clipboard query finishes under t5, not after 30 s" test "$clip_elapsed" -lt 25

# ---- generated .desktop entries: the doctor counts the marked ones, with a hint when they are off
if command -v python3 >/dev/null; then
  APPS=$HOME/.local/share/applications
  DE=$APPS/xwlbridge
  mkdir -p "$DE"
  printf '[Desktop Entry]\nType=Application\nName=Top\nX-Xwlbridge-Generated=true\nExec=true\nX-Xwlbridge-NoExec=true\n' >"$APPS/xwlbridge-top.desktop"
  printf '[Desktop Entry]\nType=Application\nName=Foo\nX-Xwlbridge-Generated=true\nExec=true\nX-Xwlbridge-NoExec=true\n' >"$DE/foo.desktop"
  printf '[Desktop Entry]\nType=Application\nName=Not ours\n' >"$DE/other.desktop"
  conf "engine=auto" "server=$T/rvnc/vncserver-x11"
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_de.json" 2>/dev/null
  check "doctor: counts the generated desktop entries in both places" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["bridge.desktop_entries"]; assert c["status"]=="info" and c["summary"]=="desktop entries: 2 generated in " + sys.argv[2], c' "$T/doctor_de.json" "$APPS"
  conf "engine=auto" "server=$T/rvnc/vncserver-x11" "desktopfiles=off"
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_de_off.json" 2>/dev/null
  check "  ...desktopfiles=off with entries left -> still info, with a hint" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["bridge.desktop_entries"]; assert c["status"]=="info" and "desktopfiles=off" in c["detail"] and "uninstall.sh" in c["detail"], c' "$T/doctor_de_off.json"
  rm -rf "$APPS"
fi

# ---- the doctor's port check sees the fixture listeners only: a listener of the machine's does not count
if command -v python3 >/dev/null; then
  python3 -c 'import socket,time; s=socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(1); print(s.getsockname()[1], flush=True); time.sleep(60)' >"$T/hostport" &
  HOSTLIKE+=" $!"
  for _ in $(seq 50); do [ -s "$T/hostport" ] && break; sleep 0.1; done
  hp=$(cat "$T/hostport")
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "rfb_port=$hp"
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_hostport.json" 2>/dev/null
  check "doctor: a listener of the machine's (not a fixture) on the rfb_port is not seen -> port free" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["realvnc.port"]; assert c["status"]=="ok" and ("port %s is free" % sys.argv[2]) in c["summary"], c' "$T/doctor_hostport.json" "$hp"
  printf 'LISTEN 0      5      0.0.0.0:%s      0.0.0.0:*    users:(("someprog",pid=4242,fd=3))\n' "$hp" >"$T/ss/tcp"
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_hostport2.json" 2>/dev/null
  check "  ...a fixture listener on it is (doctor fails realvnc.port, naming it)" python3 -c 'import json,sys; d={c["id"]:c for c in json.load(open(sys.argv[1]))["checks"]}; c=d["realvnc.port"]; assert c["status"]=="fail" and ("port %s is in use by someprog (pid 4242)" % sys.argv[2]) in c["summary"], c' "$T/doctor_hostport2.json" "$hp"
  rm -f "$T/ss/tcp"
  unhostlike
fi

# ---- one RealVNC user-mode server per user: another one running -> run exits 75 (retried), doctor fails
# (a RealVNC server of the machine's, outside the test, runs meanwhile: the user's live service has one)
hostlike vncserver-x11-core
mkdir -p "$T/other"
printf '#!/bin/sh\nsleep 30\n' >"$T/other/vncserver-x11-core"; chmod 755 "$T/other/vncserver-x11-core"
"$T/other/vncserver-x11-core" -RfbPort=5910 & OTHER=$!
sleep 0.3
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
out=$(PATH="$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "another user-mode server -> run exits 75" test $rc -eq 75
check "  ...names it" grep -q "pid $OTHER" "$T/err"
check "  ...and did not start the bridge" test -z "$out"
if command -v python3 >/dev/null; then
  PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor2.json" 2>/dev/null
  check "doctor fails realvnc.other_server" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert any(c["id"]=="realvnc.other_server" and c["status"]=="fail" for c in d["checks"])' "$T/doctor2.json"
fi
kill $OTHER 2>/dev/null; wait $OTHER 2>/dev/null
out=$(PATH="$T/empty:$SYS" "$C" run 2>/dev/null)
check "once it is gone, run starts the bridge (the machine's own RealVNC server is not seen)" grep -q -- '-engine' <<<"$out"
# found through its control socket, as RealVNC itself finds it (ss -x): here the machine's server above, which
# pgrep does not show, so only the socket can name it
sock=/tmp/.vnc-$(id -u)/vncserver-x11.CtrlComms hl=${HOSTLIKE##* }
printf 'u_str LISTEN 0      5      %s 4711            * 0    users:(("vncserver-x11-c",pid=%s,fd=3))\n' "$sock" "$hl" >"$T/ss/unix"
out=$(PATH="$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "a server on the control socket -> run exits 75, names it" bash -c '[ $1 -eq 75 ] && [ -z "$2" ] && grep -q "pid $3:" "$4"' _ $rc "$out" "$hl" "$T/err"
# a listener whose process ss cannot show is reported as "?", which must stay literal: run from a directory with
# a one-letter name in it (the service runs in HOME), an unquoted ? expands to that name
printf 'u_str LISTEN 0      5      %s 4711            * 0\n' "$sock" >"$T/ss/unix"
mkdir -p "$T/cwd1"; : >"$T/cwd1/w"
out=$(cd "$T/cwd1" && PATH="$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "  ...a listener this user cannot inspect -> 75, said so" bash -c '[ $1 -eq 75 ] && [ -z "$2" ] && grep -qF "a process this user cannot inspect listens on $3" "$4" && ! grep -q "pid w" "$4"' _ $rc "$out" "$sock" "$T/err"
(cd "$T/cwd1" && PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_q.json" 2>/dev/null)
check "  ...doctor fails realvnc.other_server, saying so" python3 -c 'import json,sys; c=[c for c in json.load(open(sys.argv[1]))["checks"] if c["id"]=="realvnc.other_server"]; assert len(c)==1 and c[0]["status"]=="fail" and c[0]["detail"].startswith("a process this user cannot inspect listens on " + sys.argv[2]), c' "$T/doctor_q.json" "$sock"
rm -f "$T/ss/unix"
unhostlike

# ---- a RealVNC Server under a bridge started by hand (xwlbridge-ctl run, or xwlbridge ... in a terminal): the doctor
# warns that the service cannot start meanwhile, and names that bridge as the port's holder
if command -v python3 >/dev/null; then
  mkdir -p "$T/procs"; cp "$(command -v bash)" "$T/procs/xwlbridge"
  "$T/procs/xwlbridge" -c '"$1" -RfbPort=5905; :' _ "$T/other/vncserver-x11-core" & HANDBR=$!
  # up to 30 s for the look-alike to be exec'd (a loaded runner); it is there within milliseconds otherwise
  HANDRV=""; for _ in $(seq 300); do HANDRV=$(pgrep -P "$HANDBR" | head -1); [ -n "$HANDRV" ] && [ "$(cat "/proc/$HANDRV/comm" 2>/dev/null)" = vncserver-x11-c ] && break; sleep 0.1; done
  printf 'LISTEN 0      5      0.0.0.0:5905      0.0.0.0:*    users:(("vncserver-x11-c",pid=%s,fd=3))\n' "$HANDRV" >"$T/ss/tcp"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "rfb_port=5905"
  (cd "$T/cwd1" && PATH="$T/empty:$SYS" "$C" doctor --json >"$T/doctor_byhand.json" 2>/dev/null)
  check "doctor: RealVNC under a bridge started by hand -> warn realvnc.other_server, naming it" python3 -c 'import json,sys; c=[c for c in json.load(open(sys.argv[1]))["checks"] if c["id"]=="realvnc.other_server"]; assert len(c)==1 and c[0]["status"]=="warn" and "started by hand" in c[0]["summary"] and c[0]["detail"].startswith("pid %s: " % sys.argv[2]), c' "$T/doctor_byhand.json" "$HANDRV"
  check "  ...and warns realvnc.port: served by the bridge started by hand (pid N)" python3 -c 'import json,sys; c=[c for c in json.load(open(sys.argv[1]))["checks"] if c["id"]=="realvnc.port"]; assert len(c)==1 and c[0]["status"]=="warn" and ("port 5905: served by the bridge started by hand (pid %s)" % sys.argv[2]) in c[0]["summary"], c' "$T/doctor_byhand.json" "$HANDRV"
  rm -f "$T/ss/tcp"
  pkill -P "$HANDRV" 2>/dev/null; kill "$HANDRV" "$HANDBR" 2>/dev/null; wait "$HANDBR" 2>/dev/null
fi

# ---- install.sh / uninstall.sh in a scratch HOME with a fake systemd user manager
H2=$T/home2; mkdir -p "$H2" "$T/fakebin"
cat >"$T/fakebin/systemctl" <<'EOS'
#!/bin/bash
# fake `systemctl --user`: graphical-session.target is "activating" for the first 3 queries, then "active"
log=$FAKE_DIR/systemctl.log; echo "$*" >>"$log"
case "$*" in
  "--user show-environment") echo "WAYLAND_DISPLAY=wayland-0"; echo "DISPLAY=:0";;
  "--user is-active graphical-session.target")
    n=$(cat "$FAKE_DIR/gs" 2>/dev/null || echo 0); echo $((n + 1)) >"$FAKE_DIR/gs"
    if [ "$n" -lt 3 ]; then echo activating; exit 3; else echo active; fi;;
  "--user is-active xwlbridge-realvnc.service") echo active;;
  "is-active vncserver-x11-serviced.service")   # RealVNC's system service: active while $FAKE_DIR/serviced_active exists
    if [ -e "$FAKE_DIR/serviced_active" ]; then echo active; else echo inactive; exit 3; fi;;
  "--user enable xwlbridge-realvnc.service") mkdir -p "$HOME/.config/systemd/user/graphical-session.target.wants"
    ln -sf ../xwlbridge-realvnc.service "$HOME/.config/systemd/user/graphical-session.target.wants/xwlbridge-realvnc.service";;
  "--user disable --now xwlbridge-realvnc.service") rm -f "$HOME/.config/systemd/user/graphical-session.target.wants/xwlbridge-realvnc.service";;
  *) ;;
esac
exit 0
EOS
chmod 755 "$T/fakebin/systemctl"
cp "$T/fakegnome"/* "$T/fakebin/"
# rpm as Debian/Ubuntu's rpm package behaves without a system database: it creates ~/.rpmdb. The HOME-as-before checks
# below fail if any script calls rpm on such a system (CI runners have rpm installed).
cat >"$T/fakebin/rpm" <<'EOS'
#!/bin/bash
for f in /usr/lib/sysimage/rpm/rpmdb.sqlite /usr/lib/sysimage/rpm/Packages.db /var/lib/rpm/rpmdb.sqlite /var/lib/rpm/Packages /var/lib/rpm/Packages.db; do
  [ -e "$f" ] && exit 1
done
mkdir -p "$HOME/.rpmdb" && : >"$HOME/.rpmdb/rpmdb.sqlite"; exit 1
EOS
chmod 755 "$T/fakebin/rpm"
# RealVNC Server "installed" for install.sh's service choice (realvnc when vncserver-x11 is on PATH)
printf '#!/bin/sh\nexit 0\n' >"$T/fakebin/vncserver-x11"; chmod 755 "$T/fakebin/vncserver-x11"
cp "$HERE/../install.sh" "$HERE/../uninstall.sh" "$HERE/../xwlbridge-realvnc.service.in" "$HERE/../xwlbridge.service.in" "$HERE/../xwlbridge-status.desktop.in" "$HERE/../xwlbridge.conf" "$T/pkg/bin/"
EXT_UUID=xwlbridge-windows@xwlbridge
# the version name of the extension in this tree
EXT_V=$(sed -n 's/.*"version-name": "\([^"]*\)".*/\1/p' "$HERE/../../contrib/gnome-shell/xwlbridge-windows@xwlbridge/metadata.json")
export FAKE_EXT_VERSION=$EXT_V
mkdir -p "$T/pkg/bin/gnome-shell"; cp -r "$HERE/../../contrib/gnome-shell/$EXT_UUID" "$T/pkg/bin/gnome-shell/"   # the bundle's layout
before=$(cd "$H2" && find . | sort)
out=$(HOME=$H2 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" 2>&1); rc=$?
check "install.sh (no root, fake user manager) rc 0" test $rc -eq 0
check "  ...waited for graphical-session.target" grep -q 'waiting for the GNOME session to finish starting (activating)' <<<"$out"
check "  ...then (re)started the service" grep -qx -- '--user restart xwlbridge-realvnc.service' "$T/systemctl.log"
check "  ...unit rendered with the install path" grep -qx "ExecStart=$H2/.local/bin/xwlbridge-ctl run" "$H2/.config/systemd/user/xwlbridge-realvnc.service"
# a stop/logout exits 0 (the bridge's own doing); every failure status still restarts
check "  ...unit: a crash restarts, a stop is a success by its status 0 alone" bash -c 'grep -qx "Restart=on-failure" "$1" &&
  ! grep -qE "^[[:space:]]*SuccessExitStatus[[:space:]]*=" "$1" &&
  ! grep -qE "^[[:space:]]*RestartPreventExitStatus[[:space:]]*=.*\<(143|69|70|137|139)\>" "$1"' _ "$H2/.config/systemd/user/xwlbridge-realvnc.service"
check "  ...settings 0600" test "$(stat -c %a "$H2/.config/xwlbridge/xwlbridge.conf")" = 600
check "  ...app-grid entry" grep -qx "Exec=$H2/.local/bin/xwlbridge-ctl --realvnc show" "$H2/.local/share/applications/xwlbridge-status.desktop"
E2=$H2/.local/share/gnome-shell/extensions/$EXT_UUID
check "  ...window extension installed (metadata.json, extension.js)" bash -c 'cmp -s "$1/metadata.json" "$2/metadata.json" && cmp -s "$1/extension.js" "$2/extension.js"' _ "$E2" "$HERE/../../contrib/gnome-shell/$EXT_UUID"
check "  ...and enabled for the next login (enabled-extensions)" grep -qF "'$EXT_UUID'" "$T/gsettings.d/enabled-extensions"
check "  ...says a new extension needs one log-out/log-in" grep -q "installed and enabled. It starts after you log out and in once" <<<"$out"
check "  ...manifest records that install.sh enabled it" grep -qx "extension-enabled $EXT_UUID" "$H2/.local/share/xwlbridge/manifest"
out=$(HOME=$H2 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$H2/.local/share/xwlbridge/uninstall.sh" --purge 2>&1); rc=$?
check "uninstall.sh --purge rc 0" test $rc -eq 0
after=$(cd "$H2" && find . | sort)
[ "$before" = "$after" ] || { echo "--- HOME difference (before vs after) for: ...HOME exactly as before the install"; diff <(echo "$before") <(echo "$after"); env | grep -E "^XDG_|^TMPDIR=|^HOME=" | sed "s/^/env: /"; }
check "  ...HOME exactly as before the install" test "$before" = "$after"
check "  ...uninstall disabled the window extension again" bash -c '! grep -qF "$1" "$2/gsettings.d/enabled-extensions"' _ "$EXT_UUID" "$T"

# uninstall.sh removes only the generated desktop entries (those with the marker) at the top level and in
# the old subdirectory, then the old subdirectory when it is left empty
HDE=$T/home_de; mkdir -p "$HDE"
HOME=$HDE XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start >/dev/null 2>&1
APPS=$HDE/.local/share/applications
DE=$APPS/xwlbridge; mkdir -p "$DE"
printf '[Desktop Entry]\nType=Application\nName=Top\nX-Xwlbridge-Generated=true\nExec=true\nX-Xwlbridge-NoExec=true\n' >"$APPS/xwlbridge-top.desktop"
printf '[Desktop Entry]\nType=Application\nName=Not ours\n' >"$APPS/xwlbridge-foreign.desktop"
for n in one two; do printf '[Desktop Entry]\nType=Application\nName=%s\nX-Xwlbridge-Generated=true\nExec=true\nX-Xwlbridge-NoExec=true\n' "$n" >"$DE/$n.desktop"; done
printf '[Desktop Entry]\nType=Application\nName=Not ours\n' >"$DE/other.desktop"
mkdir -p "$HDE/.local/share/xwlbridge/used"; : >"$HDE/.local/share/xwlbridge/used/xwlbridge-top.desktop"
out=$(HOME=$HDE XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$HDE/.local/share/xwlbridge/uninstall.sh" 2>&1); rc=$?
check "uninstall removes only the marked generated desktop entries in both places" bash -c '[ $1 -eq 0 ] && [ ! -e "$2/xwlbridge-top.desktop" ] && [ ! -e "$3/one.desktop" ] && [ ! -e "$3/two.desktop" ] && [ -f "$2/xwlbridge-foreign.desktop" ] && [ -f "$3/other.desktop" ] && grep -q "removed 3 generated desktop entry(s)" <<<"$4"' _ $rc "$APPS" "$DE" "$out"
check "  ...and the records of their last use, so that nothing of ours is left there" test ! -e "$HDE/.local/share/xwlbridge"
rm -rf "$HDE"

# make-bundle.sh asks the binary for the gnome feature, and hears its -help out: one that has more to write after that
# line is bundled (a pipe into grep -q would be gone by then), one without the feature is not
MB=$T/mb; mkdir -p "$MB"
printf '#!/bin/bash\necho " -backend auto|wlr|gnome"; sleep 0.3; echo " -engine builtin"\n' >"$MB/gnome"
printf '#!/bin/bash\necho " -backend auto|wlr"\n' >"$MB/plain"; chmod 755 "$MB/gnome" "$MB/plain"
out=$(bash "$HERE/../make-bundle.sh" --bin "$MB/gnome" --out "$MB/out" 2>&1); rc=$?
check "make-bundle.sh: a binary with the gnome feature is bundled, however long its -help goes on" bash -c '[ $1 -eq 0 ] && [ -f "$2" ] && [ -f "$2.sha256" ]' _ $rc "$(tail -n 1 <<<"$out")"
out=$(bash "$HERE/../make-bundle.sh" --bin "$MB/plain" --out "$MB/out2" 2>&1); rc=$?
check "  ...one without it is refused" bash -c '[ $1 -eq 1 ] && [ "$2" = "make-bundle.sh: $3 lacks the gnome feature" ] && [ ! -e "$4" ]' _ $rc "$out" "$MB/plain" "$MB/out2"
rm -rf "$MB"

# a user whose RealVNC settings already choose the port: left to RealVNC
H3=$T/home3; mkdir -p "$H3/.vnc/config.d" "$H3/.cache"
printf '%s\n' 'RfbPort=5910' 'IpClientAddresses=+127.0.0.1,-' >"$H3/.vnc/config.d/vncserver-x11"
before=$(cd "$H3" && find . | sort)
out=$(HOME=$H3 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start 2>&1); rc=$?
check "install with RealVNC's own RfbPort -> rfb_port=realvnc" bash -c '[ $1 -eq 0 ] && grep -qx "rfb_port=realvnc" "$2" && grep -q "RfbPort=5910" <<<"$3"' _ $rc "$H3/.config/xwlbridge/xwlbridge.conf" "$out"
check "  ...RealVNC's file untouched" test "$(cat "$H3/.vnc/config.d/vncserver-x11")" = "$(printf '%s\n' 'RfbPort=5910' 'IpClientAddresses=+127.0.0.1,-')"
# the bridge's -uidisplay hook copy (newer bridges: ~/.cache/xwlbridge) is runtime litter of ours
mkdir -p "$H3/.cache/xwlbridge"; : >"$H3/.cache/xwlbridge/xwlbridge-uihook-0123456789abcdef.so"
# (a bridge of the machine's, outside the test, runs meanwhile: the user's live service has one)
hostlike xwlbridge
HOME=$H3 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$H3/.local/share/xwlbridge/uninstall.sh" --purge >/dev/null 2>&1
unhostlike
after=$(cd "$H3" && find . | sort)
[ "$before" = "$after" ] || { echo "--- HOME difference (before vs after) for: ...uninstall --purge: HOME as before (hook cache dir removed, RealVNC settings kept)"; diff <(echo "$before") <(echo "$after"); env | grep -E "^XDG_|^TMPDIR=|^HOME=" | sed "s/^/env: /"; }
check "  ...uninstall --purge: HOME as before (hook cache dir removed, RealVNC settings kept)" test "$before" = "$after"
# --purge without the before-list keeps ~/.vnc entirely (it cannot tell the user's files from RealVNC's new ones)
H6=$T/home6; mkdir -p "$H6/.vnc/config.d"; printf 'Password=x\n' >"$H6/.vnc/config.d/vncserver-x11"
HOME=$H6 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start >/dev/null 2>&1
: >"$H6/.vnc/created-after-install"
rm -f "$H6/.local/share/xwlbridge/vnc-before.list"
out=$(HOME=$H6 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$H6/.local/share/xwlbridge/uninstall.sh" --purge 2>&1)
check "uninstall --purge without vnc-before.list keeps ~/.vnc" bash -c '[ -f "$1/.vnc/config.d/vncserver-x11" ] && [ -f "$1/.vnc/created-after-install" ] && grep -q "kept ~/.vnc" <<<"$2"' _ "$H6" "$out"
# with the list: only what appeared since goes; a name with a newline cannot reach outside ~/.vnc
H7=$T/home7; mkdir -p "$H7/.vnc/config.d"; printf 'Password=x\n' >"$H7/.vnc/config.d/vncserver-x11"; : >"$H7/victim"
HOME=$H7 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start >/dev/null 2>&1
: >"$H7/.vnc/new-after-install"
mkdir -p "$H7/.vnc/evil"$'\n'"$H7" && : >"$H7/.vnc/evil"$'\n'"$H7/victim"   # find prints "...evil" + newline + "$H7/victim"
HOME=$H7 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$H7/.local/share/xwlbridge/uninstall.sh" --purge >/dev/null 2>&1
check "uninstall --purge: new files gone, old settings and files outside ~/.vnc kept" bash -c '[ ! -e "$1/.vnc/new-after-install" ] && [ -f "$1/.vnc/config.d/vncserver-x11" ] && [ -f "$1/victim" ]' _ "$H7"
# a link inside ~/.vnc plus a crafted name: nothing outside ~/.vnc is reached
H8=$T/home8; mkdir -p "$H8/.vnc/config.d"; printf 'Password=x\n' >"$H8/.vnc/config.d/vncserver-x11"; : >"$H8/victim"
HOME=$H8 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start >/dev/null 2>&1
ln -s "$H8" "$H8/.vnc/aaa"
mkdir -p "$H8/.vnc/evil"$'\n'"$H8/.vnc/aaa" && : >"$H8/.vnc/evil"$'\n'"$H8/.vnc/aaa/victim"   # a line "$H8/.vnc/aaa/victim"
HOME=$H8 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$H8/.local/share/xwlbridge/uninstall.sh" --purge >/dev/null 2>&1
check "uninstall --purge: a link in ~/.vnc plus a crafted name keeps the file outside" bash -c '[ -f "$1/victim" ] && [ -f "$1/.vnc/config.d/vncserver-x11" ] && [ ! -e "$1/.vnc/aaa" ]' _ "$H8"
# the -uidisplay hook stays while a bridge started by hand runs; stale engine dirs go
H9=$T/home9; RT9=$T/rt9; mkdir -p "$H9" "$RT9" "$T/procs"; cp "$(command -v bash)" "$T/procs/xwlbridge"
HOME=$H9 XDG_CONFIG_HOME= XDG_DATA_HOME= XDG_RUNTIME_DIR=$RT9 FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start >/dev/null 2>&1
: >"$RT9/xwlbridge-uihook-0123456789abcdef.so"
mkdir -p "$RT9/xwlbridge-displays"; echo "999999999 1" >"$RT9/xwlbridge-displays/20"   # a dead bridge's entry
"$T/procs/xwlbridge" -c 'sleep 30; :' & HANDMADE=$!
sleep 30 & LIVE=$!; ( exit 0 ) & DEADP=$!; wait $DEADP
mkdir -p "$RT9/xwlbridge-$DEADP-abcdef" "$RT9/xwlbridge-$LIVE-ghijkl"; : >"$RT9/xwlbridge-$DEADP-abcdef/Xauthority"
out=$(HOME=$H9 XDG_CONFIG_HOME= XDG_DATA_HOME= XDG_RUNTIME_DIR=$RT9 FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$H9/.local/share/xwlbridge/uninstall.sh" 2>&1)
check "uninstall keeps the hook while a hand-started bridge runs" bash -c '[ -f "$1/xwlbridge-uihook-0123456789abcdef.so" ] && grep -q "kept the -uidisplay hook" <<<"$2"' _ "$RT9" "$out"
check "  ...removes the empty display registry and dead bridges' entries" bash -c '[ ! -e "$1/xwlbridge-displays" ]' _ "$RT9"
check "  ...and removes a dead bridge's engine directory, not a live one's" bash -c '[ ! -e "$1/xwlbridge-$2-abcdef" ] && [ -d "$1/xwlbridge-$3-ghijkl" ]' _ "$RT9" "$DEADP" "$LIVE"
kill $HANDMADE $LIVE 2>/dev/null; wait $HANDMADE $LIVE 2>/dev/null
out=$(HOME=$T/home4 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash -c 'mkdir -p "$HOME"; bash "$1" --bin "$2" --port realvnc --no-start' _ "$T/pkg/bin/install.sh" "$T/pkg/bin/xwlbridge" 2>&1); rc=$?
check "install --port realvnc" bash -c '[ $1 -eq 0 ] && grep -qx "rfb_port=realvnc" "$2"' _ $rc "$T/home4/.config/xwlbridge/xwlbridge.conf"
out=$(HOME=$T/home5 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash -c 'mkdir -p "$HOME"; bash "$1" --bin "$2" --port bogus --no-start' _ "$T/pkg/bin/install.sh" "$T/pkg/bin/xwlbridge" 2>&1); rc=$?
check "install --port bogus -> refused" test $rc -ne 0
# RealVNC's port in use: install.sh says by whom when it can tell, and finishes the install. A listener of another
# user (root's vncserver-x11-serviced, say) has no users: field in ss, and install.sh used to end right there
# (errexit), with rc 1, no message and no manifest, so uninstall.sh could not remove what it had put.
# portcase NAME SS-LINE: a fresh install --port realvnc while SS-LINE listens on 5900
portcase() {
  local h=$T/home_port_$1
  mkdir -p "$h"; printf '%s\n' "$2" >"$T/ss/tcp"
  out=$(HOME=$h XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --port realvnc --no-start 2>&1); rc=$?
  rm -f "$T/ss/tcp"
}
L5900='LISTEN 0      5      0.0.0.0:5900      0.0.0.0:*'
portcase other "$L5900"
check "install --port realvnc, 5900 held by another user's process (no owner in ss) -> rc 0" test $rc -eq 0
check "  ...warns, naming another user's process" grep -qxF "install.sh: warning: port 5900 (RealVNC's RfbPort) is in use now (another user's process): the service can serve it only once that has stopped; see xwlbridge-ctl doctor" <<<"$out"
check "  ...rfb_port=realvnc" grep -qx "rfb_port=realvnc" "$T/home_port_other/.config/xwlbridge/xwlbridge.conf"
check "  ...manifest written: the install is tracked" grep -qx "config $T/home_port_other/.config/xwlbridge/xwlbridge.conf" "$T/home_port_other/.local/share/xwlbridge/manifest"
out=$(HOME=$T/home_port_other XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/home_port_other/.local/share/xwlbridge/uninstall.sh" 2>&1); rc=$?
check "  ...and uninstall.sh removes it" bash -c '[ $1 -eq 0 ] && [ ! -e "$2/.local/bin/xwlbridge" ] && [ ! -e "$2/.local/share/xwlbridge" ] && [ ! -e "$2/.config/xwlbridge" ]' _ $rc "$T/home_port_other"
: >"$T/serviced_active"
portcase serviced "$L5900"
rm -f "$T/serviced_active"
check "  ...RealVNC's system service active: named as the holder of 5900" bash -c '[ $1 -eq 0 ] && grep -qF "port 5900 (RealVNC'"'"'s RfbPort) is in use now (RealVNC'"'"'s system service vncserver-x11-serviced)" <<<"$2"' _ $rc "$out"
portcase visible "$L5900    users:((\"vncserver-x11-c\",pid=4242,fd=7))"
check "  ...an owner ss shows: named with its pid" bash -c '[ $1 -eq 0 ] && grep -qF "port 5900 (RealVNC'"'"'s RfbPort) is in use now (vncserver-x11-c pid 4242)" <<<"$2"' _ $rc "$out"
# without --port, 5900 in use: this desktop gets 5901
H25=$T/home25; mkdir -p "$H25"; printf '%s\n' "$L5900" >"$T/ss/tcp"
out=$(HOME=$H25 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start 2>&1); rc=$?
rm -f "$T/ss/tcp"
check "install with 5900 in use -> rfb_port=5901, said so" bash -c '[ $1 -eq 0 ] && grep -qx "rfb_port=5901" "$2" && grep -qF "port 5900 is taken" <<<"$3"' _ $rc "$H25/.config/xwlbridge/xwlbridge.conf" "$out"

# ---- install without RealVNC Server: the display service
mkdir -p "$T/fakebin_norvnc"; cp "$T/fakebin/systemctl" "$T/fakegnome"/* "$T/fakebin_norvnc/"
H10=$T/home10; mkdir -p "$H10"; : >"$T/systemctl.log"
out=$(HOME=$H10 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin_norvnc:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start 2>&1); rc=$?
check "install without RealVNC -> xwlbridge.service enabled" bash -c '[ $1 -eq 0 ] && grep -qx -- "--user enable xwlbridge.service" "$2" && ! grep -q -- "enable xwlbridge-realvnc.service" "$2"' _ $rc "$T/systemctl.log"
check "  ...both units installed; the display unit runs --display run" bash -c 'grep -qx "ExecStart=$1/.local/bin/xwlbridge-ctl --display run" "$1/.config/systemd/user/xwlbridge.service" && [ -f "$1/.config/systemd/user/xwlbridge-realvnc.service" ]' _ "$H10"
HOME=$H10 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$T PATH="$T/fakebin_norvnc:$T/empty:$SYS" bash "$H10/.local/share/xwlbridge/uninstall.sh" >/dev/null 2>&1
check "  ...uninstall removes both units" bash -c '[ ! -e "$1/.config/systemd/user/xwlbridge.service" ] && [ ! -e "$1/.config/systemd/user/xwlbridge-realvnc.service" ]' _ "$H10"

# ---- the window extension: opt-out, upgrades, a user's own choice, unsupported GNOME, no dconf
FX=$T/fx; mkdir -p "$FX"
xinst() { HOME=$1 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$FX PATH="$T/fakebin:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start "${@:2}" 2>&1; }
xuninst() { HOME=$1 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$FX PATH="$T/fakebin:$T/empty:$SYS" bash "$1/.local/share/xwlbridge/uninstall.sh" "${@:2}" 2>&1; }
enabled_list() { cat "$FX/gsettings.d/enabled-extensions" 2>/dev/null; }
H20=$T/home20; mkdir -p "$H20/.local/share/gnome-shell/extensions/someone@else"   # the user's own extensions dir
mkdir -p "$FX/gsettings.d"; printf '%s\n' "['someone@else']" >"$FX/gsettings.d/enabled-extensions"
E20=$H20/.local/share/gnome-shell/extensions/$EXT_UUID
out=$(xinst "$H20"); rc=$?
check "extension: install keeps the user's other extensions enabled" bash -c '[ $1 -eq 0 ] && [ "$(cat "$2/gsettings.d/enabled-extensions")" = "['"'"'someone@else'"'"', '"'"'$3'"'"']" ]' _ $rc "$FX" "$EXT_UUID"
out=$(xinst "$H20"); rc=$?
check "  ...an upgrade with nothing new: listed once, no log-out note" bash -c '[ $1 -eq 0 ] && [ "$(grep -o "$3" "$2/gsettings.d/enabled-extensions" | wc -l)" = 1 ] && ! grep -q "^==> GNOME Shell extension.*log out" <<<"$4" && grep -q "^==> GNOME Shell extension $3: installed and enabled\$" <<<"$4"' _ $rc "$FX" "$EXT_UUID" "$out"
printf '// a newer version\n' >>"$E20/extension.js"
out=$(xinst "$H20")
check "  ...an upgrade that changes it: runs after the next login" grep -q "updated; GNOME runs the new version after you log out and in once" <<<"$out"
# the user turned it off in the Extensions app: an upgrade respects that
printf '%s\n' "['someone@else']" >"$FX/gsettings.d/enabled-extensions"; printf '%s\n' "['$EXT_UUID']" >"$FX/gsettings.d/disabled-extensions"
out=$(xinst "$H20")
check "  ...turned off by the user: an upgrade keeps it off" bash -c 'grep -q "kept disabled" <<<"$1" && [ "$(cat "$2/gsettings.d/enabled-extensions")" = "['"'"'someone@else'"'"']" ]' _ "$out" "$FX"
# ...also when it was only taken off enabled-extensions
rm -f "$FX/gsettings.d/disabled-extensions"
out=$(xinst "$H20")
check "  ...taken off enabled-extensions only: still kept off" bash -c 'grep -q "kept disabled" <<<"$1" && [ "$(cat "$2/gsettings.d/enabled-extensions")" = "['"'"'someone@else'"'"']" ]' _ "$out" "$FX"
printf '%s\n' "['someone@else', '$EXT_UUID']" >"$FX/gsettings.d/enabled-extensions"
# --no-extension on an install that has it: removed, disabled, extension=off kept for later upgrades
out=$(xinst "$H20" --no-extension); rc=$?
check "--no-extension: removes the extension it installed and disables it" bash -c '[ $1 -eq 0 ] && [ ! -e "$2" ] && [ "$(cat "$3/gsettings.d/enabled-extensions")" = "['"'"'someone@else'"'"']" ]' _ $rc "$E20" "$FX"
check "  ...the user's own extensions dir is kept" test -d "$H20/.local/share/gnome-shell/extensions/someone@else"
check "  ...settings: extension=off" grep -qx "extension=off" "$H20/.config/xwlbridge/xwlbridge.conf"
check "  ...manifest no longer lists its files or that it was enabled" bash -c '! grep -qE "^(file .*$1/|extension-enabled )" "$2"' _ "$EXT_UUID" "$H20/.local/share/xwlbridge/manifest"
out=$(xinst "$H20")
check "  ...a later upgrade leaves it out (extension=off)" bash -c '[ ! -e "$1" ] && grep -q "not installed (extension=off" <<<"$2"' _ "$E20" "$out"
xuninst "$H20" >/dev/null
check "  ...uninstall keeps the user's other extensions" bash -c '[ -d "$1/.local/share/gnome-shell/extensions/someone@else" ] && [ "$(cat "$2/gsettings.d/enabled-extensions")" = "['"'"'someone@else'"'"']" ]' _ "$H20" "$FX"
# a running GNOME Shell stores a change after gnome-extensions has returned: the UUID stays in neither list, and the
# user's own entries in both are as they were
HL=$T/home_lists; G=$FX/gsettings.d; EN="'b@two', 'a@one'"; : >"$FX/shell_knows_ext"; : >"$FX/ext_write_delay"
for how in "uninstall.sh" "install.sh --no-extension" "uninstall.sh, turned off by the user before"; do
  rm -rf "$HL"; mkdir -p "$HL"; printf '%s\n' "[$EN]" >"$G/enabled-extensions"; printf '%s\n' "['z@off', 'y@off']" >"$G/disabled-extensions"
  xinst "$HL" >/dev/null; sleep 0.5; was=$(cat "$G/enabled-extensions")
  case $how in
    install*) xinst "$HL" --no-extension >/dev/null;;
    *before) printf '%s\n' "[$EN]" >"$G/enabled-extensions"; printf '%s\n' "['z@off', '$EXT_UUID', 'y@off']" >"$G/disabled-extensions"; xuninst "$HL" >/dev/null;;
    *) xuninst "$HL" >/dev/null;;
  esac
  sleep 0.5   # (what GNOME Shell was asked for is stored by now)
  check "GNOME Shell runs, $how: the UUID in neither list, the user's entries as they were" \
    test "$was | $(cat "$G/enabled-extensions") | $(cat "$G/disabled-extensions")" = "[$EN, '$EXT_UUID'] | [$EN] | ['z@off', 'y@off']"
done
rm -f "$FX/shell_knows_ext" "$FX/ext_write_delay" "$G"/*; printf '%s\n' "['someone@else']" >"$G/enabled-extensions"
# a fresh install with --no-extension
H21=$T/home21; mkdir -p "$H21"; before=$(cd "$H21" && find . | sort); : >"$FX/gnome.log"
out=$(xinst "$H21" --no-extension); rc=$?
check "fresh install --no-extension: no extension, no GNOME setting written" bash -c '[ $1 -eq 0 ] && [ ! -e "$2/.local/share/gnome-shell" ] && ! grep -q "^gsettings set" "$3/gnome.log" && grep -qx "extension=off" "$2/.config/xwlbridge/xwlbridge.conf"' _ $rc "$H21" "$FX"
xuninst "$H21" --purge >/dev/null; after=$(cd "$H21" && find . | sort)
check "  ...uninstall --purge: HOME as before" test "$before" = "$after"
# GNOME Shell 46: the extension is for 49 and 50
H22=$T/home22; mkdir -p "$H22"
out=$(FAKE_SHELL_VERSION=46.0 xinst "$H22")
check "GNOME Shell 46: extension not installed, said why" bash -c '[ ! -e "$1/.local/share/gnome-shell" ] && grep -q "it is for GNOME Shell 49 and 50; this is 46" <<<"$2"' _ "$H22" "$out"
xuninst "$H22" >/dev/null
# GNOME settings not writable here (gsettings' memory backend: no session bus / dconf)
H23=$T/home23; mkdir -p "$H23"; : >"$FX/gs_memory_backend"
out=$(xinst "$H23"); rc=$?
rm -f "$FX/gs_memory_backend"
check "settings not writable: files installed, the user is told how to enable it" bash -c '[ $1 -eq 0 ] && [ -f "$2/.local/share/gnome-shell/extensions/$4/extension.js" ] && grep -q "could not enable it" <<<"$3" && grep -q "gnome-extensions enable $4" <<<"$3"' _ $rc "$H23" "$out" "$EXT_UUID"
check "  ...manifest: not recorded as enabled" bash -c '! grep -q "^extension-enabled" "$1"' _ "$H23/.local/share/xwlbridge/manifest"
xuninst "$H23" >/dev/null
check "  ...uninstall removes the files" test ! -e "$H23/.local/share/gnome-shell"

# ---- the extension setting: validation, the bridge's environment, doctor
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "extension=maybe"
PATH="$T/empty:$SYS" "$C" command >/dev/null 2>"$T/err"; rc=$?
check "extension=maybe -> exit 78, named" bash -c '[ $1 -eq 78 ] && grep -qF "extension: '"'"'maybe'"'"' is not auto or off" "$2"' _ $rc "$T/err"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "extension=off"
PATH="$T/empty:$SYS" "$C" command >/dev/null 2>"$T/err"
check "extension=off: command names the bridge's environment" grep -q "environment: XWLBRIDGE_WINDOWS_EXTENSION=off" "$T/err"
out=$(PATH="$T/empty:$SYS" "$C" run 2>/dev/null)
check "  ...run gives it to the bridge" grep -qx "ENV_WINDOWS_EXTENSION=off" <<<"$out"
out=$(PATH="$T/empty:$SYS" "$C" --display run 2>/dev/null)
check "  ...--display run too" grep -qx "ENV_WINDOWS_EXTENSION=off" <<<"$out"
# ---- the tray setting: on by default, off runs the bridge with -notray
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
out=$(PATH="$T/empty:$SYS" "$C" command 2>&1)
check "tray (default on): the bridge is not given -notray" bash -c '! grep -q -- "-notray" <<<"$1"' _ "$out"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "tray=off"
out=$(PATH="$T/empty:$SYS" "$C" command 2>&1)
check "tray=off: the bridge runs with -notray" grep -q -- "-notray" <<<"$out"
out=$( (PATH="$T/empty:$SYS" "$C" --display command 2>&1) || true )
check "  ...--display too" grep -q -- "-notray" <<<"$out"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "tray=sometimes"
PATH="$T/empty:$SYS" "$C" command >/dev/null 2>"$T/err"; trc=$?
check "tray=sometimes -> exit 78, named" bash -c '[ $1 -eq 78 ] && grep -qF "tray: '"'"'sometimes'"'"' is not on or off" "$2"' _ $trc "$T/err"
# a valid configuration again (the next tests would inherit the invalid tray value)
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"

out=$(env -u XWLBRIDGE_WINDOWS_EXTENSION PATH="$T/empty:$SYS" "$C" run 2>/dev/null)
check "extension=auto (default): nothing set for the bridge" grep -qx "ENV_WINDOWS_EXTENSION=unset" <<<"$out"
if command -v python3 >/dev/null; then
  FD=$T/fd; mkdir -p "$FD/gsettings.d"
  wdoc() { FAKE_DIR=$FD PATH="$T/fakegnome:$T/empty:$SYS" "$C" "$@" doctor --json 2>/dev/null | python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="gnome.windows_extension"]; print(c[0]["status"] + " " + c[0]["summary"] if c else "missing")'; }
  out=$(wdoc); check "doctor: window extension not installed -> info" grep -q "^info .*is not installed" <<<"$out"
  out=$(wdoc --display); check "  ...the display service's doctor checks it too" grep -q "^info .*is not installed" <<<"$out"
  # a system-wide copy (this project's .deb has one in /usr/share): found where GNOME Shell looks, XDG_DATA_DIRS
  SE=$T/xdgdata/gnome-shell/extensions/$EXT_UUID; mkdir -p "$SE"; cp "$HERE/../../contrib/gnome-shell/$EXT_UUID/metadata.json" "$SE/"
  out=$(wdoc); check "doctor: a system-wide copy (XDG_DATA_DIRS) -> installed there, not enabled -> warn" grep -qF "is installed ($SE) but not enabled" <<<"$out"
  out=$(XDG_DATA_DIRS=$T/nothing:$T/xdgdata/ wdoc); check "  ...in any of the system data directories" grep -qF "is installed ($SE) but not enabled" <<<"$out"
  WE=$HOME/.local/share/gnome-shell/extensions/$EXT_UUID; mkdir -p "$WE"; cp "$HERE/../../contrib/gnome-shell/$EXT_UUID/metadata.json" "$WE/"
  out=$(wdoc); check "doctor: installed, not enabled -> warn (the user's copy first, as GNOME Shell loads it)" grep -qF "is installed ($WE) but not enabled" <<<"$out"
  printf '%s\n' "['$EXT_UUID']" >"$FD/gsettings.d/enabled-extensions"; : >"$FD/shell_running"
  out=$(wdoc); check "doctor: enabled but not loaded by this session -> warn: log out and in" grep -q "^warn .*has not loaded it: log out and in once" <<<"$out"
  : >"$FD/ext_active"
  out=$(wdoc); check "doctor: active -> ok with version and API" grep -q "^ok window extension $EXT_UUID $EXT_V is active (API v1)" <<<"$out"
  : >"$FD/ext_squatter"
  out=$(wdoc); check "doctor: the name held by a process that is not gnome-shell -> warn, naming it" grep -q "^warn org.xwlbridge.Windows is held by :1.73 (pid 4242), which is not gnome-shell" <<<"$out"
  rm -f "$FD/ext_squatter"; : >"$FD/ext_notags"
  out=$(wdoc); check "doctor: a mutter without window tags (no move-resize) -> warn" grep -q "^warn .*can't move windows here" <<<"$out"
  rm -f "$FD/ext_notags"
  # which version runs: GNOME Shell loads an extension's files at login only, so after an upgrade the old one runs on
  EXT_SRC_DIR=$HERE/../../contrib/gnome-shell/$EXT_UUID
  check "the extension has a version name of its own (every one up to 0.3.0 said 1.0)" bash -c '[ -n "$1" ] && [ "$1" != 1.0 ]' _ "$EXT_V"
  check "  ...the same in metadata.json, extension.js and the ctl" bash -c 'grep -qxF "const VERSION_NAME = '"'"'$1'"'"';" "$2" && grep -qE "^WINDOWS_EXT_VERSION=${1//./\\.}( |\$)" "$3"' _ "$EXT_V" "$EXT_SRC_DIR/extension.js" "$CTL"
  wdetail() { FAKE_DIR=$FD PATH="$T/fakegnome:$T/empty:$SYS" "$C" doctor --json 2>/dev/null | python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="gnome.windows_extension"]; print(c[0]["detail"].replace("\n", " / ") if c else "missing")'; }
  : >"$FD/ext_old"
  out=$(wdoc); check "doctor: upgraded, GNOME Shell still runs 0.3.0's extension -> warn: log out and in" \
    grep -qxF "warn window extension $EXT_UUID $EXT_V is installed ($WE), but GNOME Shell still runs version 1.0: log out and in once" <<<"$out"
  # the same with a system-wide copy (the Debian package's upgrade)
  mv "$WE" "$T/we.away"; out=$(wdoc); mv "$T/we.away" "$WE"
  check "  ...the package's upgrade too" grep -qxF "warn window extension $EXT_UUID $EXT_V is installed ($SE), but GNOME Shell still runs version 1.0: log out and in once" <<<"$out"
  rm -f "$FD/ext_old"
  out=$(wdoc); check "  ...after the login: ok" grep -q "^ok window extension $EXT_UUID $EXT_V is active (API v1) ($WE)" <<<"$out"
  # a later upgrade, from this release's extension to a newer one
  sed -i 's/"version-name": "[^"]*"/"version-name": "99.1"/' "$WE/metadata.json"
  out=$(wdoc); check "doctor: a later version installed, this one still runs -> warn: log out and in, naming both" \
    grep -qxF "warn window extension $EXT_UUID 99.1 is installed ($WE), but GNOME Shell still runs version $EXT_V: log out and in once" <<<"$out"
  # an old copy that is also the installed one: a login would load it again
  sed -i 's/"version-name": "[^"]*"/"version-name": "1.0"/' "$WE/metadata.json"; : >"$FD/ext_old"
  out=$(wdoc); check "doctor: 0.3.0's extension installed and running -> warn: not this release's" \
    grep -qxF "warn window extension $EXT_UUID 1.0 is active ($WE), but this release comes with version $EXT_V" <<<"$out"
  out=$(wdetail); check "  ...it hides the package's own copy: says which to delete" grep -qF "GNOME uses this copy, not the package's ($SE): delete $WE, then log out and in once." <<<"$out"
  rm -rf "$T/xdgdata/gnome-shell"
  out=$(wdetail); check "  ...no other copy: install.sh again" grep -qF "run its install.sh again, then log out and in once" <<<"$out"
  mv "$WE" "$T/we.away"
  out=$(wdoc); check "doctor: the files are gone, 0.3.0's extension still runs -> warn" \
    grep -qxF "warn window extension $EXT_UUID 1.0 is active, but this release comes with version $EXT_V" <<<"$out"
  mv "$T/we.away" "$WE"; cp "$EXT_SRC_DIR/metadata.json" "$WE/"
  # turned off or missing: nothing runs, so there is no version to compare
  rm -f "$FD/ext_active"; printf '@as []\n' >"$FD/gsettings.d/enabled-extensions"
  out=$(wdoc); check "doctor: upgraded while the extension is turned off -> not enabled, no word of an old version" \
    grep -qxF "warn window extension $EXT_UUID $EXT_V is installed ($WE) but not enabled" <<<"$out"
  mv "$WE" "$T/we.away"
  out=$(wdoc); check "doctor: upgraded without the extension -> info, not installed" grep -qxF "info window extension $EXT_UUID is not installed" <<<"$out"
  mv "$T/we.away" "$WE"; printf '%s\n' "['$EXT_UUID']" >"$FD/gsettings.d/enabled-extensions"
  rm -f "$FD/ext_old"; : >"$FD/ext_active"; : >"$FD/ext_mute"
  out=$(wdoc); check "doctor: no answer to which version runs -> warn, not ok" grep -q "^warn .*did not say which version GNOME Shell runs" <<<"$out"
  rm -f "$FD/ext_mute"
  rm -f "$FD/ext_active"; printf 'true\n' >"$FD/gsettings.d/disable-user-extensions"
  out=$(wdoc); check "doctor: user extensions turned off by GNOME -> warn" grep -q "^warn .*GNOME has turned off all user extensions" <<<"$out"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "extension=off"
  out=$(wdoc); check "doctor: extension=off -> info" grep -q "^info .*turned off (extension=off)" <<<"$out"
  rm -rf "$HOME/.local/share/gnome-shell" "$T/xdgdata/gnome-shell"
fi

# ---- the Debian package's system-wide window extension: run (the service's start) enables it for the user once,
# with a marker, and leaves it alone from then on (a disable stays), with extension=off, beside install.sh's own
# copy, on a GNOME Shell it is not for, and without GNOME's settings; it never holds the bridge up
SX=$T/xdgdata/gnome-shell/extensions/$EXT_UUID   # $XDG_DATA_DIRS (exported at the top) stands for /usr/local/share:/usr/share
mkdir -p "$SX"; cp "$HERE/../../contrib/gnome-shell/$EXT_UUID/metadata.json" "$HERE/../../contrib/gnome-shell/$EXT_UUID/extension.js" "$SX/"
FE=$T/fe MK=$HOME/.local/state/xwlbridge/extension-enabled ME=$(id -un)
ROLE="the window integration of -showwindows (it also tells the bridge GNOME's primary monitor on mutter 50.1)"
# efresh: a fresh user (no marker, the extension in neither list) in a session whose GNOME Shell 50.1 found the
# system-wide copy at login
efresh() { rm -rf "$FE" "$HOME/.local/state" "$HOME/.local/share/gnome-shell"; mkdir -p "$FE/gsettings.d"; : >"$FE/gnome.log"; : >"$FE/shell_running"; : >"$FE/shell_knows_ext"; }
# erun [CTL OPTIONS]: `run` with the fake GNOME tools; the (fake) bridge's output in $out, its status in $rc, the ctl's lines in $T/err
erun() { out=$(FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" "$C" "$@" run 2>"$T/err"); rc=$?; }
started() { [ $rc -eq 0 ] && grep -qx -- "ARG=-engine" <<<"$out"; }   # the bridge was started
in_list() { grep -qF "'$EXT_UUID'" "$FE/gsettings.d/$1" 2>/dev/null; }
marker_is() { local s; read -r s _ <"$MK" 2>/dev/null && [ "$s" = "$1" ]; }
said() { grep -qF -- "$1" "$T/err"; }
asked() { grep -qE "^(gnome-extensions enable|gsettings set org.gnome.shell (enabled|disabled)-extensions)" "$FE/gnome.log"; }
untouched() { ! asked && ! in_list enabled-extensions && [ ! -e "$MK" ] && ! said "GNOME Shell extension"; }
said_before_start() { local e s; e=$(grep -n "enabled the GNOME Shell extension" "$T/err" | cut -d: -f1); s=$(grep -n "starting: " "$T/err" | cut -d: -f1); [ -n "$e" ] && [ -n "$s" ] && [ "$e" -lt "$s" ]; }
kept_off() { ! in_list enabled-extensions && in_list disabled-extensions && ! asked && ! said "enabled the GNOME Shell extension"; }
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
efresh; erun
check "deb, first start: the bridge starts" started
check "  ...the running shell enables the extension (gnome-extensions enable)" grep -qx "gnome-extensions enable $EXT_UUID" "$FE/gnome.log"
check "  ...enabled-extensions holds it" in_list enabled-extensions
check "  ...the marker says enabled" marker_is enabled
check "  ...one line says so: for whom, what for, that it runs now, how to turn it off" said "enabled the GNOME Shell extension $EXT_UUID ($SX) for $ME, $ROLE: GNOME runs it now. To turn it off: Extensions, or gnome-extensions disable $EXT_UUID (it then stays off"
check "  ...the marker says it was through the shell" bash -c 'read -r s _ d h <"$1" && [ "$s $h" = "enabled shell" ]' _ "$MK"
check "  ...before the bridge is started" said_before_start
: >"$FE/gnome.log"; erun
check "deb, the next start: the bridge starts, and GNOME is not even asked (the marker settles it)" bash -c '[ "$1" = yes ] && [ ! -s "$2" ]' _ "$(started && echo yes)" "$FE/gnome.log"
# the user turns it off (the Extensions app: the shell's DisableExtension)
FAKE_DIR=$FE PATH="$T/fakegnome:$SYS" gnome-extensions disable "$EXT_UUID"; : >"$FE/gnome.log"; erun
check "deb: turned off by the user, the next start keeps it off" kept_off
check "  ...and starts the bridge" started
for m in --display --realvnc; do
  printf '%s\n' "@as []" >"$FE/gsettings.d/disabled-extensions"; erun "$m"   # also when it is in neither list
  check "  ...in neither list: still kept off ($m run)" bash -c '[ "$1" = yes ]' _ "$(! in_list enabled-extensions && ! asked && marker_is enabled && echo yes)"
done
# a fresh user of the display service (xwlbridge.service) gets it too
efresh; erun --display
check "deb, --display run (xwlbridge.service): enabled on the first start too" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && marker_is enabled && echo yes)"
# extension=off: nothing at all; back on auto, the next start enables it
efresh; conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "extension=off"; erun
check "deb, extension=off: not enabled, no marker, GNOME not asked" bash -c '[ "$1" = yes ] && ! grep -qE "^(gnome-extensions|gsettings set)" "$2"' _ "$(started && untouched && echo yes)" "$FE/gnome.log"
check "  ...the bridge is told to leave it alone" grep -qx "ENV_WINDOWS_EXTENSION=off" <<<"$out"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"; erun
check "  ...back on auto: the next start enables it" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && marker_is enabled && echo yes)"
efresh; out=$(XWLBRIDGE_WINDOWS_EXTENSION=" OFF" FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "deb, the bridge's XWLBRIDGE_WINDOWS_EXTENSION=off in the service's environment: not enabled" bash -c '[ "$1" = yes ]' _ "$(started && untouched && echo yes)"
# GNOME Shell versions: the shell's own rule (a "shell-version" entry starts with the running major version)
for v in 48.2 51.0; do
  efresh; FAKE_SHELL_VERSION=$v erun
  check "deb, GNOME Shell $v (the extension is for 49 and 50): not enabled, no marker" bash -c '[ "$1" = yes ]' _ "$(started && untouched && echo yes)"
done
efresh; FAKE_SHELL_VERSION=49.4 erun
check "deb, GNOME Shell 49.4: enabled" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && echo yes)"
efresh; printf 'true\n' >"$FE/gsettings.d/disable-extension-version-validation"; FAKE_SHELL_VERSION=48.2 erun
check "deb, GNOME Shell 48.2 with disable-extension-version-validation (the shell loads it anyway): enabled" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && echo yes)"
# no GNOME Shell answering (a start outside the session): nothing yet; a start inside the session enables it
efresh; rm -f "$FE/shell_running"; erun
check "deb, no running GNOME Shell: not enabled, no marker" bash -c '[ "$1" = yes ]' _ "$(started && untouched && echo yes)"
: >"$FE/shell_running"; erun
check "  ...the next start in the session enables it" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && marker_is enabled && echo yes)"
# the shell has not seen it (the package was installed during this session): the settings, for the next login
efresh; rm -f "$FE/shell_knows_ext"; printf '%s\n' "['someone@else']" >"$FE/gsettings.d/enabled-extensions"; erun
check "deb, installed after this login: enabled in GNOME's settings for the next login" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && marker_is enabled && echo yes)"
check "  ...the user's other extensions kept, in order" test "$(cat "$FE/gsettings.d/enabled-extensions")" = "['someone@else', '$EXT_UUID']"
check "  ...the line says it runs from the next login" said "for $ME, $ROLE: GNOME runs it from the next login (log out and in once)."
check "  ...the marker says how" bash -c 'read -r s _ d h <"$1" && [ "$s $h" = "enabled settings" ]' _ "$MK"
# already enabled by the user: settled without a write; a later disable stays
efresh; printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/enabled-extensions"; erun
check "deb, already enabled: settled (marker found-enabled), nothing written, nothing said" bash -c '[ "$1" = yes ] && ! grep -q "^gnome-extensions enable\|^gsettings set" "$2"' _ "$(started && marker_is found-enabled && ! said "GNOME Shell extension" && echo yes)" "$FE/gnome.log"
FAKE_DIR=$FE PATH="$T/fakegnome:$SYS" gnome-extensions disable "$EXT_UUID"; : >"$FE/gnome.log"; erun
check "  ...then turned off: kept off" kept_off
# turned off before the first start (in disabled-extensions): kept off, said once
efresh; printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/disabled-extensions"; erun
check "deb, in disabled-extensions before the first start: kept off" kept_off
check "  ...said once, the marker records it" bash -c '[ "$1" = yes ]' _ "$(said "the GNOME Shell extension $EXT_UUID stays off for $ME: it was turned off" && marker_is found-disabled && echo yes)"
erun
check "  ...the next start says nothing" bash -c '[ "$1" = yes ]' _ "$(started && ! said "GNOME Shell extension" && echo yes)"
# install.sh's own copy in the user's directory: install.sh enables it and keeps a disable; run leaves it to it
efresh; mkdir -p "$HOME/.local/share/gnome-shell/extensions/$EXT_UUID"; cp "$SX/metadata.json" "$HOME/.local/share/gnome-shell/extensions/$EXT_UUID/"; erun
check "deb + install.sh's copy in ~/.local/share: run leaves it alone" bash -c '[ "$1" = yes ] && [ ! -s "$2" ]' _ "$(started && untouched && echo yes)" "$FE/gnome.log"
rm -rf "$HOME/.local/share/gnome-shell"
# no system-wide copy (install.sh without the package, or no extension at all): nothing
efresh; XDG_DATA_DIRS=$T/empty erun
check "no system-wide copy: run leaves GNOME alone" bash -c '[ "$1" = yes ] && [ ! -s "$2" ]' _ "$(started && untouched && echo yes)" "$FE/gnome.log"
# GNOME's settings not writable here (gsettings' memory backend) and the shell has not seen it: a warning, the
# bridge starts, no marker, and the next start tries again
efresh; rm -f "$FE/shell_knows_ext"; : >"$FE/gs_memory_backend"; erun
check "deb, settings not writable: a warning, the bridge starts" bash -c '[ "$1" = yes ]' _ "$(started && said "warning: could not enable the GNOME Shell extension $EXT_UUID for $ME" && said "gnome-extensions enable $EXT_UUID" && echo yes)"
check "  ...no marker (the next start tries again)" test ! -e "$MK"
: >"$FE/gnome.log"; erun; rm -f "$FE/gs_memory_backend"
check "  ...and it does" grep -qx "gnome-extensions enable $EXT_UUID" "$FE/gnome.log"
# the same with a shell that found the extension at login: its EnableExtension answers true although its settings
# did not keep the change (extensionSystem.js does not check set_strv), so the list is read back: a warning, no
# marker, nothing claimed, and the next start tries again
efresh; : >"$FE/gs_memory_backend"; erun
check "deb, the shell answers but GNOME's settings do not keep it: a warning, the bridge starts" bash -c '[ "$1" = yes ]' _ "$(started && grep -qx "gnome-extensions enable $EXT_UUID" "$FE/gnome.log" && said "warning: could not enable the GNOME Shell extension $EXT_UUID for $ME: GNOME's list of enabled extensions (org.gnome.shell enabled-extensions) could not be edited, or did not keep the change; the next start tries again" && echo yes)"
check "  ...not claimed as enabled, no marker" bash -c '[ "$1" = yes ]' _ "$(! said "enabled the GNOME Shell extension" && [ ! -e "$MK" ] && echo yes)"
: >"$FE/gnome.log"; erun; rm -f "$FE/gs_memory_backend"
check "  ...the next start tries again" grep -qx "gnome-extensions enable $EXT_UUID" "$FE/gnome.log"
# an administrator's dconf lock on enabled-extensions: neither the shell nor a list edit can change it. The warning
# names the lock (not the user), nothing is tried, no marker; once the lock is lifted, the next start enables it
efresh; echo enabled-extensions >"$FE/gs_locked"; erun
check "deb, enabled-extensions locked by the administrator: a warning that names the lock, the bridge starts" bash -c '[ "$1" = yes ]' _ "$(started && said "warning: the window extension $EXT_UUID is not enabled for $ME: an administrator locked GNOME's list of enabled extensions (gsettings writable org.gnome.shell enabled-extensions: false)" && echo yes)"
check "  ...nothing tried, nothing claimed, no marker" bash -c '[ "$1" = yes ]' _ "$(! asked && ! said "enabled the GNOME Shell extension" && [ ! -e "$MK" ] && echo yes)"
rm -f "$FE/gs_locked"; : >"$FE/gnome.log"; erun
check "  ...the lock lifted: the next start enables it, GNOME runs it now" bash -c '[ "$1" = yes ]' _ "$(in_list enabled-extensions && marker_is enabled && said "$ROLE: GNOME runs it now." && echo yes)"
# the shell's write reaches GNOME's settings a moment after its answer (dconf): read back until it is there
efresh; : >"$FE/ext_write_delay"; erun; sleep 0.5; rm -f "$FE/ext_write_delay"
check "deb, the shell's write lands 0.3 s after its answer: enabled through the shell, no list edit of its own" bash -c '[ "$1" = yes ]' _ "$(in_list enabled-extensions && said "$ROLE: GNOME runs it now." && ! grep -q "^gsettings set" "$FE/gnome.log" && echo yes)"
check "  ...the marker says through the shell" bash -c 'read -r s _ d h <"$1" && [ "$s $h" = "enabled shell" ]' _ "$MK"
# the shell answers but its edit is not in the settings gsettings reaches (its own backend, or its view of a lock
# lifted since): the list edit does it, and the line does not claim that this session runs it
efresh; : >"$FE/shell_own_settings"; erun; rm -f "$FE/shell_own_settings"
check "deb, the shell's edit not seen, the list edit kept: enabled, no claim that it runs now" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && said "$ROLE: GNOME runs it now if this session's shell took the change, else from the next login (log out and in once)." && echo yes)"
check "  ...the marker says through the settings" bash -c 'read -r s _ d h <"$1" && [ "$s $h" = "enabled settings" ]' _ "$MK"
# a first start that died holding the marker ("enabling": SIGKILL at a stop timeout, a crash): a young one is a
# start in progress, left to it; two minutes on it settles nothing and GNOME's lists say what happened
efresh; mkdir -p "${MK%/*}"; echo "enabling 2026-10-01T10:00:00Z" >"$MK"; erun
check "deb, an 'enabling' marker just taken (a start in progress): left to it, GNOME not asked" bash -c '[ "$1" = yes ]' _ "$(started && ! asked && marker_is enabling && echo yes)"
touch -d '3 minutes ago' "$MK"; erun
check "deb, an 'enabling' marker three minutes old (that start died): the next start enables it" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && marker_is enabled && said "$ROLE: GNOME runs it now." && echo yes)"
efresh; mkdir -p "${MK%/*}"; echo "enabling 2026-10-01T10:00:00Z" >"$MK"; touch -d '3 minutes ago' "$MK"
printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/enabled-extensions"; erun
check "  ...one whose enable had happened: found enabled, nothing said or written" bash -c '[ "$1" = yes ]' _ "$(started && marker_is found-enabled && ! asked && ! said "GNOME Shell extension" && echo yes)"
efresh; mkdir -p "${MK%/*}"; : >"$MK"; touch -d '3 minutes ago' "$MK"
printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/disabled-extensions"; erun
check "  ...an empty one, the user turned it off since: kept off, and settled as found off" bash -c '[ "$1" = yes ]' _ "$(kept_off && marker_is found-disabled && echo yes)"
# a stop or restart (TERM) while the first start is enabling it: the marker goes back, and the start dies of the
# signal (as without the trap); the next start enables it
efresh; : >"$FE/ext_hang"; held=no
( FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" exec "$C" run >"$T/out_term" 2>"$T/err" ) & cp=$!
for _ in $(seq 50); do grep -q "^gnome-extensions enable" "$FE/gnome.log" && break; sleep 0.1; done
marker_is enabling && held=yes
kill -TERM $cp; wait $cp; rc=$?; rm -f "$FE/ext_hang"
check "deb, TERM while the first start enables it: the start dies of TERM, the bridge is not started" bash -c '[ "$1" = 143 ] && ! grep -q "^ARG=" "$2"' _ "$rc" "$T/out_term"
check "  ...the marker it held is given back" bash -c '[ "$1" = yes ] && [ ! -e "$2" ]' _ "$held" "$MK"
erun
check "  ...the next start enables it" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && marker_is enabled && echo yes)"
# the same for a HUP (the session's hangup at a logout); INT can't be sent this way: a background job ignores it
efresh; : >"$FE/ext_hang"; held=no
( FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" exec "$C" run >"$T/out_term" 2>"$T/err" ) & cp=$!
for _ in $(seq 50); do grep -q "^gnome-extensions enable" "$FE/gnome.log" && break; sleep 0.1; done
marker_is enabling && held=yes
kill -HUP $cp; wait $cp; rc=$?; rm -f "$FE/ext_hang"
check "deb, HUP while the first start enables it: the start dies of HUP, the marker is given back" bash -c '[ "$1" = 129 ] && [ "$2" = yes ] && [ ! -e "$3" ] && ! grep -q "^ARG=" "$4"' _ "$rc" "$held" "$MK" "$T/out_term"
# two starts at once (both services enabled; \`writable\` holds each until both are in it, so both pass the marker
# test first): the exclusive marker lets one enable it, with one line
efresh; : >"$FE/gs_slow"
( FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" exec "$C" run >/dev/null 2>"$T/err1" ) & p1=$!
( FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" exec "$C" --display run >/dev/null 2>"$T/err2" ) & p2=$!
wait $p1 $p2; rm -f "$FE"/gs_slow*
check "deb, two starts at once: both asked GNOME's settings, one enable, one line" bash -c '[ "$1" = 2 ] && [ "$2" = 1 ] && [ "$3" = 1 ]' _ \
  "$(grep -c "^gsettings writable org.gnome.shell enabled-extensions" "$FE/gnome.log")" "$(grep -c "^gnome-extensions enable" "$FE/gnome.log")" "$(cat "$T/err1" "$T/err2" | grep -c "enabled the GNOME Shell extension")"
# GNOME Shell's own search path, $XDG_DATA_DIRS: the first directory with a metadata.json wins; an empty entry, a
# trailing slash and a directory without one are skipped
efresh; mkdir -p "$T/xdg1/gnome-shell/extensions/$EXT_UUID" "$T/xdg2/gnome-shell/extensions/$EXT_UUID"
cp "$SX/metadata.json" "$T/xdg2/gnome-shell/extensions/$EXT_UUID/"
xrun() { out=$(XDG_DATA_DIRS="$1" FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?; }
xrun "$T/xdg1::$T/xdg2/:$T/xdg3"
check "deb, the copy on \$XDG_DATA_DIRS: enabled, the line names the directory GNOME loads" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && said "enabled the GNOME Shell extension $EXT_UUID ($T/xdg2/gnome-shell/extensions/$EXT_UUID) for $ME" && echo yes)"
efresh; xrun "$T/xdg1:$T/xdg3/"
check "  ...no directory on it with a metadata.json: nothing" bash -c '[ "$1" = yes ]' _ "$(started && untouched && echo yes)"
# GNOME Shell gets the user manager's environment, so the search path is the session's (systemctl --user
# show-environment), as the doctor's is, and not whatever the starting process has: a fake user manager whose
# environment is $FAKE_MANAGER
mkdir -p "$T/fakemgr"
cat >"$T/fakemgr/systemctl" <<'EOS'
#!/bin/bash
case "$*" in "--user show-environment") cat "${FAKE_MANAGER:?}" 2>/dev/null;; *) exit 1;; esac
EOS
chmod 755 "$T/fakemgr/systemctl"
mrun() { out=$(FAKE_MANAGER=$T/manager_env XDG_DATA_DIRS="$1" FAKE_DIR=$FE PATH="$T/fakemgr:$T/fakegnome:$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?; }
efresh; printf 'XDG_DATA_DIRS=%s\n' "$T/xdg2" >"$T/manager_env"; mrun "$T/xdg1"
check "deb, the copy on the session's XDG_DATA_DIRS (not run's own): enabled, the line names it" bash -c '[ "$1" = yes ]' _ "$(started && in_list enabled-extensions && said "enabled the GNOME Shell extension $EXT_UUID ($T/xdg2/gnome-shell/extensions/$EXT_UUID) for $ME" && echo yes)"
efresh; printf 'XDG_DATA_DIRS=%s\n' "$T/xdg1" >"$T/manager_env"; mrun "$T/xdg2"
check "  ...a copy only on run's own XDG_DATA_DIRS, where GNOME Shell does not look: nothing" bash -c '[ "$1" = yes ]' _ "$(started && untouched && echo yes)"
# install.sh's copy in the session's XDG_DATA_HOME is the one GNOME Shell loads (the user's first): left to install.sh
efresh; mkdir -p "$T/mdata/gnome-shell/extensions/$EXT_UUID"; cp "$SX/metadata.json" "$T/mdata/gnome-shell/extensions/$EXT_UUID/"
printf 'XDG_DATA_HOME=%s\nXDG_DATA_DIRS=%s\n' "$T/mdata" "$T/xdg2" >"$T/manager_env"; mrun "$T/xdg2"
check "deb + install.sh's copy in the session's XDG_DATA_HOME: run leaves it to install.sh" bash -c '[ "$1" = yes ]' _ "$(started && untouched && echo yes)"
if command -v python3 >/dev/null; then
  # the doctor looks there too, and judges a system-wide copy found there as the package's (the service enables it)
  mdoc() { FAKE_MANAGER=$T/manager_env XDG_DATA_DIRS=$T/xdg1 FAKE_DIR=$FE PATH="$T/fakemgr:$T/fakegnome:$T/empty:$SYS" "$C" doctor --json 2>/dev/null | python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="gnome.windows_extension"]; print(c[0]["status"] + " " + c[0]["summary"] + " | " + c[0]["detail"].replace("\n", " / ") if c else "missing")'; }
  efresh; printf 'XDG_DATA_DIRS=%s\n' "$T/xdg2" >"$T/manager_env"; d=$(mdoc)
  check "doctor, deb on the session's XDG_DATA_DIRS: warn, the service enables it at its next start" grep -qF "warn window extension $EXT_UUID $EXT_V is installed ($T/xdg2/gnome-shell/extensions/$EXT_UUID) but not enabled | The service enables it for $ME at its next start" <<<"$d"
  printf 'XDG_DATA_HOME=%s\nXDG_DATA_DIRS=%s\n' "$T/mdata" "$T/xdg2" >"$T/manager_env"; d=$(mdoc)
  check "  ...install.sh's copy in the session's XDG_DATA_HOME first, as GNOME Shell loads it" grep -qF "warn window extension $EXT_UUID $EXT_V is installed ($T/mdata/gnome-shell/extensions/$EXT_UUID) but not enabled | gnome-extensions enable $EXT_UUID" <<<"$d"
fi
rm -rf "$T/xdg1" "$T/xdg2" "$T/mdata" "$T/manager_env"
# no gsettings at all: cannot tell whether the user enabled it: a warning, nothing changed
efresh; mkdir -p "$T/fakegnome_nogs"; cp "$T/fakegnome/busctl" "$T/fakegnome/gnome-extensions" "$T/fakegnome/gnome-shell" "$T/fakegnome_nogs/"
out=$(FAKE_DIR=$FE PATH="$T/fakegnome_nogs:$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "deb, no gsettings: a warning, nothing enabled, the bridge starts" bash -c '[ "$1" = yes ]' _ "$(started && ! asked && [ ! -e "$MK" ] && said "warning: cannot read GNOME's extension settings" && echo yes)"
# the marker cannot be written (an unusable XDG_STATE_HOME): not enabled, since a later disable could not be kept
efresh; : >"$T/statefile"; out=$(XDG_STATE_HOME=$T/statefile FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" "$C" run 2>"$T/err"); rc=$?
check "deb, the marker cannot be written: a warning, not enabled, the bridge starts" bash -c '[ "$1" = yes ]' _ "$(started && ! asked && ! in_list enabled-extensions && said "warning: cannot write $T/statefile/xwlbridge/extension-enabled" && echo yes)"
# GNOME has turned off all user extensions: enabled, and said that it runs once they are back on
efresh; printf 'true\n' >"$FE/gsettings.d/disable-user-extensions"; erun
check "deb, disable-user-extensions true: enabled, and said that GNOME turned them all off" bash -c '[ "$1" = yes ]' _ "$(in_list enabled-extensions && said "GNOME has turned off all user extensions, so it runs once they are back on" && echo yes)"
# a shell that does not answer: each call is bounded, the bridge starts
efresh; : >"$FE/ext_hang"; t0=$(date +%s); erun; t1=$(date +%s); rm -f "$FE/ext_hang"
check "deb, gnome-extensions hangs: the bridge starts within the 5 s bound (enabled through the settings)" bash -c '[ "$1" = yes ] && [ $(($3 - $2)) -lt 9 ]' _ "$(started && in_list enabled-extensions && echo yes)" "$t0" "$t1"
check "  ...the line does not claim when GNOME runs it" said "GNOME runs it now if it found it at login, else from the next login (log out and in once)."
# a configuration error never reaches GNOME
efresh; conf "engine=nope"; erun
check "a configuration error (exit 78): GNOME untouched" bash -c '[ "$1" = 78 ] && [ ! -s "$2" ] && [ ! -e "$3" ]' _ "$rc" "$FE/gnome.log" "$MK"
conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
# the doctor on the system-wide copy: before the first start, after it, and after the user turned it off
if command -v python3 >/dev/null; then
  edoc() { FAKE_DIR=$FE PATH="$T/fakegnome:$T/empty:$SYS" "$C" doctor --json 2>/dev/null | python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="gnome.windows_extension"]; print(c[0]["status"] + " " + c[0]["summary"] + " | " + c[0]["detail"].replace("\n", " / ") if c else "missing")'; }
  efresh; d=$(edoc)
  check "doctor, deb before the first start: warn, the service enables it at its next start" grep -q "^warn window extension $EXT_UUID $EXT_V is installed ($SX) but not enabled | The service enables it for $ME at its next start" <<<"$d"
  erun; : >"$FE/ext_active"; d=$(edoc)
  check "doctor, deb after the first start: ok, active, the system-wide copy" grep -q "^ok window extension $EXT_UUID $EXT_V is active (API v1) ($SX)" <<<"$d"
  rm -f "$FE/ext_active"; FAKE_DIR=$FE PATH="$T/fakegnome:$SYS" gnome-extensions disable "$EXT_UUID"; d=$(edoc)
  check "doctor, deb turned off by the user: info, kept off, how to turn it on" grep -q "^info window extension $EXT_UUID $EXT_V is installed ($SX) and turned off for $ME, which the service keeps (turned off after it was enabled on .* | .*To turn it on: the Extensions app, or gnome-extensions enable $EXT_UUID" <<<"$d"
  efresh; conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "extension=off"; d=$(edoc)
  check "doctor, deb with extension=off: info, how to use it (the next start enables it)" grep -q "^info .*turned off (extension=off); still installed in $SX | .*xwlbridge-ctl config set extension auto, then xwlbridge-ctl restart: the service's next start enables it" <<<"$d"
  d=$(FAKE_SHELL_VERSION=46.0 edoc)
  check "doctor, deb with extension=off on GNOME Shell 46.0: no promise, it is not for this shell" grep -q "^info .*turned off (extension=off); still installed in $SX | .* It is for GNOME Shell 49, 50; GNOME Shell 46.0 does not load it, so the service leaves it off." <<<"$d"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
  # a GNOME Shell the extension is not for (Ubuntu 24.04's 46): the service leaves it off, and the doctor says so
  efresh; d=$(FAKE_SHELL_VERSION=46.0 edoc)
  check "doctor, deb on GNOME Shell 46.0: info, not for this shell, no promise of an enable" grep -q "^info window extension $EXT_UUID $EXT_V is installed ($SX) and is for GNOME Shell 49, 50; GNOME Shell 46.0 does not load it, so the service leaves it off | " <<<"$d"
  FAKE_SHELL_VERSION=46.0 erun; d=$(FAKE_SHELL_VERSION=46.0 edoc)
  check "  ...and a start leaves it so" bash -c '[ "$1" = yes ] && grep -q "^info .*GNOME Shell 46.0 does not load it, so the service leaves it off" <<<"$2"' _ "$(started && untouched && echo yes)" "$d"
  printf 'true\n' >"$FE/gsettings.d/disable-extension-version-validation"; d=$(FAKE_SHELL_VERSION=46.0 edoc)
  check "  ...with disable-extension-version-validation (GNOME loads it anyway): warn, the service enables it" grep -q "^warn window extension $EXT_UUID $EXT_V is installed ($SX) but not enabled | The service enables it for $ME at its next start" <<<"$d"
  # an administrator's lock: the doctor names the lock, not the user
  efresh; echo enabled-extensions >"$FE/gs_locked"; erun; d=$(edoc); rm -f "$FE/gs_locked"
  check "doctor, deb with enabled-extensions locked: warn, the lock, who can lift it" grep -q "^warn window extension $EXT_UUID $EXT_V is installed ($SX) but not enabled, and can't be: an administrator locked GNOME's list of enabled extensions (gsettings writable org.gnome.shell enabled-extensions: false) | Only the administrator can enable it for $ME now" <<<"$d"
  # a first enable that died holding the marker, and one in progress
  efresh; mkdir -p "${MK%/*}"; echo "enabling 2026-10-01T10:00:00Z" >"$MK"; touch -d '3 minutes ago' "$MK"; d=$(edoc)
  check "doctor, deb after an interrupted first enable: warn, interrupted (not the user's choice), the next start enables it" grep -q "^warn window extension $EXT_UUID $EXT_V is installed ($SX) but not enabled: the service's first enable on 2026-10-01T10:00:00Z was interrupted | The service enables it for $ME at its next start" <<<"$d"
  touch "$MK"; d=$(edoc)
  check "doctor, deb while a start is enabling it: info" grep -q "^info window extension $EXT_UUID $EXT_V is installed ($SX): the service is enabling it for $ME (since 2026-10-01T10:00:00Z)" <<<"$d"
  # turned off before the first start (in disabled-extensions, no marker yet): the next start keeps it off, so the
  # doctor promises no enable
  KEPT_PRE="and turned off for $ME, which the service keeps (it is in GNOME's list of disabled extensions, so the service's first start leaves it off)"
  efresh; printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/disabled-extensions"; d=$(edoc)
  check "doctor, deb turned off before the first start: info, kept off, how to turn it on (no promise of an enable)" grep -q "^info window extension $EXT_UUID $EXT_V is installed ($SX) $KEPT_PRE | .*To turn it on: the Extensions app, or gnome-extensions enable $EXT_UUID" <<<"$d"
  erun; d2=$(edoc)
  check "  ...and the start does keep it off; the doctor then says so too" bash -c '[ "$1" = yes ] && grep -q "^info .* and turned off for .*, which the service keeps (it was off when the service first ran" <<<"$2"' _ "$(kept_off && echo yes)" "$d2"
  # an interrupted first enable, and the user turned it off since: kept off as well
  efresh; mkdir -p "${MK%/*}"; echo "enabling 2026-10-01T10:00:00Z" >"$MK"; touch -d '3 minutes ago' "$MK"
  printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/disabled-extensions"; d=$(edoc)
  check "doctor, deb after an interrupted first enable, turned off since: info, kept off" grep -q "^info window extension $EXT_UUID $EXT_V is installed ($SX) $KEPT_PRE" <<<"$d"
  erun
  check "  ...and the start keeps it off" kept_off
  # extension=off and turned off before: the way back is auto plus turning it on, not a restart
  efresh; printf '%s\n' "['$EXT_UUID']" >"$FE/gsettings.d/disabled-extensions"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "extension=off"; d=$(edoc)
  check "doctor, deb with extension=off, turned off before: info, auto and then turning it on" grep -q "^info .*turned off (extension=off); still installed in $SX | .*To use it: xwlbridge-ctl config set extension auto, then turn it on: gnome-extensions enable $EXT_UUID" <<<"$d"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
fi
rm -rf "$FE" "$HOME/.local/state" "$T/xdgdata/gnome-shell"

# ---- capture=monitor: the bridge refuses RecordMonitor before mutter 51 (mutter#2718) and records with RecordArea;
# the doctor says so (warn, not fail), and run still passes -recordmonitor (the bridge decides). Whether the bridge
# gets XWLBRIDGE_RECORDMONITOR=force is read where the service gets its environment, never from the doctor's own: a
# fake mutter --version, and a fake user manager with its state in $FAKE_SVC (manager: show-environment; environment,
# envfiles, unset: the unit's Environment=, EnvironmentFiles, UnsetEnvironment; mainpid: its main process, 0 = not
# running)
if command -v python3 >/dev/null; then
  mkdir -p "$T/fakemutter"
  printf '#!/bin/sh\necho "mutter ${FAKE_MUTTER_VERSION:-50.1}"\n' >"$T/fakemutter/mutter"
  cat >"$T/fakemutter/systemctl" <<'EOS'
#!/bin/bash
s=${FAKE_SVC:?}
case "$*" in
  "--user show-environment") cat "$s/manager" 2>/dev/null;;
  "--user show -p MainPID --value "*) cat "$s/mainpid" 2>/dev/null || echo 0;;
  "--user show -p Environment --value "*) cat "$s/environment" 2>/dev/null || echo;;
  "--user show -p EnvironmentFiles --value "*) cat "$s/envfiles" 2>/dev/null;;
  "--user show -p UnsetEnvironment --value "*) cat "$s/unset" 2>/dev/null || echo;;
  *) exit 1;;
esac
EOS
  chmod 755 "$T/fakemutter"/*
  SVC=$T/svc
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5" "capture=monitor"
  # cdoc MUTTER_VERSION [FILE CONTENT]...: the doctor's session.capture check ("status summary // detail"), with
  # these $FAKE_SVC files (and nothing else) for the user manager
  cdoc() {
    local v=$1; shift; rm -rf "$SVC"; mkdir -p "$SVC"
    while [ $# -ge 2 ]; do printf '%s\n' "$2" >"$SVC/$1"; shift 2; done
    FAKE_SVC=$SVC FAKE_MUTTER_VERSION=$v PATH="$T/fakemutter:$T/empty:$SYS" "$C" doctor --json 2>/dev/null | python3 -c 'import json,sys; c=[c for c in json.load(sys.stdin)["checks"] if c["id"]=="session.capture"]; print(c[0]["status"] + " " + c[0]["summary"] + " // " + c[0]["detail"].replace("\n", " ") if c else "missing")'
  }
  AREA="^warn capture=monitor on mutter 50.1: the bridge records with RecordArea instead (mutter#2718"
  FORCED="^warn capture=monitor on mutter 50.1 with XWLBRIDGE_RECORDMONITOR=force: the bridge records with RecordMonitor"
  out=$(cdoc 50.1)
  check "doctor: capture=monitor on mutter 50.1 -> warn, RecordArea instead" grep -q "$AREA" <<<"$out"
  out=$(cdoc 51.0)
  check "doctor: capture=monitor on mutter 51.0 -> ok" grep -q "^ok capture=monitor (RecordMonitor) on mutter 51.0" <<<"$out"
  out=$(cdoc 50.1 manager "XWLBRIDGE_RECORDMONITOR=force")
  check "doctor: XWLBRIDGE_RECORDMONITOR=force in the user manager's environment -> warn, RecordMonitor used" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from the user manager'"'"'s environment" <<<"$2"' _ "$FORCED" "$out"
  out=$(cdoc 50.1 environment "XWLBRIDGE_RECORDMONITOR=force")
  check "  ...in the unit's Environment=" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from xwlbridge-realvnc.service'"'"'s Environment=" <<<"$2"' _ "$FORCED" "$out"
  printf '# a drop-in'"'"'s EnvironmentFile=\nOTHER=1\nXWLBRIDGE_RECORDMONITOR= " FORCE"\n' >"$T/svc.env"
  out=$(cdoc 50.1 envfiles "$T/svc.env (ignore_errors=no)")
  check "  ...in an EnvironmentFile= (quoted, any case)" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from $3 (xwlbridge-realvnc.service'"'"'s EnvironmentFile=)" <<<"$2"' _ "$FORCED" "$out" "$T/svc.env"
  # an EnvironmentFile= that does not assign it leaves what came before (systemd only adds the file's assignments)
  printf 'OTHER=1\n' >"$T/other.env"
  out=$(cdoc 50.1 environment "XWLBRIDGE_RECORDMONITOR=force" envfiles "$T/other.env (ignore_errors=no)")
  check "  ...Environment= force, an EnvironmentFile= without it -> still RecordMonitor" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from xwlbridge-realvnc.service'"'"'s Environment=" <<<"$2"' _ "$FORCED" "$out"
  out=$(cdoc 50.1 manager "XWLBRIDGE_RECORDMONITOR=force" envfiles "$T/other.env (ignore_errors=yes)")
  check "  ...the manager's force, an EnvironmentFile= without it -> still RecordMonitor" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from the user manager'"'"'s environment" <<<"$2"' _ "$FORCED" "$out"
  out=$(cdoc 50.1 envfiles "$T/svc.env (ignore_errors=no)"$'\n'"$T/other.env (ignore_errors=no)")
  check "  ...two EnvironmentFile=s, force then one without it -> still RecordMonitor, from the first" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from $3 (xwlbridge-realvnc.service'"'"'s EnvironmentFile=)" <<<"$2"' _ "$FORCED" "$out" "$T/svc.env"
  printf 'XWLBRIDGE_RECORDMONITOR=1\nOTHER=1\nXWLBRIDGE_RECORDMONITOR=force\n' >"$T/last.env"
  out=$(cdoc 50.1 envfiles "$T/last.env (ignore_errors=no)")
  check "  ...a file's last assignment wins (1, then force -> RecordMonitor)" bash -c 'grep -q "$1" <<<"$2" && grep -qF "XWLBRIDGE_RECORDMONITOR=force comes from $3 (" <<<"$2"' _ "$FORCED" "$out" "$T/last.env"
  out=$(cdoc 50.1 environment "XWLBRIDGE_RECORDMONITOR=1")
  check "  ...a value other than force forces nothing" grep -q "$AREA" <<<"$out"
  out=$(cdoc 50.1 manager "XWLBRIDGE_RECORDMONITOR=force" environment "A=1 XWLBRIDGE_RECORDMONITOR= B=2")
  check "  ...an empty Environment= assignment clears the manager's" grep -q "$AREA" <<<"$out"
  out=$(cdoc 50.1 manager "XWLBRIDGE_RECORDMONITOR=force" unset "XWLBRIDGE_RECORDMONITOR")
  check "  ...UnsetEnvironment= removes it" grep -q "$AREA" <<<"$out"
  out=$( (export XWLBRIDGE_RECORDMONITOR=force; cdoc 50.1) )
  check "  ...the doctor's own environment is not the service's (forces nothing)" grep -q "$AREA" <<<"$out"
  # the running service: its main process's environment is the fact, whatever the unit says now
  env XWLBRIDGE_RECORDMONITOR=force sleep 30 & RUNNING=$!
  out=$(cdoc 50.1 mainpid "$RUNNING")
  check "  ...the running service's environment has it -> RecordMonitor" bash -c 'grep -q "$1" <<<"$2" && grep -qF "comes from the running service'"'"'s environment (pid $3)" <<<"$2"' _ "$FORCED" "$out" "$RUNNING"
  kill $RUNNING 2>/dev/null; wait $RUNNING 2>/dev/null
  env -u XWLBRIDGE_RECORDMONITOR sleep 30 & RUNNING=$!
  out=$(cdoc 50.1 mainpid "$RUNNING" manager "XWLBRIDGE_RECORDMONITOR=force")
  check "  ...the running service's environment has none (set since it started) -> RecordArea" grep -q "$AREA" <<<"$out"
  kill $RUNNING 2>/dev/null; wait $RUNNING 2>/dev/null
  out=$(PATH="$T/fakemutter:$T/empty:$SYS" FAKE_SVC=$SVC "$C" run 2>/dev/null)
  check "capture=monitor: run still gives the bridge -recordmonitor" grep -qx -- "ARG=-recordmonitor" <<<"$out"
  conf "engine=builtin" "server=$T/rvnc/vncserver-x11" "uidisplay=:5"
  out=$(cdoc 50.1)
  check "capture=area: no capture check" test "$out" = missing
fi

# ---- migrate: an xwlrvnc install (unit enabled and running, settings) is taken over
mkdir -p "$T/fakemig"
cat >"$T/fakemig/systemctl" <<'EOS'
#!/bin/bash
# fake `systemctl --user` with state files in $FAKE_DIR/st/<unit>.{load,enabled,active}
log=$FAKE_DIR/mig.log; echo "$*" >>"$log"; st=$FAKE_DIR/st; mkdir -p "$st"
get() { cat "$st/$1.$2" 2>/dev/null || echo "$3"; }
all="$*"; u=${all##* }
case "$all" in
  "--user show-environment") echo "WAYLAND_DISPLAY=wayland-0";;
  "--user show -p LoadState --value "*) get "$u" load not-found;;
  "--user is-enabled "*) v=$(get "$u" enabled disabled); echo "$v"; [ "$v" = enabled ];;
  "--user is-active graphical-session.target") echo inactive; exit 3;;
  "--user is-active "*) v=$(get "$u" active inactive); echo "$v"; [ "$v" = active ];;
  "--user disable --now "*) echo disabled >"$st/$u.enabled"; echo inactive >"$st/$u.active";;
  "--user enable "*) echo enabled >"$st/$u.enabled";;
  "--user daemon-reload") [ -f "$HOME/.config/systemd/user/xwlbridge-realvnc.service" ] && echo loaded >"$st/xwlbridge-realvnc.service.load";;
  *) ;;
esac
exit 0
EOS
chmod 755 "$T/fakemig/systemctl"
cp "$T/fakegnome"/* "$T/fakemig/"
H11=$T/home11; mkdir -p "$H11/.config/xwlrvnc" "$H11/.config/systemd/user"
printf '%s\n' '# xwlrvnc settings' 'engine=xvnc' 'rfb_port=5910' 'bridge=/opt/old/bin/xwlrvnc' 'bridge_args=-fps 30' >"$H11/.config/xwlrvnc/xwlrvnc.conf"
: >"$H11/.config/systemd/user/xwlrvnc.service"
mig() { HOME=$1 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$2 PATH="$T/fakemig:$T/empty:$SYS" "$C" migrate "${@:3}"; }
F11=$T/f11; mkdir -p "$F11/st"; echo loaded >"$F11/st/xwlrvnc.service.load"; echo enabled >"$F11/st/xwlrvnc.service.enabled"; echo active >"$F11/st/xwlrvnc.service.active"
out=$(mig "$H11" "$F11" --dry-run 2>&1); rc=$?
check "migrate --dry-run changes nothing" bash -c '[ $1 -eq 0 ] && [ ! -e "$2/.config/xwlbridge" ] && ! grep -qE -- "--user (disable|enable) " "$3/mig.log" && grep -q "would run: systemctl --user disable --now xwlrvnc.service" <<<"$4"' _ $rc "$H11" "$F11" "$out"
cp "$HERE/../xwlbridge-realvnc.service.in" "$T/pkg/bin/"   # the source-tree layout: the template beside the script
out=$(mig "$H11" "$F11" --no-start 2>&1); rc=$?
check "migrate rc 0" test $rc -eq 0
check "  ...stopped and disabled xwlrvnc.service" grep -qx -- "--user disable --now xwlrvnc.service" "$F11/mig.log"
check "  ...settings copied, the old binary path back to auto" bash -c 'f=$1/.config/xwlbridge/xwlbridge.conf; grep -qx engine=xvnc "$f" && grep -qx rfb_port=5910 "$f" && grep -qx bridge=auto "$f" && grep -qx "bridge_args=-fps 30" "$f" && [ "$(stat -c %a "$f")" = 600 ]' _ "$H11"
check "  ...installed and enabled xwlbridge-realvnc.service" bash -c 'grep -qx -- "--user enable xwlbridge-realvnc.service" "$1/mig.log" && grep -q "xwlbridge-ctl run" "$2/.config/systemd/user/xwlbridge-realvnc.service"' _ "$F11" "$H11"
check "  ...the old settings file is kept" test -f "$H11/.config/xwlrvnc/xwlrvnc.conf"
check "  ...the migrated settings are valid" bash -c 'HOME=$1 XDG_CONFIG_HOME= PATH="$2" "$3" config show >/dev/null 2>&1' _ "$H11" "$T/empty:$SYS" "$C"
out=$(mig "$H11" "$F11" --no-start 2>&1); rc=$?
check "migrate again: keeps the new settings, rc 0" bash -c '[ $1 -eq 0 ] && grep -q "keeping .*xwlbridge.conf (exists)" <<<"$2"' _ $rc "$out"
H12=$T/home12; mkdir -p "$H12"; F12=$T/f12; mkdir -p "$F12/st"
out=$(mig "$H12" "$F12" 2>&1); rc=$?
check "migrate with no xwlrvnc install: nothing to do, rc 0" bash -c '[ $1 -eq 0 ] && grep -q "nothing to migrate" <<<"$2"' _ $rc "$out"
# install.sh over an xwlrvnc install takes it over once
H13=$T/home13; mkdir -p "$H13/.config/xwlrvnc" "$H13/.config/systemd/user"; F13=$T/f13; mkdir -p "$F13/st"
printf '%s\n' 'engine=builtin' 'rfb_port=realvnc' >"$H13/.config/xwlrvnc/xwlrvnc.conf"; : >"$H13/.config/systemd/user/xwlrvnc.service"
echo loaded >"$F13/st/xwlrvnc.service.load"; echo enabled >"$F13/st/xwlrvnc.service.enabled"
out=$(HOME=$H13 XDG_CONFIG_HOME= XDG_DATA_HOME= FAKE_DIR=$F13 PATH="$T/fakemig:$T/empty:$SYS" bash "$T/pkg/bin/install.sh" --bin "$T/pkg/bin/xwlbridge" --no-start 2>&1); rc=$?
check "install.sh over xwlrvnc: migrated (settings kept, old unit disabled, realvnc unit enabled)" bash -c '[ $1 -eq 0 ] && grep -qx rfb_port=realvnc "$2/.config/xwlbridge/xwlbridge.conf" && grep -qx -- "--user disable --now xwlrvnc.service" "$3/mig.log" && grep -qx -- "--user enable xwlbridge-realvnc.service" "$3/mig.log"' _ $rc "$H13" "$F13"

# ---- no --display/--realvnc: doctor, status, logs, start/stop/restart and show follow the enabled service
F14=$T/f14; mkdir -p "$F14/st"; echo enabled >"$F14/st/xwlbridge.service.enabled"
conf "engine=builtin" "display=20" "server=/nonexistent/vncserver-x11"
follow() { FAKE_DIR=$1 PATH="$T/fakemig:$T/empty:$SYS" "$C" "${@:2}"; }
: >"$F14/mig.log"; follow "$F14" status >/dev/null 2>&1
check "only xwlbridge.service enabled: status -> xwlbridge.service" grep -qx -- "--user --no-pager status xwlbridge.service" "$F14/mig.log"
: >"$F14/mig.log"; follow "$F14" restart >/dev/null 2>&1
check "  ...restart -> xwlbridge.service" grep -qx -- "--user restart xwlbridge.service" "$F14/mig.log"
: >"$F14/mig.log"; follow "$F14" enable >/dev/null 2>&1
check "  ...enable is not followed (xwlbridge-realvnc.service)" grep -qx -- "--user enable xwlbridge-realvnc.service" "$F14/mig.log"
rm -f "$F14/st/xwlbridge-realvnc.service.enabled"   # the fake enabled it
: >"$F14/mig.log"; follow "$F14" --realvnc status >/dev/null 2>&1
check "  ...--realvnc status -> xwlbridge-realvnc.service" grep -qx -- "--user --no-pager status xwlbridge-realvnc.service" "$F14/mig.log"
if command -v python3 >/dev/null; then
  follow "$F14" doctor --json >"$T/doctor_follow.json" 2>/dev/null
  check "  ...doctor checks the display service (no RealVNC checks)" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); ids=[c["id"] for c in d["checks"]]; assert not [i for i in ids if i.startswith("realvnc.") or i=="gnome.appindicator"], ids; assert any(c["id"]=="bridge.config" and "display=20" in c["summary"] for c in d["checks"])' "$T/doctor_follow.json"
  out=$(follow "$F14" doctor 2>/dev/null)
  check "  ...doctor says which service it checks" grep -q "checking xwlbridge.service, the enabled service" <<<"$out"
  follow "$F14" --realvnc doctor --json >"$T/doctor_rv.json" 2>/dev/null
  check "  ...--realvnc doctor runs the RealVNC checks" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert [c for c in d["checks"] if c["id"].startswith("realvnc.")]' "$T/doctor_rv.json"
  echo enabled >"$F14/st/xwlbridge-realvnc.service.enabled"
  follow "$F14" doctor --json >"$T/doctor_both.json" 2>/dev/null
  check "both services enabled: doctor checks xwlbridge-realvnc.service" python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert [c for c in d["checks"] if c["id"].startswith("realvnc.")]' "$T/doctor_both.json"
fi

# ---- nothing outside the test directory was changed: what the scripts tried there is what uninstall.sh removes
# in /tmp (the bridge's runtime directory /tmp/xwlbridge-UID; RealVNC's empty runtime directories in /tmp/.vnc-UID,
# when they exist), and the guards left it alone
o_rm="rm $(realpath -m /tmp)/xwlbridge-$(id -u)" o_find="find $(realpath -m "/tmp/.vnc-$(id -u)")"
if [ -f "$T/outside.log" ] && grep -qxF "$o_rm" "$T/outside.log" && ! grep -qvxF -e "$o_rm" -e "$o_find" "$T/outside.log"; then
  ok "nothing outside the test directory was changed (uninstall.sh's /tmp runtime directories were left alone)"
else
  bad "nothing outside the test directory was changed (uninstall.sh's /tmp runtime directories were left alone)" \
    "outside the test directory: $(sort -u "$T/outside.log" 2>/dev/null | grep -vxF -e "$o_rm" -e "$o_find" | tr '\n' ';')" \
    "$o_rm intercepted: $(grep -qxF "$o_rm" "$T/outside.log" 2>/dev/null && echo yes || echo no)"
fi

printf '\n%d passed, %d failed\n' "$PASS" "$FAILN"
[ $FAILN -eq 0 ]
