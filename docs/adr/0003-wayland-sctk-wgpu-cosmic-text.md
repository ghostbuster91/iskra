# ADR-0003: Native Wayland GUI Stack: SCTK, `wgpu`, `cosmic-text`, and Minimal GPU Chrome

- **Status:** Accepted
- **Date:** 2026-11-26

## Context

We evaluated three Rust Linux GUI stacks for `iskra-gui`:
- **Option A:** `gtk4-rs` + `GtkGLArea` (OpenGL)
- **Option B:** `gpui` (Zed's GPU UI framework)
- **Option C:** Raw composable Wayland + GPU primitives (`smithay-client-toolkit` + `xkbcommon` + `wgpu` + `cosmic-text`)

Key requirements:
- Compositor-agnostic Linux Wayland support (must work on GNOME, Niri, Hyprland, Sway, KDE, etc. without GTK/GNOME dependencies).
- Rock-solid NVIDIA + Wayland performance with minimal typing latency.
- Lossless Kitty keyboard protocol + Polish `AltGr` dead keys (`ą ć ę ł ń ó ś ź ż`).
- Programming ligatures (JetBrains Mono Nerd Font) and native pixel-resolution UI chrome (thin borders, sidebars, floating PTY popups, regex hint overlays).

## Decision

Adopt **Option C** with a minimal custom instanced GPU pipeline:

1. **Wayland & Input:** `smithay-client-toolkit` (`calloop` feature) + `wayland-backend` (`client_system` feature for C `wl_display` / `wl_surface` pointers) + `xkbcommon`.
   - Evdev scancodes (`raw_code`) map directly to W3C / `GhosttyKey` physical keys.
   - `WindowDecorations::RequestServer` keeps the window clean on tiling compositors. GNOME Mutter has no `xdg-decoration`, so there iskra draws its own title bar ([ADR-0012](0012-client-side-title-bar.md)).
   - *Amended 2026-12-28:* on an output scaled by a fraction (125 %, 150 %) the window is drawn at the output's own pixels: `wp_fractional_scale_v1` tells the scale and `wp_viewport` fits the buffer to the window. Both come with SCTK. Where the compositor lacks either of them, the scale is a whole number (`wl_surface.set_buffer_scale`) and the compositor scales the window down. `AppCore` holds the scale as `platform::Scale`, in the protocol's 120ths, and everything past the pointer's position and the window's size is in device pixels.
2. **GPU Renderer:** `wgpu` (Vulkan, with GL tried only when Vulkan has no hardware adapter) with a single unified instanced WGSL shader (`shader.wgsl`) rendering solid quads, monochrome alpha glyphs, color emoji glyphs, rounded SDF overlay cards, and wavy undercurls.
   *Amended 2026-12-26:* a GPU reset does not end the window. `GpuRenderer::is_lost` says the device is gone; the window drops the renderer, tries once a second to make a new one, redraws the glyph atlas and asks the server for the images again (`ClientMsg::ResendImages`). A custom shader ([ADR-0019](0019-custom-shader-pass.md)) stays off until the config is reloaded, because it may be what hung the GPU.
3. **Text Shaping & Atlas:** `cosmic-text` (`Shaping::Advanced`) for Fontdb discovery, `rustybuzz` ligature shaping, and `swash` rasterization into a shelf-packed 2048×2048 RGBA8 atlas.
4. **Native UI Chrome:** Drawn directly as GPU quads/overlays above pane viewports—floating popups (e.g. `workmux dashboard`/`add`) will be normal server-managed PTY panes rendered in a floating layer rather than requiring a heavyweight desktop widget toolkit.

## Empirical Guardrails (from Slice 0 on GNOME Wayland + NVIDIA)

These concrete behaviors were validated on hardware and **must not regress**:

1. **Do not duplicate Wayland `wl_surface.frame()` gating alongside `wgpu` Vulkan WSI.** Vulkan's Wayland swapchain manages surface commits and frame pacing internally. Queueing separate SCTK `frame` callbacks without synchronizing with `vkQueuePresentKHR` caused noticeable keyboard input delay. Instead, coalesce events per `calloop` dispatch, render once immediately if dirty, and flush `conn.flush()`.
2. **Swapchain low-latency settings:** Prefer `PresentMode::Mailbox` (falling back to `Fifo`), `desired_maximum_frame_latency = 2` (triple-buffered; `1` caused 10–15.6ms `get_current_texture()` stalls on NVIDIA Vulkan + GNOME Wayland, whereas `2` dropped acquire time to `0.04ms` avg), `PowerPreference::HighPerformance`, and a non-sRGB swapchain format so terminal theme hex colors match Alacritty/Ghostty directly.
3. **Per-row shaping cache & incremental atlas uploads:** Never re-shape unchanged rows or re-upload the full 16 MiB atlas on every frame. `TextEngine` caches shaped glyphs per row (reusing a scratch `Buffer`) and uploads only the newly written horizontal pixel band (`AtlasDirtyBand`).
4. **Explicit drop ordering:** Always drop `GpuRenderer` (`wgpu::Surface`) before dropping `Window` (`wl_surface`).
5. **NixOS runtime library wrapping:** Wrap `iskra-gui` with `LD_LIBRARY_PATH` containing `wayland`, `libxkbcommon`, `vulkan-loader`, and `libGL` (`libglvnd`) for `dlopen` compatibility outside `nix develop`.

## Consequences

- **Pros:**
  - Zero GNOME/GTK dependency; runs on any Wayland compositor.
  - Sub-frame typing responsiveness validated on GNOME Wayland + NVIDIA.
  - Small, understandable codebase (~1,000 lines for the full GPU frontend) with complete control over shaders, overlays, and future Kitty graphics compositing.
- **Tradeoffs:**
  - Wayland-only (no X11 backend).
  - Any future non-PTY native UI controls (tab bar, sidebar list, command palette) are drawn directly via our instanced GPU primitives rather than prebuilt toolkit widgets.
  - `cosmic-text` can later be swapped behind `TextEngine` for direct `fontconfig` + `freetype` + `harfbuzz` if finer Linux font-matching or subpixel rendering control is ever needed.
