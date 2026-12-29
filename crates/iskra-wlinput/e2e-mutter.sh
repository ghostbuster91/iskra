#!/usr/bin/env bash
# Keyboard smoke of the real iskra-gui binary under headless mutter, GNOME's compositor.
#
# `e2e-wayland.sh` covers the rest under sway. This one is for what mutter does and sway does not:
# it repeats held keys itself (`wl_seat` version 10) and tells clients not to.
#
#   nix run .#e2e-mutter                                             # packaged binaries and tools
#   ISKRA_BIN_DIR=target/debug crates/iskra-wlinput/e2e-mutter.sh    # needs mutter, dbus-daemon
#
# Needs the same binaries and Vulkan driver as `e2e-wayland.sh`. Logs go to
# $ISKRA_E2E_OUT/e2e-mutter (default target/e2e-mutter). Exits non-zero if any check fails.
#
# The session is isolated: private runtime, state and config dirs, and buses of its own with no
# services to start, so nothing reaches the developer's desktop.
set -euo pipefail

BIN="$(cd "${ISKRA_BIN_DIR:-target/debug}" && pwd)"
# Emptied below, so always a directory of its own.
OUT="${ISKRA_E2E_OUT:-target}/e2e-mutter"
WLINPUT="${ISKRA_WLINPUT:-$BIN/iskra-wlinput}"
for b in "$BIN/iskra-gui" "$BIN/iskra-server" "$BIN/iskra" "$WLINPUT"; do
  [ -x "$b" ] || { echo "missing $b (cargo build --workspace?)" >&2; exit 2; }
done
for t in mutter dbus-daemon; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 2; }
done
rm -rf "$OUT"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

# Unix socket paths are capped at 108 bytes, so the runtime dir stays short.
RUN="$(mktemp -d /tmp/iskra-e2e-XXXXXX)"
PIDS=()
cleanup() {
  local pid _i
  # The window first, the bus last.
  for ((_i = ${#PIDS[@]} - 1; _i >= 0; _i--)); do
    pid=${PIDS[_i]}
    kill "$pid" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
    kill -9 "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  rm -rf "$RUN"
}
trap cleanup EXIT
# Without an `exit` the script goes on after a signal.
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

export XDG_RUNTIME_DIR="$RUN" XDG_STATE_HOME="$RUN/state" XDG_CACHE_HOME="$RUN/cache"
export XDG_CONFIG_HOME="$RUN/config" XDG_DATA_HOME="$RUN/data"
unset DISPLAY WAYLAND_DISPLAY ISKRA_SESSION ISKRA_PANE ISKRA_TAB ISKRA_LOG
export SHELL=/bin/sh PS1='$ '
export ISKRA_SOCKET="$RUN/iskra.sock" ISKRA_CONFIG="$RUN/config.toml"
# mutter's own defaults, not the developer's keyboard settings.
export GSETTINGS_BACKEND=memory GIO_USE_VFS=local
export DBUS_SESSION_BUS_ADDRESS="unix:path=$RUN/bus" DBUS_SYSTEM_BUS_ADDRESS="unix:path=$RUN/no-system-bus"
printf '[window]\ntitlebar = false\n' > "$ISKRA_CONFIG"
cat > "$RUN/bus.conf" <<EOF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
  "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>$DBUS_SESSION_BUS_ADDRESS</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
EOF

PASS=0 FAIL=0
log() { echo "$*" | tee -a "$OUT/transcript.txt"; }
check() { # check <name> <command...>
  local name=$1; shift
  if "$@"; then PASS=$((PASS + 1)); log "  ok   $name"; else FAIL=$((FAIL + 1)); log "  FAIL $name"; fi
}
# Poll a condition for up to 5 s; the smoke waits on state, never on a fixed delay alone.
until_true() {
  local i
  for i in $(seq 1 50); do "$@" && return 0; sleep 0.1; done
  return 1
}
started() { # started <what> <log> <command...>
  local what=$1 file=$2; shift 2
  until_true "$@" || { echo "$what did not start" >&2; tail -20 "$OUT/$file" >&2; exit 1; }
}
K() { "$WLINPUT" --mutter "$@"; }
screen() { "$BIN/iskra" capture 1 2>&1; }
line() { screen | grep -qE -- "$1"; }
gui_says() { grep -qE -- "$1" "$OUT/gui.log"; }

dbus-daemon --config-file="$RUN/bus.conf" --nofork > "$OUT/bus.log" 2>&1 &
PIDS+=($!)
started dbus-daemon bus.log test -S "$RUN/bus"
mutter --headless --wayland --no-x11 --virtual-monitor 1200x800 --wayland-display wayland-e2e \
  > "$OUT/mutter.log" 2>&1 &
PIDS+=($!)
started mutter mutter.log test -S "$RUN/wayland-e2e"
export WAYLAND_DISPLAY=wayland-e2e

# Started here rather than by the GUI, so cleanup knows its pid.
"$BIN/iskra-server" --socket "$ISKRA_SOCKET" --config "$ISKRA_CONFIG" > "$OUT/server.log" 2>&1 &
PIDS+=($!)
started iskra-server server.log test -S "$ISKRA_SOCKET"
ISKRA_DEBUG_KEYS=1 ISKRA_LOG=stderr \
  "$BIN/iskra-gui" --session e2e --socket "$ISKRA_SOCKET" --config "$ISKRA_CONFIG" > "$OUT/gui.log" 2>&1 &
PIDS+=($!)
started "the GUI's pane" gui.log line '\$'

# From here on a failed step is recorded by the check that depends on it, not fatal.
set +e
: > "$OUT/transcript.txt"
log "iskra-gui under headless $(mutter --version | head -1)"

# mutter focuses the window when it maps, which is after the server has the pane. Keys before
# that are lost, so type until one arrives.
typed() { K type:x && line '\$ x'; }
until_true typed || { echo "the window takes no keys" >&2; tail -20 "$OUT/gui.log" >&2; exit 1; }
K key:ctrl+c key:ctrl+l 'type:echo Hello-$((40+2))' key:enter
check "typed text reaches the shell" until_true line '^Hello-42'
# If this fails, the checks below pass without testing what they are for.
check "mutter leaves no repeating to the window" gui_says 'repeat_info=Disable'

K key:ctrl+l 'type:echo held-' press:x sleep:1000 release:x 'type:-end' key:enter
check "a held letter repeats until it is released" until_true line '^held-x{5,}-end'
check "and mutter sent the repeats" gui_says 'Repeat\(wl\)'

K key:ctrl+l 'type:echo upper-' press:shift press:x sleep:1000 release:x release:shift 'type:-end' key:enter
check "so does one with Shift" until_true line '^upper-X{5,}-end'

K key:ctrl+l 'type:echo gone-abcdefgh' press:backspace sleep:1500 release:backspace \
  'type:echo Kept' key:enter
check "a held Backspace clears the line" until_true line '^Kept'

log "$PASS passed, $FAIL failed; artifacts in $OUT"
[ "$FAIL" -eq 0 ]
