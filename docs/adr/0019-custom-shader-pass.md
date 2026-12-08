# ADR-0019: Ghostty-Compatible Custom Shaders over the Focused Pane

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

Ghostty lets a user post-process the terminal with a Shadertoy-style GLSL file
(`custom-shader`). It hands the shader the screen as `iChannel0` and, since 1.2, the cursor
(`iCurrentCursor`, `iPreviousCursor`, `iTimeCursorChange`, …), which is what cursor trails,
glows and the like are built on. A good number of such shaders exist, and people ask for them
by name ([Lantern Cursor](https://github.com/AlexArrufat/ghostty-lantern-cursor)).

iskra differs from Ghostty in three ways that shape the answer:

1. **One surface, many panes.** Ghostty runs a shader per split, each its own surface. iskra draws
   every pane, the sidebar, the tab bar, popups and the palette into one window in one pass.
2. **Draw on demand.** The GUI draws when a frame arrives or state changes, and is otherwise at
   0 Hz. An animated shader needs frames after the cursor has stopped moving.
3. **No C++ in the build.** Ghostty compiles GLSL with glslang and SPIRV-Cross. iskra's only
   shader compiler is naga, which `wgpu` already links.

The options for the shader language were a built-in effect ported to WGSL (one effect, no
mechanism), WGSL files with our own uniforms (no existing shaders run), or Ghostty's GLSL
contract through naga's GLSL frontend.

## Decision

`[shader] path` names a GLSL file with Ghostty's contract: `void mainImage(out vec4, in vec2)`,
`iChannel0`, and Ghostty's uniform names. The GUI compiles it with naga and runs it as a second
pass over **the focused pane only**.

- **The pane is the shader's screen.** `iResolution` is the pane's area (padding included),
  `fragCoord` starts at its top-left corner, `iChannel0` holds the pane as just drawn, and the
  cursor rectangle is in pane pixels. That is what a Ghostty split is, so shaders behave the same
  and never reach into a neighbouring pane or the chrome. Coordinates are y-down and colours are
  what is on screen (no linear blending), which is how Ghostty runs on macOS.
- **Render order.** The scene is still one instance list. With a shader loaded the renderer splits
  it where the focused pane ends: draw up to there, copy the pane's rectangle out of the surface
  texture, draw the shader's output back over that rectangle, then draw the rest (split borders,
  sidebar, tab bar, popups, modals, toasts, title bar) on top. Without a shader the frame is the
  single pass it always was, and the surface is not even configured as a copy source.
- **Uniforms come from the GUI.** `AppCore` already has the cursor, cell metrics, pane geometry,
  focus and theme. `custom_shader::CustomShader` remembers the previous cursor and when it
  changed or the pane gained focus. Nothing is added to the wire and the server is not involved.
  The cursor colour passed is the one on screen (iskra draws the cursor translucent over its
  cell), so shaders that look for the cursor in `iChannel0` find it.
- **Animation is bounded.** After the cursor moves or the pane gains focus, the window keeps
  drawing for `[shader] animation_secs` (default 2 s), one frame per Wayland frame callback, plus
  one last frame after the window closes so nothing is left half-faded. Then it is idle again.
  The frame callback is requested with every draw while a shader is loaded and ignored unless an
  animation is running; input and server frames still present immediately.
- **Errors are the user's to fix.** The file is compiled with the config (startup and every
  reload). A file that does not read, parse, validate or build a pipeline turns the shader off,
  and the reason goes to a toast and stderr with the line number in the user's file. `wgpu`
  errors are caught in an error scope; a shader can never take the window down.
- **Layout is checked, not trusted.** The uniform block is declared twice, in
  `custom_shader_prefix.glsl` and as `custom_shader::Globals`. A test compares naga's member
  offsets with the Rust struct's.

## Consequences

- Shaders written for Ghostty run unchanged when naga accepts them. Of 60 files in two public
  collections, 59 compiled as they are (the other calls a function with the wrong arguments).
  The known gap is `?:` in a global `const` initialiser, which naga does not fold; Lantern Cursor
  needed two lines changed for it, and the adapted copy ships in `contrib/shaders/`.
- Not provided: `iChannel1`–`3`, `iMouse` and `iDate` (zero), several shaders at once, and
  shaders that animate forever (nothing draws once `animation_secs` has passed).
- The pass needs the surface texture as a copy source, which Vulkan offers and the GL fallback
  does not. There the shader is reported as unavailable.
- A loaded shader costs, per drawn frame, one pane-sized texture copy, one pane-sized fragment
  pass and a 4.5 KB uniform upload, and while animating the whole scene is rebuilt at the
  display's rate. All of it is zero without `[shader] path`; keep it that way.
- The cursor's geometry lives in one place (`renderer::cursor_rect`), shared by the cursor's
  quads and the shader's uniforms. If the cursor is ever drawn differently (inverted text, a
  different bar width), the uniforms follow from there.
- Proof: `custom_shader` unit tests (compile, error lines, layout, cursor and focus tracking),
  the headless scenario `a_custom_shader_follows_the_cursor_and_animates_until_it_settles`, and
  the `shader` section of `nix run .#e2e-wayland`, where a probe shader checks on a real GPU
  that the uniforms point at the cursor in `iChannel0`, that the pass follows focus between
  panes, and that frames start and stop with the animation.
