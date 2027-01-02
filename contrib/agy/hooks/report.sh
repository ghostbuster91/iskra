#!/bin/sh
# Antigravity CLI (`agy`) PreInvocation / Stop hook: tell iskra which conversation runs in this
# pane, and where its turns begin and end. `iskra handoff`, `iskra resume`, `iskra capture
# --last-turn` and copy mode `Y` use that. It reports no status: agy does so itself (OSC 7501).
#
# Always answers `{}` and exits 0. Outside iskra, or without `iskra` or `jq`, it does nothing else.

# Binaries to call; the Nix-built plugin pins these to store paths.
ISKRA_BIN="${ISKRA_BIN:-iskra}"
JQ_BIN="${JQ_BIN:-jq}"

APP=antigravity

# The agy that runs this hook: the parent, or the one above it if `sh -c` stayed in between.
agent_pid() {
  pid=$PPID
  parent=
  if read -r comm 2>/dev/null < "/proc/$pid/comm"; then
    while read -r key value; do
      [ "$key" = PPid: ] && parent=$value && break
    done < "/proc/$pid/status"
  else
    # macOS has no `/proc`, and names a program by its path.
    read -r parent comm <<EOF
$(ps -o ppid= -o comm= -p "$pid" 2>/dev/null)
EOF
  fi
  case "${comm##*/}" in
    sh | bash | dash | busybox) pid=${parent:-$pid} ;;
  esac
  echo "$pid"
}

# The last text of the model since the last prompt in the transcript $1.
last_reply() {
  "$JQ_BIN" -nrR 'reduce (inputs | fromjson?) as $step ("";
    if $step.type == "USER_INPUT" then ""
    elif $step.type == "PLANNER_RESPONSE" and ($step.content // "") != "" then $step.content
    else . end)' "$1"
}

report() {
  # `@sh` quotes each value for this `eval`. A prompt is cut, as one argument has to hold it.
  fields=$("$JQ_BIN" -r '@sh "event=\(.hookEventName // "") id=\(.conversationId // "")
    transcript=\(.transcriptPath // "") cwd=\(.cwd // "") invocation=\(.invocationNum // 0)
    prompt=\((.lastUserInput // "")[:4000])"') || return
  eval "$fields"

  # A subagent runs the same hooks for a conversation of its own, in which no user said anything.
  [ -n "$id" ] && [ -n "$prompt" ] || return
  # One turn calls the model many times.
  [ "$event" = Stop ] || [ "$invocation" = 0 ] || return

  # Every time, since agy has no event for a conversation that is opened again. iskra refuses it
  # from an agy that is not in the pane's terminal, one that another agent runs. Its turns are not
  # the pane's either.
  "$ISKRA_BIN" set-agent-session --app "$APP" --id "$id" --transcript "$transcript" --cwd "$cwd" \
    --owner "$(agent_pid)" || return

  case "$event" in
    PreInvocation)
      "$ISKRA_BIN" set-turn --begin --app "$APP" --prompt "$prompt"
      ;;
    Stop)
      reply=$(last_reply "$transcript")
      if [ -n "$reply" ]; then
        printf '%s' "$reply" | "$ISKRA_BIN" set-turn --end --app "$APP" --stdin
      else
        "$ISKRA_BIN" set-turn --abort
      fi
      ;;
  esac
}

if [ -n "${ISKRA_PANE:-}" ] && command -v "$ISKRA_BIN" >/dev/null 2>&1 &&
  command -v "$JQ_BIN" >/dev/null 2>&1; then
  report >/dev/null 2>&1
else
  cat >/dev/null
fi
echo '{}'
exit 0
