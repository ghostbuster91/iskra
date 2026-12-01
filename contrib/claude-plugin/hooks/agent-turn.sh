#!/usr/bin/env sh
# Claude Code UserPromptSubmit / Stop hook: report agent turns to iskra (the side channel of the
# Agent Turn Protocol, OSC 7502). `UserPromptSubmit` marks where the turn starts, so the prompt
# jump keys stop there; `Stop` records the reply, so copy mode `y`, `iskra capture --last-turn`
# and `iskra send --from-last-turn` get clean text instead of TUI output.
#
# Silent and always exits 0: outside iskra, or without the `iskra` binary, it does nothing.

# `iskra` binary to call; the Nix-built plugin pins this to the matching store path.
ISKRA_BIN="${ISKRA_BIN:-iskra}"

if [ -n "${ISKRA_PANE:-}" ] && command -v "$ISKRA_BIN" >/dev/null 2>&1; then
  "$ISKRA_BIN" set-turn --from-claude-hook >/dev/null 2>&1 || true
else
  cat >/dev/null
fi
exit 0
