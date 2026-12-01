# ADR-0012: GPU-Drawn Client-Side Title Bar

- **Status:** Accepted (amends the decorations note in [ADR-0003](0003-wayland-sctk-wgpu-cosmic-text.md))
- **Date:** 2026-12-01

## Context

ADR-0003 requested server-side decorations (`WindowDecorations::RequestServer`). That gives a native title bar on KDE and other compositors with `xdg-decoration`. GNOME/mutter doesn't implement that protocol, so the window was borderless there. Users had no title bar, no buttons, no drag-to-move and no edge resizing, short of compositor shortcuts.

On compositors without `xdg-decoration`, every Wayland client must decorate itself. The options were:

1. SCTK's `FallbackFrame`: a plain `wl_shm` frame on subsurfaces. It ignores the theme and adds a second, CPU-side rendering path.
2. `sctk-adwaita` (what winit/Alacritty use): Adwaita look, but a large tiny-skia + font dependency stack and also a separate CPU path.
3. Draw it ourselves (as foot, kitty and WezTerm do), on the existing GPU chrome pipeline.

## Decision

Draw the title bar on the GPU as part of iskra's own chrome (option 3).

- **Geometry is pure and tested** (`crates/iskra-gui/src/titlebar.rs`): title bar height, right-aligned close/maximize/minimize buttons (filtered by `xdg_toplevel` `wm_capabilities`), and the invisible 5 px resize band with 14 px diagonal corners.
- **Scene shift, not re-layout.** The shader's uniform carries an `origin` offset. The whole existing scene (panes, tab bar, sidebar, modals, overlays) renders unchanged in *scene space*, shifted below the title bar. The title bar itself is drawn at negative scene y. The pointer handler converts surface y to scene y once, so every existing hitbox keeps working.
- **Interaction goes through `xdg_toplevel`:** drag → `move`, edge → `resize`, double-click → toggle maximize, right-click → `show_window_menu`, button release → minimize / maximize / close (close detaches, like the compositor close). Cursors come from SCTK's `ThemedPointer` (cursor-shape-v1, with an XCursor theme fallback).
- **When it's drawn:** only when the last configure's `decoration_mode` is `Client` (no `xdg-decoration`, or the compositor refused) and the window isn't fullscreen. Resize edges are disabled while maximized and on tiled edges.
- **`window.titlebar` (default `true`, hot-reloaded)** picks the decoration mode to request. `true` requests server-side decorations and falls back to ours. `false` requests client-side decorations and draws no title bar, so KDE & co. drop theirs too. The resize band stays in either case while we own decorations.

## Consequences

- One rendering path; the title bar follows the iskra theme (`tab_bar_*` chrome colors). It doesn't mimic Adwaita, so it won't look exactly like GTK apps on GNOME.
- No shadows or rounded corners: there is no transparent margin around the surface, so the resize band sits inside the window edge.
- Pane content near the window edge loses a few pixels of click area to the resize band. The default 6 px `window.padding` mostly covers it.
- Over panes the pointer is now an I-beam, and an arrow over chrome. Previously the GUI never set a cursor.
- Guardrail: anything new that maps pointer coordinates must use scene y (`surface_y - titlebar_h`), and anything new the renderer draws uses scene coordinates with `vh` = surface height − title bar.
