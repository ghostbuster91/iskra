#!/usr/bin/env sh
# Claude Code PostToolUse hook (Edit|MultiEdit|Write): notify a Neovim running in the same iskra
# tab so loaded buffers reload (`:checktime`) immediately and, when `:IskraFollow` (`vim.g.iskra_follow`)
# is enabled, Neovim opens the edited file, jumps to the changed range, and flashes it briefly
# without stealing iskra pane focus.
#
# Silent and always exits 0: outside iskra, or without the `iskra` binary, it does nothing.

# `iskra` binary to call; the Nix-built plugin pins this to the matching store path.
ISKRA_BIN="${ISKRA_BIN:-iskra}"

if [ -n "${ISKRA_PANE:-}" ] && command -v "$ISKRA_BIN" >/dev/null 2>&1; then
  "$ISKRA_BIN" editor reveal --from-claude-hook >/dev/null 2>&1 || true
else
  cat >/dev/null
fi
exit 0
