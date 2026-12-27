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
pass over **the focused pane**, or over the whole window when asked.

- **The pane is the shader's screen** (`scope = "pane"`, the default). `iResolution` is the
  pane's area (padding included), `fragCoord` starts at its top-left corner, `iChannel0` holds
  the pane as just drawn, and the cursor rectangle is in pane pixels. That is what a Ghostty
  split is, so shaders behave the same and never reach into a neighbouring pane or the chrome.
  Coordinates are y-down and colours are what is on screen (no linear blending), which is how
  Ghostty runs on macOS. When focus moves to another pane the shader starts afresh there: a
  cursor measured from one pane's corner did not come from another pane's.
- **Or the window is** (`scope = "window"`), for effects meant for a whole screen (CRT, bloom,
  backgrounds), which over one pane of a split would look like a mistake. The same contract with
  the window as the screen, chrome included, and the cursor in window pixels, so it glides
  from pane to pane. A shader per pane, the closest to Ghostty's splits, was not built: it
  costs a copy and a pass per pane and nothing has asked for it.
- **Render order.** The scene is still one instance list. With a shader loaded the renderer splits
  it where the shader's target ends: draw up to there, copy the target's rectangle out of the
  surface texture, draw the shader's output back over that rectangle, then draw the rest on top.
  Over a pane the rest is the split borders, sidebar, tab bar, popups, modals, toasts and title
  bar; over the window there is no rest. Without a shader the frame is the single pass it
  always was, and the surface is not even configured as a copy source.
  A pane can reach past the window, when a larger one gave the session its size: the uniforms are
  those of the whole pane, and what is on the surface is copied and drawn. A target the pass cannot
  run over is drawn without it, and then nothing animates either.
- **Uniforms come from the GUI.** `AppCore` already has the cursor, cell metrics, pane geometry,
  focus and theme. `custom_shader::CustomShader` remembers the previous cursor and when it
  changed or the pane gained focus. Nothing is added to the wire and the server is not involved.
  The cursor colour passed is the one on screen (that of an unfocused pane is translucent over its
  cell), so shaders that look for the cursor in `iChannel0` find it.
- **Animation is bounded by default.** With `animation = "cursor"`, after the cursor moves or
  the pane gains focus the window keeps drawing for `animation_secs` (default 2 s), plus one
  last frame after that so nothing is left half-faded. Then it is idle again. `"focused"`
  also draws all the time while the window has keyboard focus, and `"always"` all the time,
  for shaders that move on `iTime` alone. Those two are opt-in because they end the 0 Hz idle.
- **Frame callbacks step it, `max_fps` holds it back.** A frame callback is requested with every
  draw while a shader is loaded and ignored unless an animation is running, so a hidden window
  draws nothing in any mode. When the callback comes sooner than `max_fps` allows,
  the frame waits on a timer. Only frames drawn for the animation alone are paced; input and
  server frames still present immediately. Unset, `max_fps` follows the display for
  `"cursor"`, whose bursts are short and where a glide at half a fast display's rate is the
  thing a user would see, and is 60 for `"focused"` and `"always"`, which never stop.
- **An animation frame replays the scene.** When nothing but the shader's clock has changed,
  the GUI does not build the scene again: `GpuRenderer::replay_scene` uploads the uniforms and
  draws the instances, atlas and images already on the GPU. `AppCore` tells the two apart with
  `shader_frame_pending` next to `needs_redraw`: anything that changes what is on screen sets
  `needs_redraw` and gets a full frame, as it always did.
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
- Not provided: `iChannel1`–`3`, `iMouse` and `iDate` (zero), and several shaders at once.
  A shader that draws on `iTime` alone freezes between keystrokes unless `animation` is
  `"focused"` or `"always"`.
- `iChannel0` is opaque. Two shaders that draw all the time were run over the window, a CRT
  (`bettercrt`) and an animated background (`starfield`), and both look as intended. For the
  rest, compiling is all that was checked, and one that tells text from background by the
  alpha of `iChannel0` would not find any.
- `iTime` is an `f32`. The clock restarts between animations to keep its precision, which
  `"always"` never allows, so after many hours it gets coarse there, as it does in Ghostty.
- The pass needs the surface texture as a copy source, which Vulkan offers and the GL fallback
  does not. There the shader is reported as unavailable.
- A loaded shader costs, per drawn frame, one texture copy and one fragment pass the size of
  its target and a 4.5 KB uniform upload. A frame of the animation costs that plus drawing the
  instances again, and no CPU scene build: under headless sway with lavapipe and a debug build,
  about 4 ms against 13–17 ms for a full frame. All of it is zero without `[shader] path`;
  keep it that way.
- The replay is only right while every visible change sets `needs_redraw`. That was already
  what drawing on demand rests on; a change that forgets it now also shows as a stale frame
  under an animating shader.
- The cursor's geometry lives in one place (`renderer::cursor_rect`), shared by the cursor's
  quads and the shader's uniforms. If the cursor is ever drawn differently (inverted text, a
  different bar width), the uniforms follow from there.
- Proof: `custom_shader` unit tests (compile, error lines, layout, cursor and focus tracking,
  animation modes, the frame-rate cap), the headless scenarios
  `a_custom_shader_follows_the_cursor_and_animates_until_it_settles` and
  `a_window_shader_sees_the_cursor_across_panes_and_keeps_to_its_frame_rate`, and the `shader`
  section of `nix run .#e2e-wayland`, where a probe shader checks on a real GPU that the
  uniforms point at the cursor in `iChannel0` over a pane and over the window, that the pass
  follows focus between panes, and that frames start and stop as each animation mode says.
