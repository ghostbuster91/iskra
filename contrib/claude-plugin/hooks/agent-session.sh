#!/usr/bin/env sh
# Claude Code SessionStart / SessionEnd hook: tell iskra which conversation runs in this pane
# (`iskra set-agent-session --from-claude-hook` reads the hook JSON from stdin). This is what
# `iskra fork`, `iskra review` and `iskra handoff` act on.
#
# Silent and always exits 0: outside iskra, or without the `iskra` binary, it does nothing.

# `iskra` binary to call; the Nix-built plugin pins this to the matching store path.
ISKRA_BIN="${ISKRA_BIN:-iskra}"

if [ -n "${ISKRA_PANE:-}" ] && command -v "$ISKRA_BIN" >/dev/null 2>&1; then
  "$ISKRA_BIN" set-agent-session --from-claude-hook >/dev/null 2>&1 || true
else
  cat >/dev/null
fi
exit 0
