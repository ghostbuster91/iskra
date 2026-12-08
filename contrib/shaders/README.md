# Custom shaders

iskra runs one Ghostty-style custom shader over the focused pane
([ADR-0019](../../docs/adr/0019-custom-shader-pass.md)). Point the config at a GLSL file:

```toml
[shader]
path = "shaders/lantern-cursor.glsl"   # relative to the config file's directory; `~/` works
animation_secs = 2.0                   # keep drawing this long after the cursor moves
```

The file is compiled when the config loads and again on every reload. If it does not compile,
a toast (and stderr) says which line is wrong and the shader stays off.

## Shipped here

| File | What it does |
| :--- | :--- |
| `lantern-cursor.glsl` | [Lantern Cursor](https://github.com/AlexArrufat/ghostty-lantern-cursor) 1.1.0 by Alejandro Arrufat (MIT, `lantern-cursor.LICENSE`): the cursor glides, jumps leave a trail, nearby text lights up and embers rise while you type. Two lines differ from upstream, both marked `iskra:`. Its settings are constants at the top of the file. |

The Nix package installs this directory to `share/iskra/shaders/`.

## Using a shader written for Ghostty

The shader sees the focused pane as its whole screen, the way a Ghostty split is:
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
- **Animation stops.** iskra draws frames for `animation_secs` after the cursor moves or the
  pane gains focus, and none after that. A shader that animates on `iTime` alone (CRT flicker,
  a moving background) freezes between keystrokes.
- **Not provided:** `iChannel1`–`3`, `iMouse` and `iDate` (zero), more than one shader, and a
  `#version` line of your own.
- **The block cursor is translucent**, with the glyph in its normal colour on top, not inverted
  text. `iCurrentCursorColor` is the colour actually on screen.
