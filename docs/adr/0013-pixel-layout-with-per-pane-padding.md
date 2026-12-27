# ADR-0013: Pixel Layout with Per-Pane Padding

- **Status:** Accepted (amends the geometry part of [ADR-0004](0004-mux-domain-and-layout-model.md))
- **Date:** 2026-12-04

## Context

ADR-0004 had the server split a session's grid in **cells**: every pane got a cell `Rect`, and side-by-side panes shared a cell boundary. `window.padding` only padded the outside of the window. Between two panes there was nothing: the left pane's last column touched the right pane's first, with a 1–2 px border drawn on top of both. A line that wrapped at the left pane's edge looked as if it continued into the right pane.

A cell grid can only put whole cells between panes, as tmux does with its one-column divider. That spends ~10 px per split and still can't pad a pane's top or bottom without spending a whole row. kitty, Ghostty and WezTerm instead lay splits out in pixels and give each pane its own padding.

## Decision

The server lays the split tree out in **pixels**, and every pane gets `window.padding` around its grid.

- **`WireViewport`** (`iskra-proto`) replaces `cols`/`rows`/`cell_width_px`/`cell_height_px` in `Attach`, `ResizeViewport` and `SwitchSession`, and `total_cols`/`total_rows` in `LayoutSnapshot`. It holds the window's tiled area in physical pixels (window minus sidebar, tab bar and title bar), the cell size in 1/64 px (font advances are fractional), and `padding_px`.
- **`layout.rs` splits `PxRect`s.** Areas tile the viewport exactly, and split neighbours share an edge. Directional focus, equalize and the popup work on these areas.
- **A pane's grid is whatever fits.** `WireViewport::grid(area)` = ⌊(extent − 2·padding) / cell⌋ on each axis, at least 1×1. That is the PTY size. Leftover pixels go to the right and bottom padding.
- **`PanePlacement` carries `area: PxRect` plus `cols`/`rows`.** The grid starts `padding_px` inside the area. The GUI fills the whole area with the pane's background (so per-pane OSC 11 colours its padding), draws borders on the area's edges, and hit-tests the area (a click in the padding lands on the nearest edge cell).
- **The window has no outer padding of its own.** A single pane looks the same as before; in a split, each pane is padded on every side.
- **Other windows scale.** The layout is in the pixels of the window that sized the session last. A window with a different cell size maps it by `its cell / layout cell` (exactly 1 for the sizing window), so every grid lines up with its own cells (`iskra-gui/src/pane_geom.rs`).
- **Client-less sessions** (`NewSession`, the benchmarks) use `WireViewport::for_grid(cols, rows, w, h)`: no padding, exactly `cols`×`rows`.
- `PROTOCOL_VERSION` 27 → 28.

## Consequences

- Text never touches a split border or a neighbour's text: two panes are `2 × padding` apart (12 px by default), on both axes.
- Each pane loses up to one cell per axis to rounding, as in kitty. Padding `0` gives back the old tightly packed look, but the panes still split in pixels.
- The hot path doesn't change. Layout runs on split, resize and attach, not per frame. The renderer already placed panes at pixel offsets, and those offsets now come from the layout instead of `cell × index`. The pane instance cache also keys on the pane's area.
- When a second window with a different font attaches, it sees the first window's layout scaled. This is the same "last attach sizes the session" rule as before, now in pixels. When a window leaves the session, the daemon lays it out for the most recently used window that still shows it; moving the focus between windows resizes nothing.
- The JSON for `iskra layout --json` changes: panes have `area` (`x`, `y`, `w`, `h` in px) plus `cols`/`rows` instead of a cell `rect`, and the snapshot gains `viewport`. `total_cols`/`total_rows` remain, as the grid of a pane that has the whole viewport.
