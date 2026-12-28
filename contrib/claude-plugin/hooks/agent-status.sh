#!/usr/bin/env sh
# Generic hook script to report AI agent / program status (`working`, `blocked`/`waiting`,
# `done`, `error`, `idle`, `clear`) back to `iskra-server` so the GPU sidebar, bottom tab pills,
# and `iskra wait` update live.
#
# Usage in Claude Code / Codex / Gemini hooks:
#   agent-status.sh working "running tests"
#   agent-status.sh blocked "needs approval" [permission|question|auth]
#   agent-status.sh done
#   agent-status.sh clear
#
# Optional environment overrides:
#   AGENT_APP    (e.g. claude-code, codex)
#   AGENT_TITLE  (short single-line title)
#   AGENT_ID     (hierarchical OSC 7501 record id, e.g. build/test)
#
# Prefers `iskra set-status` over Unix IPC when `$ISKRA_PANE` is set; falls back to emitting
# standard Program Status Protocol (`OSC 7501`) to the agent's terminal, as on a host without iskra
# reached over ssh.

# `iskra` binary to call; the Nix-built plugin pins this to the matching store path.
ISKRA_BIN="${ISKRA_BIN:-iskra}"

STATE="${1:-idle}"
MSG="${2:-}"
KIND="${3:-}"

if [ -n "${ISKRA_PANE:-}" ] && command -v "$ISKRA_BIN" >/dev/null 2>&1; then
  set -- "$STATE" --pane "$ISKRA_PANE"
  [ -n "$MSG" ] && set -- "$@" --message "$MSG"
  [ -n "$KIND" ] && set -- "$@" --kind "$KIND"
  [ -n "${AGENT_APP:-}" ] && set -- "$@" --app "$AGENT_APP"
  [ -n "${AGENT_TITLE:-}" ] && set -- "$@" --title "$AGENT_TITLE"
  [ -n "${AGENT_ID:-}" ] && set -- "$@" --id "$AGENT_ID"
  "$ISKRA_BIN" set-status "$@" >/dev/null 2>&1 || true
  exit 0
fi

# Claude Code runs hooks without a terminal of their own. Then it is that of the nearest process
# above this one that has any.
agent_tty() {
  if (: > /dev/tty) 2>/dev/null; then
    echo /dev/tty
    return
  fi
  pid=$PPID
  while [ "${pid:-0}" -gt 1 ]; do
    read -r ppid tty <<EOF
$(ps -o ppid= -o tty= -p "$pid" 2>/dev/null)
EOF
    if [ -n "$tty" ] && [ -c "/dev/$tty" ]; then
      echo "/dev/$tty"
      return
    fi
    pid=$ppid
  done
}

TTY="$(agent_tty)"
if [ -n "$TTY" ]; then
  case "$STATE" in
    waiting|input|needs_input|prompt|blocked) WIRE_STATE="blocked" ;;
    working|done|error|idle|clear) WIRE_STATE="$STATE" ;;
    *) exit 0 ;;
  esac
  PAYLOAD="state=${WIRE_STATE}"
  if [ -n "${AGENT_ID:-}" ]; then
    case "$AGENT_ID" in
      *[!A-Za-z0-9._/-]*) ;;
      *) PAYLOAD="${PAYLOAD}:id=${AGENT_ID}" ;;
    esac
  fi
  if [ -n "${AGENT_APP:-}" ]; then
    case "$AGENT_APP" in
      *[!A-Za-z0-9._-]*) ;;
      *) PAYLOAD="${PAYLOAD}:app=${AGENT_APP}" ;;
    esac
  fi
  if [ "$WIRE_STATE" = "blocked" ] && [ -n "$KIND" ]; then
    case "$KIND" in
      *[!a-z0-9_-]*) ;;
      *) PAYLOAD="${PAYLOAD}:kind=${KIND}" ;;
    esac
  fi
  if [ -n "${AGENT_TITLE:-}" ] && command -v base64 >/dev/null 2>&1; then
    TITLE_B64="$(printf '%s' "$AGENT_TITLE" | base64 | tr -d '\r\n')"
    PAYLOAD="${PAYLOAD}:title=${TITLE_B64}"
  fi
  if [ -n "$MSG" ] && command -v base64 >/dev/null 2>&1; then
    MSG_B64="$(printf '%s' "$MSG" | base64 | tr -d '\r\n')"
    PAYLOAD="${PAYLOAD}:msg=${MSG_B64}"
  fi
  printf '\033]7501;%s\033\\' "$PAYLOAD" 2>/dev/null > "$TTY" || true
fi
