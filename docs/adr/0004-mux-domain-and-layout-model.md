# ADR-0004: Multiplexer Domain Model, Split Tree, Focus Routing, and Floating Layer

- **Status:** Accepted
- **Date:** 2026-11-26

## Context

Slice 1 established a 1-session = 1-pane daemon. To replace `tmux` and support `workmux`, `smart-splits.nvim`, `claudecode.nvim`, and `focus-dim.lua`, `iskra-server` needs a clean, deterministic multiplexing domain model that:
- Organizes panes into named **Sessions**, sparse stable **Tabs/Windows** (1-based slots, `0`→`10`, never renumbered on close), and binary **Split Trees** (`H`/`V` with ratios).
- Supports a modal **Floating Layer** for popups (`workmux dashboard`, `workmux add`) without mutating the underlying split tree.
- Routes `FocusLost`/`FocusGained` (`CSI I`/`CSI O`) automatically whenever pane focus changes.
- Injects pane/session metadata into spawned PTY environments so CLI tools know where they are running.

## Decision

1. **Hierarchy:**
   - `Session { id, name, tabs: Vec<Tab>, active_tab_idx, floating: Option<FloatingPane>, viewport }`
   - `Tab { id, slot, name, tree: SplitNode, active_pane: PaneId }` — tabs are kept sorted by ascending `slot` (`1..=N`, sparse). `SelectTab { index, create_if_missing: true }` creates only the requested slot if absent; `NewTab` allocates the lowest free slot `>= 1`; closing a tab never renumbers remaining slots.
   - *Amended 2026-12-17: closing a tab now renumbers the session's remaining tabs to `1..=N`, in their order, and emits `TabMoved` for each one whose slot changed, as `tmux`'s `renumber-windows` does. `[terminal] renumber_tabs = false` (`ServerSettings` / `WireServerConfig`, `PROTOCOL_VERSION` 46 → 47) keeps the slots stable as described above. Slots stay sparse otherwise: `SelectTab` and `MoveTab` can still leave gaps, and a tab's `TabId` (`ISKRA_TAB`) never changes.*
   - `SplitNode` is a pure algebraic binary tree (`Leaf(PaneId)` | `Split { axis, ratio, first, second }`) in `crates/iskra-server/src/layout.rs`, with ratios clamped to `[0.1, 0.9]`.
2. **Axis Naming Convention:**
   - `SplitAxis::Horizontal` splits **left/right** (matching `tmux split-window -h` and `workmux`'s `split: horizontal`).
   - `SplitAxis::Vertical` splits **top/bottom** (matching `tmux split-window -v` and `workmux`'s `split: vertical`).
3. **Server-Owned Geometry (`LayoutSnapshot`):**
   - *Amended by [ADR-0013](0013-pixel-layout-with-per-pane-padding.md): the split tree is now laid out in pixels, with per-pane padding; the server still owns all geometry.*
   - `iskra-server` computes exact non-overlapping cell `Rect { x, y, cols, rows }` for every visible tiled pane plus the centered floating popup rect (when open), resizes each pane's `libghostty-vt::Terminal` and PTY (`TIOCSWINSZ`), and broadcasts `ServerMsg::LayoutUpdate(LayoutSnapshot)` to attached clients.
   - Directional focus (`FocusDirection`) uses shared-edge geometry with maximal overlap—returning `FocusMoved { moved: false, .. }` at viewport edges so `smart-splits.nvim` knows when to wrap or hand off.
4. **Focus Event Routing:**
   - Every focus transition (split, tab switch, directional move, popup open/close, pane exit, or outer window focus change) emits `FocusLost` (`\x1b[O`) to the previously focused pane and `FocusGained` (`\x1b[I`) to the newly focused pane when DEC mode 1004 is enabled.
5. **PTY Environment Injection:**
   - Every spawned PTY receives `ISKRA_SOCKET`, `ISKRA_SESSION`, `ISKRA_PANE`, and (for tiled panes) `ISKRA_TAB`. `iskra` CLI commands default to these variables when invoked inside a pane.
   - *Amended 2026-12-26: `close-tab`, `rename-tab`, `move-tab` and `equalize` did not; they took the active tab. A bare number given to `close-tab` was a tab id and is now a slot; `--tab` takes an id, and the server refuses one from another session than the one named. The server also refuses a relative `cwd` for a new pane, since the CLI makes it absolute.*
6. **Floating Popup Layer:**
   - `OpenPopup` spawns a regular server-managed PTY pane sized to `(width_pct%, height_pct%)` centered over the viewport. While open, it owns focus; when its process exits or `ClosePopup` is sent, focus automatically returns to the active tab's underlying pane.

## Consequences

- **Pros:**
  - `SplitNode` is 100% pure and unit-tested independently of PTYs, sockets, or GPU.
  - Multi-pane rendering in `iskra-gui` becomes a thin consumer of `LayoutSnapshot.panes` + per-pane `Frame`s.
  - `workmux` layouts (`nvim` left 50%, agent top-right, shell bottom-right) and floating popups (`workmux dashboard`/`add`) map 1:1 onto first-class server primitives.
- **Tradeoffs:**
  - Floating layer currently holds at most one active modal popup per session (opening a second replaces the first), matching `tmux display-popup` semantics and keeping focus restoration unambiguous.
  - `PROTOCOL_VERSION` bumped to `2` for the `LayoutSnapshot` and multiplexing control messages.
