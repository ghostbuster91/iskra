#!/usr/bin/env sh
# Generic hook script to report AI agent status (`working`, `waiting`, `done`, `error`, `idle`)
# back to `iskra-server` so the GPU sidebar, bottom tab pills, and `iskra wait` update live.
#
# Usage in Claude Code / Codex / Gemini hooks:
#   agent-status.sh working "running tests"
#   agent-status.sh waiting "needs approval"
#   agent-status.sh done
#   agent-status.sh idle
#
# Prefers `iskra set-status` over Unix IPC when `$ISKRA_PANE` is set; falls back to emitting
# `OSC 7501;<state>;<message> BEL` directly to `/dev/tty` when invoked inside a PTY.

STATE="${1:-idle}"
MSG="${2:-}"

if [ -n "${ISKRA_PANE:-}" ] && command -v iskra >/dev/null 2>&1; then
  if [ -n "$MSG" ]; then
    iskra set-status "$STATE" --pane "$ISKRA_PANE" --message "$MSG" >/dev/null 2>&1 || true
  else
    iskra set-status "$STATE" --pane "$ISKRA_PANE" >/dev/null 2>&1 || true
  fi
  exit 0
fi

if [ -w /dev/tty ]; then
  if [ -n "$MSG" ]; then
    printf '\033]7501;%s;%s\007' "$STATE" "$MSG" > /dev/tty 2>/dev/null || true
  else
    printf '\033]7501;%s\007' "$STATE" > /dev/tty 2>/dev/null || true
  fi
fi
