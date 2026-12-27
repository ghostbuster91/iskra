# ADR-0020: Pane Focus/Resize Keys Pass Through to Listed Programs, Decided on the Server

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

iskra binds `Alt+Arrows` (move focus) and `Ctrl+Arrows` (resize) directly, without the leader,
like the common tmux setup. That tmux setup is usually vim-aware: `is_vim` checks the pane's
foreground program and, for Vim/Neovim, sends the key on so the editor moves between its own
splits (`vim-tmux-navigator`, `smart-splits.nvim`) and hands back to tmux at its edge. In iskra
the GUI took those keys before any pane saw them, so Neovim's split navigation on the same keys
could not work.

Two facts constrain where the decision is made:

1. **Freshness.** The program in a pane changes whenever the user starts or quits Neovim. The
   GUI's copy (`PanePlacement::process`) is only refreshed with layout snapshots, so it is often
   stale. Only the server, which owns the PTY, can read the foreground process group
   (`tcgetpgrp` + `/proc/<pgid>/comm`) at the moment the key arrives.
2. **Configuration.** Key bindings live in the GUI's config, and a GUI config reload is not sent
   to the server.

## Decision

- `[keys] passthrough = ["nvim", …]` (GUI config, empty by default) names the programs.
- When a **direct** (non-leader) binding resolves to a pane focus or resize action and the list is
  non-empty, the GUI attaches the key and the list to the request: `FocusDirection` and
  `ResizePane` carry `passthrough: Option<WirePassthrough { key, programs }>`.
- The server reads the target pane's foreground process name and, if it is listed (`.x-wrapped`
  counts as `x`, for Nix `wrapProgram` binaries), writes the key to the pane through the same
  encoder as `KeyInput` and does nothing else. `FocusMoved` gains `forwarded: true` so the GUI does
  not treat it as "no pane that way" (which would focus the sidebar).
  *(Amended 2026-12-27: when the leader of the foreground process group is not listed, the other
  processes of that group count too, found from the pane's shell down: an editor that `git` or a
  script runs, or one at the end of a pipe. A shell at its prompt is the leader itself, and costs
  no search.)*
- Leader bindings and CLI requests (`iskra focus`, `iskra resize`) never pass through: they are
  how the editor hands focus back to iskra at its edge.
- When such a CLI request finds no pane that way, the server tells the window used last on the
  session (`ServerMsg::FocusEdge`, v38), which focuses the sidebar if it is open on that side.

`PROTOCOL_VERSION` 33 → 34.

## Consequences

- One round trip, no extra latency: the key travels with the request it would have caused, and the
  check is two syscalls and a small `/proc` read, only for requests that carry a passthrough key.
  No polling of foreground processes.
- Without an editor-side mapping that calls `iskra focus` at its edge, a listed program keeps the
  keys; that is why the list is empty by default. `contrib/nvim/smart-splits-iskra.lua`
  (`keys = "arrows"`) provides the mapping.
- Matching is by process name, so a program reached through `ssh` is not detected (as with
  tmux's `is_vim`).
- The mechanism generalises: other GUI-bound keys could carry a passthrough the same way if a
  program needs them.
