#!/usr/bin/env bash
# Smoke of the real iskra-gui binary under headless sway (Slice 9G).
#
# Covers what the headless AppCore harness fakes: the Wayland keyboard path, the window title, the
# Wayland clipboard both ways (text, and a list of copied files), xdg-open, pointer input, hint
# labels drawn on the pane next door, the custom shader pass on a real GPU (ADR-0019), live config
# reload, drawing at the device's pixels on an output scaled by a fraction (ADR-0003), detach on close, the log files of a window started with nobody reading its stderr and of
# the daemon it starts (ADR-0021), attaching through `iskra remote` over a real loopback sshd
# (ADR-0014), a window that shows another host's session beside its own, added by its config or
# by `iskra connect-host` (ADR-0029), and the search of the command history that Ctrl+R opens in
# zsh (ADR-0038).
#
#   nix run .#e2e-wayland                          # packaged binaries and tools
#   ISKRA_BIN_DIR=target/debug crates/iskra-wlinput/e2e-wayland.sh   # needs sway, grim, wl-clipboard
#
# Needs iskra-gui, iskra-server and iskra in $ISKRA_BIN_DIR, iskra-wlinput there or at $ISKRA_WLINPUT, and a Vulkan driver; set
# VK_ICD_FILENAMES to lavapipe's ICD when there is no GPU. Screenshots and logs go to
# $ISKRA_E2E_OUT/e2e-wayland (default target/e2e-wayland). Exits non-zero if any check fails.
#
# The session is isolated: private XDG_RUNTIME_DIR and XDG_STATE_HOME, socket and config,
# SHELL=/bin/sh, no session bus, and a stub xdg-open first on PATH, so nothing reaches the
# developer's desktop.
set -euo pipefail

BIN="$(cd "${ISKRA_BIN_DIR:-target/debug}" && pwd)"
# Emptied below, so always a directory of its own.
OUT="${ISKRA_E2E_OUT:-target}/e2e-wayland"
WLINPUT="${ISKRA_WLINPUT:-$BIN/iskra-wlinput}"
for b in "$BIN/iskra-gui" "$BIN/iskra-server" "$BIN/iskra" "$WLINPUT"; do
  [ -x "$b" ] || { echo "missing $b (cargo build --workspace?)" >&2; exit 2; }
done
for t in sway swaymsg grim wl-copy wl-paste ssh sshd ssh-keygen zsh; do
  command -v "$t" >/dev/null || { echo "missing tool: $t" >&2; exit 2; }
done
rm -rf "$OUT"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

# Unix socket paths are capped at 108 bytes, so the runtime dir stays short.
RUN="$(mktemp -d /tmp/iskra-e2e-XXXXXX)"
SWAYSOCK=
SWAY_PID= SERVER_PID= GUI_PID= REMOTE_PID= MULTI_PID= LOGS_GUI_PID= LOGS_SERVER_PID= HIST_GUI_PID= HIST_SERVER_PID=
cleanup() {
  [ -n "$GUI_PID" ] && kill "$GUI_PID" 2>/dev/null || true
  [ -n "$MULTI_PID" ] && kill "$MULTI_PID" 2>/dev/null || true
  # A batch master a failed run left behind.
  if ls "$RUN"/iskra/remote/*.ctl >/dev/null 2>&1; then
    ISKRA_SSH="$RUN/bin/ssh-e2e" "$BIN/iskra" remote e2ehost --close >/dev/null 2>&1 || true
  fi
  # The other host's daemon, started there by `iskra ensure-server` in a process group of its own.
  local p
  for p in /proc/[0-9]*; do
    # A process may end while the loop looks at it.
    if { tr '\0' ' ' < "$p/cmdline"; } 2>/dev/null | grep -qF -- "--socket $RUN/other.sock"; then
      kill "${p#/proc/}" 2>/dev/null || true
    fi
  done
  [ -n "$HIST_GUI_PID" ] && kill "$HIST_GUI_PID" 2>/dev/null || true
  [ -n "$HIST_SERVER_PID" ] && kill "$HIST_SERVER_PID" 2>/dev/null || true
  [ -n "$LOGS_GUI_PID" ] && kill -9 "$LOGS_GUI_PID" 2>/dev/null || true
  [ -n "$LOGS_SERVER_PID" ] && kill -9 "$LOGS_SERVER_PID" 2>/dev/null || true
  [ -n "$REMOTE_PID" ] && kill "$REMOTE_PID" 2>/dev/null || true
  [ -f "$RUN/sshd.pid" ] && kill "$(cat "$RUN/sshd.pid")" 2>/dev/null || true
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  # nixpkgs' sway is a wrapper that forks the compositor, so ask the compositor itself to exit.
  [ -n "${SWAYSOCK:-}" ] && swaymsg exit >/dev/null 2>&1 || true
  [ -n "$SWAY_PID" ] && kill "$SWAY_PID" 2>/dev/null || true
  local _i alive pid
  for _i in 1 2 3 4 5 6 7 8 9 10; do
    alive=0
    for pid in "$GUI_PID" "$SERVER_PID" "$SWAY_PID"; do
      if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        alive=1
      fi
    done
    [ "$alive" -eq 0 ] && break
    sleep 0.1
  done
  for pid in "$GUI_PID" "$SERVER_PID" "$SWAY_PID"; do
    [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null || true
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
unset DBUS_SESSION_BUS_ADDRESS DISPLAY WAYLAND_DISPLAY ISKRA_SESSION ISKRA_PANE ISKRA_TAB ISKRA_LOG
export SHELL=/bin/sh PS1='$ '
export ISKRA_SOCKET="$RUN/iskra.sock"
export ISKRA_CONFIG="$RUN/config.toml"
mkdir -p "$RUN/bin"
# It fails for an address with `no-browser` in it, as xdg-open does with nothing to open it.
printf '#!/bin/sh\necho "$@" >> "%s/xdg-open.log"\ncase $1 in *no-browser*) exit 3 ;; esac\n' "$RUN" \
  > "$RUN/bin/xdg-open"
chmod +x "$RUN/bin/xdg-open"
export PATH="$RUN/bin:$PATH"

W=1200 H=800
cat > "$RUN/sway.conf" <<EOF
xwayland disable
output HEADLESS-1 resolution ${W}x${H} scale 1
default_border none
focus_follows_mouse no
EOF
write_config() { # write_config <theme> [shader file] [animation seconds] [more [shader] lines]
  local cfg
  cfg=$(printf '[font]\nsize = 12.0\n\n[theme]\nname = "%s"\n\n[window]\ntitlebar = false\n' "$1")
  if [ -n "${2:-}" ]; then
    cfg=$(printf '%s\n\n[shader]\npath = "%s"\nanimation_secs = %s\n%s\n' "$cfg" "$2" "${3:-2}" "${4:-}")
  fi
  printf '%s\n' "$cfg" > "$ISKRA_CONFIG"
}
write_config nord


PASS=0 FAIL=0
log() { echo "$*" | tee -a "$OUT/transcript.txt"; }
ok() { PASS=$((PASS + 1)); log "  ok   $1"; }
bad() { FAIL=$((FAIL + 1)); log "  FAIL $1"; }
check() { # check <name> <command...>
  local name=$1; shift
  if "$@"; then ok "$name"; else bad "$name"; fi
}
# Poll a condition for up to 5 s; the smoke waits on state, never on a fixed delay alone.
until_true() {
  local i
  for i in $(seq 1 50); do "$@" && return 0; sleep 0.1; done
  return 1
}
K() { "$WLINPUT" --extent "${W}x${H}" "$@"; }
screen() { "$BIN/iskra" capture "${PANE:-1}" 2>&1; }
on_screen() { screen | grep -qF -- "$1"; }
clipboard_is() { [ "$(wl-paste -n 2>/dev/null)" = "$1" ]; }
xdg_opened() { grep -qxF -- "$1" "$RUN/xdg-open.log" 2>/dev/null; }
shot() { grim "$OUT/$1.png"; }
# One pixel of the output as "R G B".
px() { grim -t ppm -g "$1,$2 1x1" - 2>/dev/null | tail -c 3 | od -An -tu1 | tr -s ' ' | sed 's/^ //; s/ $//'; }
px_is() { [ "$(px "$1" "$2")" = "$3" ]; }
px_is_not() { local c; c=$(px "$1" "$2"); [ -n "$c" ] && [ "$c" != "$3" ]; }
differs() { [ -s "$OUT/$1.png" ] && [ -s "$OUT/$2.png" ] && ! cmp -s "$OUT/$1.png" "$OUT/$2.png"; }
title_is() { swaymsg -t get_tree | grep -qF "\"name\": \"$1"; }
fresh() { # clear the prompt line and the screen
  K key:ctrl+c key:ctrl+l
  until_true on_screen '$'
}
# Fill the screen with one line so pointer targets don't depend on font metrics.
fill_screen() {
  K key:ctrl+l "type:clear; for i in \$(seq 1 60); do echo $1; done" key:enter
  until_true on_screen "$1"
  sleep 0.3
}

# ---------------------------------------------------------------------------------------------
# From here on a failed step is recorded by the check that depends on it, not fatal.
set +e


WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
  sway -c "$RUN/sway.conf" > "$OUT/sway.log" 2>&1 &
SWAY_PID=$!
until_true test -S "$RUN/wayland-1" || { echo "sway did not start" >&2; tail -20 "$OUT/sway.log" >&2; exit 1; }
export WAYLAND_DISPLAY=wayland-1
sway_sock_ready() {
  local s
  for s in "$RUN"/sway-ipc.*.sock; do
    if [ -S "$s" ]; then
      SWAYSOCK="$s"
      return 0
    fi
  done
  return 1
}
until_true sway_sock_ready || { echo "sway IPC socket did not appear" >&2; tail -20 "$OUT/sway.log" >&2; exit 1; }
export SWAYSOCK

# Started here rather than by the GUI, so cleanup knows its pid.
"$BIN/iskra-server" --socket "$ISKRA_SOCKET" --config "$ISKRA_CONFIG" > "$OUT/server.log" 2>&1 &
SERVER_PID=$!
until_true test -S "$ISKRA_SOCKET" || { echo "iskra-server did not start" >&2; exit 1; }

"$BIN/iskra-gui" --session e2e --socket "$ISKRA_SOCKET" --config "$ISKRA_CONFIG" > "$OUT/gui.log" 2>&1 &
GUI_PID=$!
# The server has the pane before the window maps, so wait for both: keys sent to an unmapped or
# unfocused window are lost.
window_focused() { swaymsg '[app_id="iskra"] focus' >/dev/null 2>&1; }
until_true window_focused || { echo "no iskra window" >&2; tail -20 "$OUT/gui.log" >&2; exit 1; }
until_true on_screen '$' || { echo "no prompt in the GUI's pane" >&2; tail -20 "$OUT/gui.log" >&2; exit 1; }
: > "$OUT/transcript.txt"
log "iskra-gui under headless sway ${W}x${H}"
shot 00-start

log "keyboard"
K 'type:echo Hello-Smoke_42 | tr a-z A-Z' key:enter
check "typed text reaches the shell with real key codes" until_true on_screen HELLO-SMOKE_42

K 'type:echo Ctrl-M_$((40+3))' key:ctrl+m
check "Ctrl+M is Enter to a program that knows no more" until_true on_screen Ctrl-M_43

K key:ctrl+l 'type:echo held-' press:x sleep:1000 release:x 'type:-end' key:enter
check "a held key repeats until it is released" \
  until_true bash -c "'$BIN/iskra' capture 1 | grep -qE '^held-x{5,}-end'"
# Shift is let go before the dead key, as fast typists do.
K --layout us:intl key:ctrl+l 'type:echo a' press:shift "press:'" release:shift "release:'" \
  key:u 'type:b' key:enter
check "a shifted dead key puts the accent on the next letter" until_true on_screen aüb

# The cursor is on the X; a window without a keyboard draws it hollow, so this holds one.
K key:ctrl+l "type:printf '\\033[4:3m\\033[58:5:1mXcurly\\033[4:4mdots\\033[4:5mdash\\033[0m\\r'; read _" \
  key:enter sleep:1500 key:enter &
holding=$!
until_true on_screen Xcurlydotsdash
sleep 0.5
shot 00a-cursor-and-underlines
wait "$holding"
log "prompt over the Inbox"
# The left borders of the two cards: bright when a card is on top, dark under another's backdrop.
bright() { local c; c=$(px "$1" "$2"); [ "${c%% *}" -gt 100 ] 2>/dev/null; }
dark() { ! bright "$@"; }
prompt_edge="300 $((H * 3 / 10 + 10))"
inbox_edge="168 $((H / 2))"
K key:ctrl+b key:i
check "the Inbox opens" until_true bright $inbox_edge
"$BIN/iskra" input --title e2e > /dev/null 2>&1 &
check "a prompt is drawn over the open Inbox" until_true bright $prompt_edge
shot 00b-prompt-over-inbox
K key:escape
check "the Inbox is on top again once it is answered" until_true bright $inbox_edge
K key:escape
until_true dark $inbox_edge
# A question longer than its box, with more options than fit in a row.
long=$(for i in $(seq 1 30); do echo "Line $i of a question that goes on for longer than one line of the box it is shown in, so that it is wrapped."; done)
"$BIN/iskra" ask-human "$long" --title "A long one" --allow-custom \
  --option "Deploy to staging and wait for the smoke tests" --option "Deploy to production right away" \
  --option "Roll back to the last release" --option "Ask again tomorrow" --option "Do nothing at all" \
  > "$OUT/answer.txt" 2>&1 &
asked=$!
K key:ctrl+b key:i
until_true bright $inbox_edge
until_true bash -c "'$BIN/iskra' inbox | grep -qF 'A long one'"
sleep 1
shot 00c-inbox-long-question
K key:pagedown key:pagedown key:left sleep:300
shot 00d-inbox-scrolled-last-option
K type:r 'type:a reply that is much longer than the field it is typed in, so its start goes out of sight on the left while the end, where the caret is, stays visible to whoever is typing it and then some more' sleep:300
shot 00e-inbox-typing
K key:home key:shift+x sleep:300
shot 00f-inbox-typing-at-the-start
K key:enter
wait "$asked"
check "a long reply is sent whole" grep -qF "Xa reply that is much longer than the field it is typed in, so its start" "$OUT/answer.txt"
K key:escape
until_true dark $inbox_edge

log "title"
K "type:printf '\\033]2;e2e-title\\007'" key:enter
check "OSC 2 becomes the compositor's window title" until_true title_is e2e-title

log "clipboard"
url=https://example.org/e2e/copy
K key:ctrl+l "type:echo $url" key:enter
until_true on_screen "$url"
K key:ctrl+shift+h sleep:300
shot 01-hints
K type:a sleep:300
shot 01b-hint-actions
check "a picked hint asks what to do with it" differs 01-hints 01b-hint-actions
K type:y
check "hint yank sets the Wayland clipboard" until_true clipboard_is "$url"
K 'type:echo own=' key:ctrl+shift+v
check "paste of our own selection" until_true on_screen "echo own=$url"
K key:ctrl+u
printf 'from-another-client' | wl-copy
until_true clipboard_is from-another-client
K 'type:echo ext=' key:ctrl+shift+v key:enter
check "paste of another client's selection" until_true on_screen ext=from-another-client
# What a file manager puts on the clipboard: a list of files.
printf 'file:///tmp/e2e%%20dir/a%%20file.txt\r\nfile:///tmp/b.txt\r\n' | wl-copy --type text/uri-list
until_true bash -c 'wl-paste -l 2>/dev/null | grep -qx text/uri-list'
K "type:printf '<%s>' " key:ctrl+shift+v 'type:; echo' key:enter
check "copied files are pasted as their paths, one word each" \
  until_true on_screen '</tmp/e2e dir/a file.txt></tmp/b.txt>'
printf 'pretend-shot-%s\n' "$((6*7))" | wl-copy --type image/png
K key:ctrl+l 'type:cat ' key:ctrl+shift+v
check "an image is pasted as the path of a file" until_true on_screen "$RUN/cache/iskra/pasted/"
K key:enter
check "and the file holds it" until_true on_screen pretend-shot-42
wl-copy --clear

log "xdg-open"
url=https://example.org/e2e/open
K key:ctrl+l "type:echo $url" key:enter
until_true on_screen "$url"
K key:ctrl+shift+h sleep:300 type:ao
check "hint Open runs xdg-open" until_true xdg_opened "$url"

log "pointer"
wl-copy --clear
word=pointerwordpointerword
fill_screen "$word"
K ptr:move:60,400 ptr:click ptr:click
check "double click copies the word" until_true clipboard_is "$word"
shot 02-double-click
K key:escape
wl-copy --clear
K ptr:move:10,400 ptr:down ptr:move:40,400 ptr:move:90,400 ptr:up
check "drag copies a prefix of the line" until_true \
  bash -c 'c=$(wl-paste -n 2>/dev/null) && [ -n "$c" ] && [ "${#c}" -lt '"${#word}"' ] && [[ '"$word"' == "$c"* ]]'
shot 03-drag
K key:escape

url=https://example.org/e2e/click
fill_screen "$url"
K ptr:move:60,400 ptr:click
sleep 0.3
check "a bare click opens nothing" bash -c "! grep -qF '$url' '$RUN/xdg-open.log' 2>/dev/null"
K ptr:move:80,400 mods:ctrl sleep:150 ptr:move:100,400 sleep:150 ptr:click mods:none
check "ctrl+click opens the URL" until_true xdg_opened "$url"

url=https://example.org/e2e/no-browser
fill_screen "$url"
wl-copy --clear
K ptr:move:80,400 mods:ctrl sleep:150 ptr:move:100,400 sleep:150 ptr:click mods:none
check "an address xdg-open fails on is copied" until_true clipboard_is "$url"

K key:ctrl+l 'type:clear; seq 1 300' key:enter
until_true on_screen 300
sleep 0.3
shot 04-before-scroll
K ptr:move:400,400 ptr:scroll:-5 sleep:300
shot 05-scrolled
check "wheel scrolls the viewport back" differs 04-before-scroll 05-scrolled
K ptr:scroll:20 key:ctrl+l

K key:ctrl+b 'type:%'
panes() { [ "$("$BIN/iskra" layout e2e | grep -c '^ *pane ')" -eq "$1" ]; }
check "leader % splits the pane" until_true panes 2
sleep 0.3
shot 06-split
K ptr:move:200,400 ptr:click 'type:echo left-pane-has-focus' key:enter
check "click focuses the left pane" until_true on_screen left-pane-has-focus

log "hints across panes"
# The pane next door is drawn from the renderer's per-pane cache while nothing in it changes.
# Its veil and labels have to get past that cache, and must not stay in it afterwards.
right_pane_shows() { PANE=2 on_screen "$1"; }
url=https://example.org/e2e/next-door
K ptr:move:900,400 ptr:click "type:echo $url" key:enter
until_true right_pane_shows "$url"
K ptr:move:200,400 ptr:click
sleep 0.3
next_door=$(px 900 600)
K key:ctrl+shift+h
check "hints started here veil the pane next door" until_true px_is_not 900 600 "$next_door"
shot 06b-hints-next-door
# Output under the labels draws that pane with them once more: the frame that must not be kept.
"$BIN/iskra" send 2 'echo printed-under-hints' --enter > /dev/null
until_true right_pane_shows printed-under-hints
K key:escape
check "and cancelling them clears it" until_true px_is 900 600 "$next_door"

log "shader"
# A probe that answers in flat colours in the top-left corner of the pane it runs over:
#   (0..12, 0..12)   green when the pane's pixels at iCurrentCursor have the cursor's colour,
#                    so the uniforms, the pane copy and the pane's origin all agree; red if not.
#                    It looks at the cursor's left edge, which a hollow cursor (the window has
#                    no keyboard focus between two `K` calls) draws too.
#   (12..24, 0..12)  a grey that follows iTime, so it changes only while frames are drawn
cat > "$RUN/probe.glsl" <<'GLSL'
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    fragColor = texture(iChannel0, fragCoord / iResolution.xy);
    vec2 edge = iCurrentCursor.xy + vec2(0.5, -iCurrentCursor.w * 0.5);
    vec3 under = texture(iChannel0, edge / iResolution.xy).rgb;
    bool found = iCursorVisible == 1 && distance(under, iCurrentCursorColor.rgb) < 0.02;
    if (fragCoord.y < 12.0 && fragCoord.x < 12.0) {
        fragColor = found ? vec4(0.0, 1.0, 0.0, 1.0) : vec4(1.0, 0.0, 0.0, 1.0);
    } else if (fragCoord.y < 12.0 && fragCoord.x < 24.0) {
        fragColor = vec4(vec3(fract(iTime * 0.7)), 1.0);
    }
}
GLSL
GREEN="0 255 0" RED="255 0 0"
clock_moves() { local a b; a=$(px 18 6); sleep 0.2; b=$(px 18 6); [ -n "$a" ] && [ "$a" != "$b" ]; }
clock_still() { local a b; a=$(px 18 6); sleep 0.3; b=$(px 18 6); [ -n "$a" ] && [ "$a" = "$b" ]; }
fresh
write_config nord "$RUN/probe.glsl" 1.5
check "the shader finds the cursor where its uniforms say" until_true px_is 6 6 "$GREEN"
shot 06a-shader-probe
check "an idle window draws no frames" until_true clock_still
K type:x
check "frames keep coming while the cursor animates" until_true clock_moves
check "and stop when the animation is over" until_true clock_still
check "the moved cursor is found again" px_is 6 6 "$GREEN"
K ptr:move:900,400 ptr:click
check "the shader leaves the pane that lost focus" until_true px_is_not 6 6 "$GREEN"
check "without marking it as a miss" px_is_not 6 6 "$RED"
K ptr:move:200,400 ptr:click
check "and returns with focus" until_true px_is 6 6 "$GREEN"

# Over the whole window the probe's corner is the window's, whichever pane holds the cursor.
write_config nord "$RUN/probe.glsl" 1.5 'scope = "window"'
check "over the window the shader finds the cursor too" until_true px_is 6 6 "$GREEN"
K ptr:move:900,400 ptr:click 'type:echo in-the-right-pane' key:enter
until_true right_pane_shows in-the-right-pane
check "and finds it in the other pane without moving" until_true px_is 6 6 "$GREEN"
shot 06a-shader-window
K ptr:move:200,400 ptr:click

# Nothing moves the cursor below: only the animation mode decides whether frames are drawn.
write_config nord "$RUN/probe.glsl" 0.3 'animation = "always"'
sleep 1.5
check "always: frames keep coming with no input and no focus" clock_moves
write_config nord "$RUN/probe.glsl" 0.3 'animation = "focused"'
sleep 1.5
check "focused: no frames while the window has no keyboard" clock_still
K type:a sleep:3000 &
holding=$!
sleep 1
check "focused: frames while it has one" until_true clock_moves
wait "$holding"
K key:ctrl+u

cp "$RUN/probe.glsl" "$RUN/probe-past-edge.glsl"
printf 'void mainImage(out vec4 fragColor, in vec2 fragCoord) { fragColor = nope; }\n' > "$RUN/probe.glsl"
write_config nord "$RUN/probe.glsl" 1.5
check "a shader that does not compile is reported" until_true grep -q 'shader error' "$OUT/gui.log"
check "and the pane is drawn without it" until_true px_is_not 6 6 "$GREEN"
check "the window survives it" kill -0 "$GUI_PID"

# The shipped cursor shader, mid-animation and after it. It only draws in a focused window, so
# one `K` call holds the keyboard for both screenshots.
LANTERN="$BIN/../share/iskra/shaders/lantern-cursor.glsl"
[ -f "$LANTERN" ] || LANTERN="$(cd "$(dirname "$0")/../.." && pwd)/contrib/shaders/lantern-cursor.glsl"
if [ -f "$LANTERN" ]; then
  errors_before=$(grep -c 'shader error' "$OUT/gui.log")
  fresh
  write_config nord "$LANTERN" 2
  sleep 1
  K sleep:1500 type:lantern sleep:5000 &
  typing=$!
  until_true on_screen '$ lantern'
  shot 06b-lantern
  sleep 3
  shot 06c-lantern-settled
  wait "$typing"
  check "the lantern cursor shader compiles on this GPU" test "$(grep -c 'shader error' "$OUT/gui.log")" -eq "$errors_before"
  check "it draws while the cursor moves and stops after" differs 06b-lantern 06c-lantern-settled
else
  bad "contrib/shaders/lantern-cursor.glsl found"
fi
K key:ctrl+u
write_config nord
sleep 1

log "config"
shot 07-before-reload
write_config gruvbox-light
sleep 1
shot 08-reloaded
check "theme change on disk is picked up live" differs 07-before-reload 08-reloaded

log "fractional scale"
# Over the whole window, in the top-left corner:
#   (0..12, 0..12)   green when the window is drawn in as many pixels as the output has; red if not
#   (12..24, 0..12)  columns of black and white one pixel wide. A window the compositor scales
#                    has greys there, as every edge of a letter would.
cat > "$RUN/pixels.glsl" <<'GLSL'
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    fragColor = texture(iChannel0, fragCoord / iResolution.xy);
    if (fragCoord.y < 12.0 && fragCoord.x < 12.0) {
        fragColor = iResolution.xy == vec2(1200.0, 900.0) ? vec4(0.0, 1.0, 0.0, 1.0) : vec4(1.0, 0.0, 0.0, 1.0);
    } else if (fragCoord.y < 12.0 && fragCoord.x < 24.0) {
        fragColor = vec4(vec3(mod(floor(fragCoord.x), 2.0)), 1.0);
    }
}
GLSL
# The first 24 pixels of the seventh row of the whole output, as it is on the device.
corner() { grim -t ppm - 2>/dev/null | tail -c $((1200 * 900 * 3)) | tail -c +$((6 * 1200 * 3 + 1)) | head -c 72 | od -An -v -tu1 | tr -s ' \n' ' '; }
drawn_1_to_1() {
  local want i
  want=
  for i in $(seq 12); do want="$want 0 255 0"; done
  for i in $(seq 6); do want="$want 0 0 0 255 255 255"; done
  [ "$(corner | sed 's/ *$//')" = "$want" ]
}
write_config nord "$RUN/pixels.glsl" 1 'scope = "window"'
for scale in 1.5 1.25 2 1; do
  swaymsg "output HEADLESS-1 resolution 1200x900 scale $scale" > /dev/null
  check "at scale $scale the window has the output's own pixels" until_true drawn_1_to_1
  H=900
  word=scaled$(echo "$scale" | tr -d .)word
  fill_screen "$word"
  wl-copy --clear
  K ptr:move:100,450 ptr:click ptr:click
  check "and the pointer finds the word under it" until_true clipboard_is "$word"
  shot "08-scale-$scale"
  K key:escape
done
H=800
swaymsg "output HEADLESS-1 resolution ${W}x${H} scale 1" > /dev/null

log "a session larger than the window"
# As a second, larger window leaves it: the panes reach past this window's edges.
fresh
write_config nord "$RUN/probe-past-edge.glsl" 1.5
until_true px_is 6 6 "$GREEN"
"$BIN/iskra" resize-session e2e 400x120
sleep 0.5
K type:x
check "the shader still runs over a pane that ends off the window" until_true clock_moves
check "and finds its cursor" until_true px_is 6 6 "$GREEN"
shot 08a-shader-past-the-edge

log "close"
swaymsg kill > /dev/null
gui_status=0
wait "$GUI_PID" || gui_status=$?
GUI_PID=
check "closing the window exits 0" test "$gui_status" -eq 0
check "the session survives the window" bash -c "'$BIN/iskra' ls | grep -q e2e"

log "logs"
# A window started the way a launcher starts one: nobody reads its stderr, and no daemon listens
# on its socket yet, so it starts one.
LOGS="$XDG_STATE_HOME/iskra"
"$BIN/iskra-gui" --session logs --socket "$RUN/logs-e2e.sock" --config "$ISKRA_CONFIG" > /dev/null 2>&1 &
LOGS_GUI_PID=$!
check "a window started without a stderr opens" until_true window_focused
check "it writes to gui.log instead" until_true grep -q -- '^--- iskra-gui started ' "$LOGS/gui.log"
check "the daemon it started writes to a log named after its socket" \
  until_true grep -q -- '^--- iskra-server started ' "$LOGS/logs-e2e.log"
LOGS_SERVER_PID=$(sed -n 's/^--- iskra-server started .* pid \([0-9]*\) .*/\1/p' "$LOGS/logs-e2e.log" | tail -n 1)
# Field 5 of /proc/<pid>/stat is the process group: a daemon in its own group is not hit by a
# Ctrl+C or a hangup aimed at the GUI that started it.
own_group() { local _pid _comm _state _ppid pgrp _rest; read -r _pid _comm _state _ppid pgrp _rest < "/proc/$1/stat" && [ "$pgrp" = "$1" ]; }
check "that daemon runs in its own process group" own_group "${LOGS_SERVER_PID:-0}"
# A daemon is not restarted for weeks, so it has to bound its log while it runs. Grow the file
# past the limit and keep the daemon busy; it looks at its log every few seconds.
truncate -s 5M "$LOGS/logs-e2e.log"
log_rotated() {
  ISKRA_SOCKET="$RUN/logs-e2e.sock" "$BIN/iskra" ls > /dev/null 2>&1
  [ -f "$LOGS/logs-e2e.log.old" ] && grep -q -- '^--- log continued ' "$LOGS/logs-e2e.log"
}
log_rotated_soon() { until_true log_rotated || until_true log_rotated || until_true log_rotated; }
check "the running daemon moves an oversized log aside and continues in a new one" log_rotated_soon
[ -n "$LOGS_SERVER_PID" ] && kill -9 "$LOGS_SERVER_PID"
logs_status=0
wait "$LOGS_GUI_PID" || logs_status=$?
LOGS_GUI_PID= LOGS_SERVER_PID=
check "a window whose daemon died exits non-zero" test "$logs_status" -ne 0
check "and its log says where the daemon's log is" grep -qF "Its log: $LOGS/logs-e2e.log" "$LOGS/gui.log"
cp "$LOGS/gui.log" "$OUT/launcher-gui.log" 2>/dev/null
cp "$LOGS/logs-e2e.log" "$OUT/launcher-server.log" 2>/dev/null

log "history"
# Only a daemon on the default socket keeps a history, so this window starts one there: in $RUN,
# as XDG_RUNTIME_DIR and XDG_STATE_HOME are. Its shell is zsh at home in $RUN, without the system's
# startup files.
mkdir -p "$RUN/home/app/.git" "$RUN/zsh"
echo 'ref: refs/heads/main' > "$RUN/home/app/.git/HEAD"
echo "PS1='\$ '" > "$RUN/home/.zshrc"
printf '#!/bin/sh\nHOME=%s exec %s -o no_global_rcs "$@"\n' "$RUN/home" "$(command -v zsh)" > "$RUN/zsh/zsh"
chmod +x "$RUN/zsh/zsh"
now=$(date +%s)
{
  printf ': %s:0;%s\n' $((now - 3000000)) 'cargo test --workspace' $((now - 260000)) 'git checkout main' \
    $((now - 90000)) 'nix flake check' $((now - 9000)) 'docker compose up -d postgres redis'
  printf ': %s:0;for f in crates/*/Cargo.toml; do\\\n  grep -q rusqlite $f && echo $f\\\ndone\n' $((now - 700))
} > "$RUN/old-history"
hist() { env -u ISKRA_SOCKET "$BIN/iskra" "$@"; }
hist_on_screen() { hist capture 1 2>&1 | grep -qF -- "$1"; }
hist_not_on_screen() { ! hist_on_screen "$1"; }
hist_imports() { hist history import "$RUN/old-history" > "$OUT/history-import.log" 2>&1; }
(cd "$RUN/home/app" && exec env -u ISKRA_SOCKET -u ZDOTDIR SHELL="$RUN/zsh/zsh" \
  "$BIN/iskra-gui" --session hist --config "$ISKRA_CONFIG") > "$OUT/history-gui.log" 2>&1 &
HIST_GUI_PID=$!
check "a window with zsh opens" until_true window_focused
check "zsh is at its prompt" until_true hist_on_screen '$'
HIST_SERVER_PID=$(sed -n 's/^--- iskra-server started .* pid \([0-9]*\) .*/\1/p' "$LOGS"/server-v*.log | tail -n 1)
check "an old history is taken over" hist_imports
K 'type:(sleep 1.2; exit 3)' key:enter sleep:1500 'type:echo found-$((6*7))' key:enter
check "a command runs" until_true hist_on_screen found-42
K type:clear key:enter sleep:300 key:ctrl+r sleep:600
shot 11-history-project
K key:ctrl+r key:ctrl+r key:ctrl+r 'type:for grep' sleep:600
# Typed into the search, not into the shell.
check "Ctrl+R opens the search" hist_not_on_screen 'for grep'
shot 12-history-several-lines
K key:ctrl+u sleep:300 key:alt+f sleep:600
shot 13-history-failed
check "it shows what is typed" differs 11-history-project 12-history-several-lines
check "and what failed" differs 12-history-several-lines 13-history-failed
K key:alt+f 'type:eco fou' key:enter
check "Enter puts the command on the prompt" until_true hist_on_screen 'echo found-$((6*7))'
check "and does not run it" hist_not_on_screen found-42
K key:enter
check "a second Enter does" until_true hist_on_screen found-42
swaymsg kill > /dev/null
wait "$HIST_GUI_PID" 2>/dev/null
[ -n "$HIST_SERVER_PID" ] && kill "$HIST_SERVER_PID"
HIST_GUI_PID= HIST_SERVER_PID=

log "remote"
# A loopback sshd with throwaway keys stands in for the remote host; its iskra is this server.
ssh-keygen -q -t ed25519 -N '' -f "$RUN/host_key"
ssh-keygen -q -t ed25519 -N '' -f "$RUN/user_key"
PORT=$((20000 + RANDOM % 20000))
cat > "$RUN/sshd_config" <<EOF
Port $PORT
ListenAddress 127.0.0.1
HostKey $RUN/host_key
PidFile $RUN/sshd.pid
AuthorizedKeysFile $RUN/user_key.pub
UsePAM no
StrictModes no
PasswordAuthentication no
AllowStreamLocalForwarding yes
EOF
cat > "$RUN/ssh_config" <<EOF
Host e2ehost
  HostName 127.0.0.1
  Port $PORT
  IdentityFile $RUN/user_key
  IdentitiesOnly yes
  UserKnownHostsFile $RUN/known_hosts
  StrictHostKeyChecking accept-new
  BatchMode yes
EOF
printf '#!/bin/sh\nexec %s -F %s "$@"\n' "$(command -v ssh)" "$RUN/ssh_config" > "$RUN/bin/ssh-e2e"
printf '#!/bin/sh\nISKRA_SOCKET=%s exec %s "$@"\n' "$ISKRA_SOCKET" "$BIN/iskra" > "$RUN/bin/remote-iskra"
chmod +x "$RUN/bin/ssh-e2e" "$RUN/bin/remote-iskra"
"$(command -v sshd)" -f "$RUN/sshd_config" -E "$OUT/sshd.log"
until_true test -f "$RUN/sshd.pid" || bad "sshd started"
ctl_open() { ls "$RUN"/iskra/remote/*.ctl >/dev/null 2>&1; }
ISKRA_SSH="$RUN/bin/ssh-e2e" "$BIN/iskra" remote e2ehost --session e2e --remote-bin "$RUN/bin/remote-iskra" \
  > "$OUT/remote.log" 2>&1 &
REMOTE_PID=$!
check "iskra remote opens a window" until_true window_focused
check "the title names the host" until_true bash -c "swaymsg -t get_tree | grep -qF 'iskra [e2ehost:e2e]'"
check "an ssh control master is up" ctl_open
fresh
K 'type:echo through-the-tunnel-$((6*7))' key:enter
check "typing reaches the remote shell through the tunnel" until_true on_screen through-the-tunnel-42
shot 09-remote
# A shell set up while the window's master is there goes on when the window is gone.
detached="$(ISKRA_SSH="$RUN/bin/ssh-e2e" "$BIN/iskra" remote e2ehost --detach --remote-bin "$RUN/bin/remote-iskra" 2>/dev/null)"
in_detached_shell() { (eval "$detached"; "$@" >/dev/null 2>&1); }
swaymsg kill > /dev/null
remote_status=0
wait "$REMOTE_PID" || remote_status=$?
REMOTE_PID=
check "closing the remote window exits 0" test "$remote_status" -eq 0
check "a --detach shell keeps its connection" in_detached_shell "$BIN/iskra" status
check "iskra wt is refused there: the repository is on this machine" \
  bash -c "! (eval '$detached'; '$BIN/iskra' wt list) 2>/dev/null"
# ssh takes the first value it is given: idle masters end after a second here. The second one
# is held by the --detach shell.
printf '#!/bin/sh\nexec %s -o ControlPersist=1 "$@"\n' "$RUN/bin/ssh-e2e" > "$RUN/bin/ssh-hasty"
chmod +x "$RUN/bin/ssh-hasty"
hasty() { ISKRA_SSH="$RUN/bin/ssh-hasty" "$BIN/iskra" remote e2ehost --remote-bin "$RUN/bin/remote-iskra" "$@"; }
ctl_gone() { ! ctl_open; }
hasty --close
hasty -- "$BIN/iskra" status > /dev/null
check "a master nobody uses ends by itself" until_true ctl_gone
detached="$(hasty --detach 2>/dev/null)"
sleep 3
check "one a --detach shell uses does not" in_detached_shell "$BIN/iskra" status
hasty --close
check "until it is closed" until_true ctl_gone

log "several hosts"
# The other host's iskra talks to a daemon of its own, which `iskra ensure-server` starts there.
# sshd hands it the real HOME, so everything the daemon reads or writes is pointed into $RUN.
printf '#!/bin/sh\nexport ISKRA_SOCKET=%s ISKRA_CONFIG=%s XDG_RUNTIME_DIR=%s XDG_STATE_HOME=%s XDG_CACHE_HOME=%s SHELL=/bin/sh PS1="$ "\nexec %s "$@"\n' \
  "$RUN/other.sock" "$ISKRA_CONFIG" "$RUN" "$RUN/other-state" "$RUN/other-cache" "$BIN/iskra" > "$RUN/bin/other-iskra"
chmod +x "$RUN/bin/other-iskra"
other() { ISKRA_SOCKET="$RUN/other.sock" "$BIN/iskra" "$@"; }
write_config nord
printf '\n[remote]\nhosts = ["e2ehost"]\n' >> "$ISKRA_CONFIG"
ISKRA_SSH="$RUN/bin/ssh-e2e" ISKRA_REMOTE_BIN="$RUN/bin/other-iskra" \
  "$BIN/iskra-gui" --session multi --socket "$ISKRA_SOCKET" --config "$ISKRA_CONFIG" \
  > "$OUT/multi-gui.log" 2>&1 &
MULTI_PID=$!
check "a window with [remote] hosts opens" until_true window_focused
check "it opens a batch ssh master to the host in the background" until_true ctl_open
check "and the host's daemon runs" until_true test -S "$RUN/other.sock"
until_true other new-session hostwork >/dev/null 2>&1
# The switcher lists the host's session as e2ehost:hostwork once the host's overview is in.
K key:ctrl+shift+s 'type:hostwork' sleep:800 key:enter
check "picking it shows the host's session" until_true title_is "iskra [e2ehost:hostwork]"
K 'type:echo on-the-other-host-$((6*7))' key:enter
# Its one pane is that daemon's first.
check "typing reaches the other host's shell" \
  until_true bash -c "ISKRA_SOCKET='$RUN/other.sock' '$BIN/iskra' capture 1 2>&1 | grep -qF on-the-other-host-42"
# An image on this machine's clipboard becomes a file on the host, and its path is pasted there.
printf 'pretend-png-%s\n' "$((6*7))" | wl-copy --type image/png
K 'type:cat ' key:ctrl+shift+v
check "an image is pasted as a file on the host" \
  until_true bash -c "ISKRA_SOCKET='$RUN/other.sock' '$BIN/iskra' capture 1 2>&1 | tr -d '\n' | grep -qF '$RUN/other-cache/iskra/pasted/'"
K key:enter
check "and the host's programs can read it" \
  until_true bash -c "ISKRA_SOCKET='$RUN/other.sock' '$BIN/iskra' capture 1 2>&1 | grep -qF pretend-png-42"
wl-copy --clear
shot 10-several-hosts
# `iskra disconnect-host` / `connect-host` from a shell of this machine, which has to open a master
# of its own once the window's is closed.
host_cli() { ISKRA_SSH="$RUN/bin/ssh-e2e" ISKRA_REMOTE_BIN="$RUN/bin/other-iskra" "$BIN/iskra" "$@" >> "$OUT/host-cli.log" 2>&1; }
check "disconnect-host drops the host on screen" host_cli disconnect-host e2ehost
check "and the window goes back home" until_true bash -c "! swaymsg -t get_tree | grep -qF 'iskra [e2ehost:'"
check "the batch master is left to end by itself" ctl_open
host_cli remote e2ehost --close
check "connect-host opens a master and the window connects" host_cli connect-host e2ehost
check "the master is up" ctl_open
mkdir -p "$RUN/up/tree" "$RUN/there" "$RUN/back"
head -c 5000000 /dev/urandom > "$RUN/up/tree/big file.bin"
check "iskra upload copies a directory to the host" host_cli upload e2ehost "$RUN/up/tree" --to "$RUN/there"
check "iskra download copies it back" host_cli download e2ehost "$RUN/there/tree" --to "$RUN/back"
check "and it is the same" cmp "$RUN/up/tree/big file.bin" "$RUN/back/tree/big file.bin"
check "a second download refuses to replace it" bash -c "! ISKRA_SSH='$RUN/bin/ssh-e2e' ISKRA_REMOTE_BIN='$RUN/bin/other-iskra' '$BIN/iskra' download e2ehost '$RUN/there/tree' --to '$RUN/back' 2>/dev/null"
K key:ctrl+shift+s 'type:hostwork' sleep:800 key:enter
check "the host's session is there again" until_true title_is "iskra [e2ehost:hostwork]"
swaymsg kill > /dev/null
wait "$MULTI_PID" 2>/dev/null
MULTI_PID=
check "the window leaves connect-host's master to end by itself" ctl_open
ISKRA_SSH="$RUN/bin/ssh-e2e" "$BIN/iskra" remote e2ehost --close >/dev/null 2>&1

log "the compositor quits"
"$BIN/iskra-gui" --session e2e --socket "$ISKRA_SOCKET" --config "$ISKRA_CONFIG" > "$OUT/last-gui.log" 2>&1 &
GUI_PID=$!
check "a window is open" until_true window_focused
swaymsg exit > /dev/null 2>&1
gui_status=0
wait "$GUI_PID" || gui_status=$?
GUI_PID=
check "it exits 1" test "$gui_status" -eq 1
check "it says why, without a panic" \
  bash -c "grep -q 'iskra-gui: lost the compositor' '$OUT/last-gui.log' && ! grep -q panicked '$OUT/last-gui.log'"

log "$PASS passed, $FAIL failed; artifacts in $OUT"
[ "$FAIL" -eq 0 ]
