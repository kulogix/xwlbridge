# Which X displays have a server, for the suites that source this file.
#
# The suites run beside whatever X servers the machine has, so none of them removes a socket in /tmp/.X11-unix or a
# lock file it did not make: those are how a live X server (a desktop's Xwayland) is found, and it does not make them
# again. A killed run leaves such files behind too, so a file says nothing about a server; these ask the kernel which
# sockets something listens on. The leftovers do no harm: mutter and the X servers replace those of a dead server
# when they take its display, and the bridge starts on it (run_display_in_use.sh). xsockets_test.sh checks this file
# and every suite that takes a bridge.
# SPDX-License-Identifier: MIT

# The displays a server listens on here, one per line as X0, X1 ..., sorted.
x_listening() {
  # Num RefCount Protocol Flags Type St Inode Path; 00010000 is __SO_ACCEPTCON, a listening socket
  awk '$4 == "00010000" && $NF ~ /^\/tmp\/\.X11-unix\/X[0-9]+$/ { sub(/.*\//, "", $NF); print $NF }' /proc/net/unix | sort -u
}
# x_up N: whether a server listens on display :N.
x_up() { x_listening | grep -qx "X$1"; }
