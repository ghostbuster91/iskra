# iskra — Architecture & Exploration Map

`iskra` is a native Linux GPU-accelerated terminal emulator with built-in persistent multiplexing, built on `libghostty-vt`.

## Goals

- **Single-parse pipeline:** Eliminate VT-in-VT dual parsing (`terminal + tmux`) while keeping persistent, detachable sessions.
- **Clean Kitty keyboard protocol:** Native progressive keyboard enhancement without manual escape-sequence hacks (e.g. `S-Enter` / `C-Enter` workarounds).
- **Native UI chrome:** GPU-rendered floating popups, collapsible sidebars, tab bars, and regex hint overlays instead of ASCII box-drawn cells.
- **Modern OSC & terminal protocol support:** First-class handling of OSC 7, 8, 9/99/777, 52, 133, custom agent-status sequences, focus events, synchronized output (mode 2026), and Kitty graphics.
- **Linux / Wayland / NVIDIA first:** Reliable explicit sync, fractional scaling, Fontconfig/HarfBuzz shaping (ligatures + Nerd Fonts), and full XKB / Polish `AltGr` dead-key / IME support.
- **Workflow-native extensibility:** Clean CLI/IPC for `workmux`, `smart-splits.nvim`, and editor–agent bridges (`claudecode.nvim`), plus optional out-of-band Lua scripting that never touches the hot render loop.

---

## Core Invariant: Single-Parse Client–Server

Traditional setups (`alacritty + tmux`) parse PTY output twice: `tmux` parses bytes into its internal screen state and re-serializes them as ANSI/VT sequences for the outer terminal to parse again. That lossy bridge breaks keyboard negotiation, drops modern sequences, and adds latency.

`iskra` separates **session ownership** from **rendering** without re-serializing VT streams:

```text
                    (structured IPC over Unix socket / SSH)
┌───────────────────────────┐                     ┌──────────────────────────┐
│        iskra-server       │ ── RenderState ───► │        iskra-gui         │
│                           │    cell diffs +     │                          │
│  PTY ──► libghostty-vt    │    image blobs +    │  Wayland/NVIDIA GPU      │
│          (parse ONCE)     │    OSC events       │  Grid + Text Renderer    │
│            │              │                     │                          │
│  KeyEncoder ◄─────────────┼── raw key events ───│  Native UI Chrome:       │
│  (uses live Kitty flags)  │   (key/mods/text/   │  sidebars, popups,       │
│                           │    press/release)   │  tabs, hint overlays     │
│  Sessions / Splits /      │                     └──────────────────────────┘
│  Floating Layers / CLI    │ ◄── iskra ctl ───── (workmux, smart-splits.nvim,
└───────────────────────────┘                      claudecode.nvim, scripts)
```

### Why this structure holds up

1. **Parse once on the server:** Each pane owns one PTY and one `libghostty-vt` `Terminal`. Output bytes are parsed once; clients receive typed dirty-row/cell diffs (`RenderState`), image payloads, and structured OSC events.
2. **Lossless keyboard encoding:** The GUI sends structured key events (physical key, shifted/base layout key, modifiers, UTF-8 text, press/repeat/release) to the server. The server invokes `libghostty-vt`'s `KeyEncoder` directly against the focused pane's live Kitty keyboard protocol stack.
3. **Composable native overlays:** Floating popups (e.g. `workmux dashboard` or `workmux add`) are regular server-managed PTY panes attached to a floating layer, rendered natively by the GUI above the split tree.
4. **Crash isolation:** Because `iskra-gui` owns no PTYs, GUI restarts or compositor crashes never kill running shells, editors, or agents.

---

## Component Boundaries

| Component | Responsibility |
| :--- | :--- |
| **`iskra-proto`** | Versioned framed RPC + streaming contract shared across server, GUI, and CLI. **Control plane:** sessions, tabs/workspaces, split trees, floating layers, focus, resize, send-input, capture, event subscriptions. **Data plane:** incremental `RenderState` diffs, scrollback viewport fetches, Kitty graphics blobs/placements, structured key/mouse/paste events. |
| **`iskra-server`** | Headless multiplexer daemon. Owns PTYs, `libghostty-vt` `Terminal` instances, `KeyEncoder`, OSC event router, session/layout state, `FocusLost`/`FocusGained` emission (`CSI I`/`CSI O`), and the control socket. Completely independent of Wayland/GPU—easy to test headlessly. |
| **`iskra-gui`** | Native Linux GPU client. Handles Wayland windowing, XKB + `AltGr`/IME input, Fontconfig + FreeType + HarfBuzz shaping and glyph atlas, GPU grid/image/UI rendering, native chrome (sidebar, popups, tab bar, regex hint-picker), and Wayland clipboard. |
| **`iskra-cli`** | Thin `iskra ctl` binary speaking `iskra-proto`. Built from day one for automation and integrations (`new-window`, `split`, `focus-pane`, `resize-pane`, `send-text`, `capture`, `popup`, `subscribe`). |
| **`iskra-config`** | Configuration and optional Lua scripting layer. Runs strictly on the **cold control path** (keybind dispatch, layout builders, sidebar/tab formatting, OSC hooks)—never in the per-frame render loop. |

---

## Decided Stack (Root Choices)

- **Language:** **Rust**
  - Links against `libghostty-vt` (stable 1.0 C ABI, e.g. `uzaaft/libghostty-rs` or `pkg-config` against `pkgs.libghostty-vt` in Nix).
  - Server concurrency: single-threaded event loop (`mio` / `tokio::task::LocalSet`) owning `HashMap<PaneId, Pane>`—matching `libghostty-vt`'s `!Send`/`!Sync` handles with zero cross-pane locking.
- **Linux GUI Stack (Option C — Composable Wayland Primitives):**
  - **Windowing & input:** `smithay-client-toolkit` (SCTK) + `xkbcommon` (direct access to physical keycodes, `xkb_compose_table` for Polish `AltGr` dead keys, `wl_keyboard` repeat/release, `wp_fractional_scale`, `zwp_text_input_v3`, and `wl_data_device` clipboard).
  - **GPU renderer:** Custom instanced cell/image/chrome renderer—choosing between **`wgpu`** (Vulkan) and **`glow` (OpenGL ES / EGL)** during Slice 0 on GNOME Wayland + NVIDIA.
  - **Text shaping & glyph atlas:** Choosing between **`cosmic-text`** (pure Rust, fast start) and **`fontconfig` + `freetype` + `harfbuzz`** (exact Linux font matching, Nerd Font fallback, ligature control) during Slice 0.
  - **Native UI chrome:** Minimal GPU-drawn chrome (1–2px pane borders, tab strip, collapsible agent sidebar, floating PTY popup frames with drop shadow/backdrop, and regex hint badges)—no heavy widget framework.

---

## Exploration Topic Tree

With **Rust + SCTK + custom GPU primitives** chosen as the foundation, Slice 0 settles the two remaining low-level sub-choices (`wgpu` vs. `glow`/EGL and text shaping), while the remaining topics can be explored in parallel branches.

### Slice 0 — Low-Level Rendering & Input Sub-Choices

1. **GPU Backend & Text Pipeline Spike (Wayland + NVIDIA on `beast`)**
   - Validate `SCTK` + `wgpu` (Vulkan `PresentMode`) vs. `SCTK` + `glow`/EGL on GNOME Wayland + NVIDIA: zero resize/focus/monitor-wake stalls, crisp fractional scaling, and low idle CPU.
   - Validate `cosmic-text` vs. `fontconfig` + `freetype` + `harfbuzz` with JetBrains Mono Nerd Font ligatures, icon fallback, bold/italic styles, and undercurls.
   - Verify Polish `AltGr` dead keys (`ą ć ę ł ń ó ś ź ż`) + `Shift+Enter` / `Ctrl+Enter` under Kitty keyboard protocol in `nvim`.

### Parallel Exploration Branches

2. **Server–Client State Sync (`RenderState` over IPC)**
   - How `libghostty-vt`'s dirty-row/cell iterators serialize over a Unix socket (framed messages vs. `memfd` shared memory).
   - Backpressure and frame coalescing when a pane floods output, plus on-demand scrollback viewport fetching (avoiding shipping 100k lines on attach).

3. **Input Pipeline & Kitty Keyboard Protocol**
   - Mapping `SCTK` / `xkbcommon` events (`key`, `mods`, `shifted_key`, `base_layout_key`, `text`, press/repeat/release) into `libghostty-vt`'s `KeyEncoder`.
   - Handling `xkb_compose_table` dead-key composition, multiplexer keybind interception (e.g. `M-Arrows`, `M-1..0`), and boundary-passing for `smart-splits.nvim`.

4. **Multiplexer Domain Model & `workmux` Compatibility**
   - Data model for `Session → Workspace/Tab → SplitTree`, plus `FloatingLayer` (modal popups) and `PinnedDock` (persistent sidebar).
   - Audit `raine/workmux`'s `Multiplexer` trait to ensure `iskra ctl` covers every primitive needed for a first-class `workmux` backend, plus `smart-splits.nvim` and `claudecode.nvim` focus hooks.

5. **Modern OSC & Protocol Map**
   - Define where each sequence terminates (server vs. GUI) for v1:
     - **Server-handled:** `OSC 7` (cwd), `OSC 133` (prompt/command marks), custom agent-status protocol (e.g. `OSC 7501` or equivalent).
     - **Forwarded to GUI:** `OSC 52` (Wayland clipboard), `OSC 8` (clickable hyperlinks), `OSC 9`/`99`/`777` (desktop notifications / progress indicators), Kitty graphics placements, `FocusLost`/`FocusGained` routing to focused panes.

6. **Native UI Chrome & Text Overlays**
   - GPU-rendered chrome layout: sidebar rows (sessions, workspaces, live agent status), floating popup frames (modal PTY vs. native command palette), and regex hint badges (replacing `tmux-thumbs`, including custom patterns like Nix `sha256` hashes).

7. **Extensibility & Configuration Boundary**
   - Static config (TOML/KDL) vs. embedded Lua (`mlua` / LuaJIT) on the control plane, hot-reload semantics, and strict separation from rendering.

---

## Vertical Slice Build Order

Build in thin end-to-end slices so `iskra` can be dogfooded early:

1. **Slice 0 — Single-pane spike:** Local PTY + `libghostty-vt` + chosen Wayland/GPU renderer in a single process (similar to `ghostling`). Prove `nvim`, JetBrains Mono Nerd Font ligatures, Polish `AltGr`, Kitty keyboard (`S-Enter` without hacks), and smooth rendering on Wayland + NVIDIA.
2. **Slice 1 — Split daemon & GUI:** Introduce `iskra-proto`, move PTY + `libghostty-vt` into `iskra-server`, stream dirty `RenderState` diffs to `iskra-gui`, and verify detach/reattach with zero dual parsing.
3. **Slice 2 — Multiplexing & CLI:** Sessions, tabs, split tree, `FocusLost`/`FocusGained`, and `iskra ctl`—wire up `smart-splits.nvim` and a `workmux` backend.
4. **Slice 3 — Native UI, OSCs & Scripting:** Floating popups, native sidebar, modern OSCs (7/8/52/133/notifications), regex hint overlay, and Lua config/hooks.
