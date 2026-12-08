# Custom shaders

iskra runs one Ghostty-style custom shader over the focused pane, or over the whole window
([ADR-0019](../../docs/adr/0019-custom-shader-pass.md)). Point the config at a GLSL file:

```toml
[shader]
path = "shaders/lantern-cursor.glsl"   # relative to the config file's directory; `~/` works
scope = "pane"                         # "pane": the focused pane; "window": everything
animation = "cursor"                   # "cursor" | "focused" | "always", see below
animation_secs = 2.0                   # "cursor": keep drawing this long after the cursor moves
# max_fps = 60                         # most animation frames per second; 0 follows the display
```

| `animation` | The window draws frames for the shader |
| :--- | :--- |
| `"cursor"` | for `animation_secs` after the cursor moves or focus changes, and is idle otherwise. Right for cursor effects. |
| `"focused"` | as `"cursor"`, and all the time while the window has keyboard focus. |
| `"always"` | all the time while the window is visible. |

`"focused"` and `"always"` are for shaders that move on their own (CRT flicker, animated
backgrounds); they keep the GPU busy for as long as they apply. Such shaders are usually
written for a whole screen, so pair them with `scope = "window"`.

Without `max_fps`, the animation after a cursor move runs at the display's rate, and
`"focused"` / `"always"` are held to 60 frames per second. Setting it applies to every mode.

The file is compiled when the config loads and again on every reload. If it does not compile,
a toast (and stderr) says which line is wrong and the shader stays off.

## Shipped here

| File | What it does |
| :--- | :--- |
| `lantern-cursor.glsl` | [Lantern Cursor](https://github.com/AlexArrufat/ghostty-lantern-cursor) 1.1.0 by Alejandro Arrufat (MIT, `lantern-cursor.LICENSE`): the cursor glides, jumps leave a trail, nearby text lights up and embers rise while you type. Two lines differ from upstream, both marked `iskra:`. Its settings are constants at the top of the file. |

The Nix package installs this directory to `share/iskra/shaders/`.

## Using a shader written for Ghostty

The shader sees its scope (the focused pane, the way a Ghostty split is, or the window) as
its whole screen:
`mainImage(out vec4 fragColor, in vec2 fragCoord)`, `iChannel0`, `iResolution`, `iTime`,
`iCurrentCursor`, `iPreviousCursor`, `iCurrentCursorColor`, `iPreviousCursorColor`,
`iCurrentCursorStyle`, `iCursorVisible`, `iTimeCursorChange`, `iTimeFocus`, `iFocus`,
`iBackgroundColor`, `iForegroundColor`, `iCursorColor`, `iCursorText`, `iPalette` and the
selection colours are all there.

Things to know:

- **y grows down and colours are sRGB**, as in Ghostty on macOS. If a shader ships a macOS and
  a Linux variant (or `Y_UP` / `LINEAR_BLENDING` switches), take the macOS one.
- **The compiler is naga, not glslang.** Most shaders compile as they are. The known gap: a
  `?:` in a global `const` initialiser (`const float A = FLAG ? 1.0 : 2.0;`) is rejected as
  "Unexpected runtime-expression". Write the value out, or make it a `#define`.
- **Animation stops by default.** iskra draws frames for `animation_secs` after the cursor
  moves or the pane gains focus, and none after that. A shader that animates on `iTime` alone
  freezes between keystrokes unless `animation` is `"focused"` or `"always"`.
- **`iChannel0` is opaque.** A shader that finds the background through the alpha of
  `iChannel0` may not look as it does in Ghostty; compare against `iBackgroundColor` instead.
- **Not provided:** `iChannel1`–`3`, `iMouse` and `iDate` (zero), more than one shader, and a
  `#version` line of your own.
- **The block cursor is translucent**, with the glyph in its normal colour on top, not inverted
  text. `iCurrentCursorColor` is the colour actually on screen.
