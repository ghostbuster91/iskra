# iskra — Performance & Latency Optimizations

This document tracks the core engineering optimizations that keep `iskra`'s key-to-photon latency and heavy TUI scroll throughput fast, along with the empirical invariants we must not regress.

See also:
- [docs/architecture.md](architecture.md) — crate map and core single-parse architecture
- [ADR-0001](adr/0001-single-parse-client-server.md) — single-parse client–server invariant
- [ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md) — Wayland + Vulkan/wgpu + `cosmic-text` latency guardrails

---

## Measured Pipeline Numbers (`beast`, 220×68 viewport)

Recorded with `nix run .#bench` (headless CPU + IPC + PTY + shaping pipeline) and `ISKRA_DEBUG_RENDER=1` (live GNOME Wayland + NVIDIA GTX 1060):

| Stage / Benchmark | p50 | Notes |
| :--- | ---: | :--- |
| `server_key_to_frame_single_char` | **38.0 µs** | Full 1-char `KeyInput` → PTY echo → `libghostty-vt` → IPC decode → `apply_dirty_rows` → 68-row `TextEngine` shape (**0.038 ms**) |
| `vt_write_telescope_full` | **67.1 µs** | 23.6 KB Telescope ANSI frame parsed by `libghostty-vt` |
| `vt_snapshot_dirty_sparse` | **16.1 µs** | 3/68 dirty rows extracted via batched FFI |
| `vt_snapshot_dirty_full` | **481.0 µs** | 66/68 dirty rows extracted (down from 1,165.9 µs) |
| `ipc_wire_encode_telescope` | **399.5 µs** | **18.6 KB wire** vs 23.6 KB raw ANSI (down from 107.2 KB / 938.0 µs) |
| `ipc_wire_decode_apply` | **396.1 µs** | Wire decode + `apply_dirty_rows` + dirty-row metadata update (down from 711.9 µs) |
| `text_shape_row_cache_hit` | **28.6 µs** | 68/68 rows cached using precomputed `Frame::row_hash` (down from 320.9 µs) |
| `text_shape_vertical_scroll` | **28.5 µs** | Content-addressed `Ctrl+d` half-page scroll reuse (down from 323.1 µs) |
| `text_shape_telescope_split_scroll` | **165.4 µs** | 100% row-cache misses, `fast=704 hb=0` (down from 470.8 µs) |
| Live GPU surface acquire (`Mailbox`) | **~0.04 ms** | Triple-buffered (`desired_maximum_frame_latency = 2`, down from 10–15.6 ms stalls) |

---

## Core Optimizations by Pipeline Stage

### 1. Architecture & Event Loop (`iskra-server`, `iskra-gui`)

- **Single-parse client–server ([ADR-0001](adr/0001-single-parse-client-server.md)):** PTY bytes are parsed **once** inside `iskra-server` by `libghostty-vt`. Terminal queries (`DA1`/`DA2`/`DA3`, `XTVERSION`, `CSI ? 996 n`, size reports, OSC 7/8/9/52/133/777) are handled directly on the server with zero client round-trip.
- **Single-threaded zero-lock `calloop` daemon (`crates/iskra-server/src/server.rs`):** All PTY master fds, `libghostty-vt` terminals, layout state, and Unix domain sockets run on one epoll loop with zero mutexes and zero cross-thread hops.
- **Zero-timer immediate flush on input + display-rate burst pacing:** Keystrokes, mouse input, paste, and idle→active output flush immediately on the same event-loop turn (**0 ms delay**, **37.1 µs** key-to-frame p50). During sustained high-volume PTY floods (where `Mailbox` otherwise acks frames at 770–1,458 fps), `iskra-server` caps consecutive unprompted broadcasts per session to 90% of the refresh period of the fastest display reported by an attached GUI (`ClientMsg::DisplayRefresh`, from the `wl_output` current mode of every output the window overlaps; e.g. 15 ms at 60 Hz, 6.25 ms at 144 Hz), clamped to 4–33 ms. Sessions with any non-reporting client (CLI, headless bench) keep the 4 ms (~250 fps) cap. Snapshots the display could never show are no longer taken on the single server thread that also parses PTY output (the idea comes from Alacritty, which draws at most once per vblank). Any final dirty frame is still flushed immediately on pane exit. Output nobody typed for also waits for a **0.5 ms quiet period** (`OUTPUT_SETTLE`, from foot's `delayed-render-lower`) before its frame is built. A screen update split across several writes (erase, then redraw) therefore ships as one frame instead of flashing a half-drawn one. The wait is capped at one frame interval since the first unsent output, and is skipped for input echo (`immediate_flush_requested`) and for output that ends a DEC 2026 synchronized update.
- **Chunked read-and-parse PTY ingestion (from foot):** `handle_pty_readable` reads 64 KiB per `read(2)` straight into the reusable buffer (no stack bounce) and runs `vt_write` on each chunk immediately, up to 256 KiB per wakeup. Before, it gathered up to 256 KiB and only then parsed. The program writing can refill the PTY while the previous chunk is parsed, and each chunk is parsed while still in cache. Headless `vtebench` A/B (`beast`, 120×48, 3 interleaved rounds, p50): `scrolling_fullscreen` −27%, `cursor_motion` −20%, `light_cells` −17%, `dense_cells` −16%, `scrolling` −15%, `unicode` −14%, `scrolling_*region` −9…−11%. The headless table below predates this change.
- **1-in-flight `FrameAck` backpressure pacing:** Each attached client allows at most one unacknowledged `WireFrameUpdate` in flight (50 ms safety fallback). Under heavy TUI bursts (e.g. Neovim Telescope scrolling), intermediate frames coalesce cleanly in `libghostty-vt` instead of queuing stale frames on the socket.
- **DEC Mode 2026 synchronized output deferral:** While an application brackets a redraw with `CSI ? 2026 h` … `CSI ? 2026 l`, `iskra-server` defers frame snapshotting (up to a 32 ms watchdog timeout, checked with a 4 ms epoll wakeup while deferred) so half-drawn TUI frames are never serialized or rendered.
- **1 MiB Unix socket buffers & zero local compression:** `SO_SNDBUF` / `SO_RCVBUF` are tuned to 1 MiB, and local Unix domain sockets skip compression and Nagle overhead completely.
- **Zero-clone single-client broadcast & throttled `waitpid`:** When one GUI client is attached, `WireFrameUpdate` is moved rather than cloned; periodic `waitpid(WNOHANG)` child reaping is throttled to 100 ms (normal exits still trigger immediately on PTY EOF/EIO).
- **Skip redundant key-release IPC:** `iskra-gui` drops `WireKeyAction::Release` events when Kitty `REPORT_EVENTS` (`0b00010`) is disabled, avoiding unnecessary server wakeups on key-up during normal typing.
- **Proper PTY `termios` flags (`crates/iskra-server/src/pty.rs`):** Explicitly sets `IUTF8`, `ECHOK`, and `IMAXBEL` after `openpty()` so UTF-8 input/line discipline works cleanly without shell workarounds.

### 2. VT State Extraction & Cell Storage (`iskra-vt`)

- **Inline stack `CellText` (`crates/iskra-vt/src/lib.rs`):** 24-byte `CellText` stores up to 15 UTF-8 bytes inline on the stack (covering all ASCII, Polish diacritics, CJK, box-drawing, Nerd Font icons, and standard emoji) and spills to `Box<str>` only for >15-byte ZWJ clusters — eliminating ~28,000 per-frame heap allocations/frees across server and GUI.
- **One pass for iskra's own OSC protocols (`osc7501.rs`):** `OSC 7501` (status) and `OSC 7502` (agent turns) share one byte scanner whose prefix match takes `7501;` or `7502;`. A chunk with no `ESC`/`0x9d` exits after one slice scan. The VT write is split only at an `OSC 7502` `begin`, to mark the cursor row right after it. Don't add another per-byte scanner for a new OSC; extend this one.
- **Batched `libghostty-vt` FFI (`ghostty_row_get_multi` + `ghostty_cell_get_multi`):** Cuts cell-extraction FFI traffic from up to 9 calls/cell down to 2 calls/cell for blank and same-style cells.
- **Direct codepoint & background-only fast paths:** Single-codepoint cells (`GHOSTTY_CELL_CONTENT_CODEPOINT`) convert directly from `u32` via `char::from_u32` (bypassing `GRAPHEMES_LEN` / `GRAPHEMES_UTF8`); background-only cells (`BG_COLOR_PALETTE` / `BG_COLOR_RGB`) resolve directly against the frame's `colors.palette`.
- **Per-row `style_id` direct-mapped cache:** A 64-slot stack cache indexed by page-local `GHOSTTY_CELL_DATA_STYLE_ID` avoids repeated `GhosttyStyle` FFI copies across styled runs (reset at every dirty row to stay 100% sound across Ghostty page boundaries).
- **Incremental per-row `Frame` metadata:** `Frame::apply_dirty_rows` updates fast 64-bit `row_hashes` and `row_has_decor` flags **only for dirty rows**, giving the GUI O(1) skip for untouched rows.

### 3. Wire Protocol & Framing (`iskra-proto`, `iskra-server`, `iskra-gui`)

- **Dirty-row diffing + blank RLE + zero-alloc `WireCellRun::Char` + contiguous `WireCellRun::Span` (`PROTOCOL_VERSION = 7`):**
  - Only rows marked dirty by `libghostty-vt` are transmitted.
  - Plain blanks collapse into `WireCellRun::Blank { count, bg }`.
  - Single-cell style transitions emit `WireCellRun::Char { ch, fg, bg, flags }` with **zero heap allocation** on both server encode and GUI decode (crucial for high-entropy rainbow/per-cell-colored frames like `dense_cells`).
  - Two or more contiguous narrow single-scalar cells (including embedded spaces) sharing `fg`, `bg`, and packed `u16` `flags` promote in-place to `WireCellRun::Span`, shrinking a 220×68 Telescope wire frame from **107.2 KB to 18.6 KB** (smaller than the 23.6 KB raw ANSI input).
- **Scroll reuse via `row_copies` (`PROTOCOL_VERSION = 16`, `crates/iskra-server/src/rowcopy.rs`):** `libghostty-vt` reports a scroll as a full redraw. Each pane's `RowShadow` remembers the rows last published to every client. An unforced full redraw (not attach, resize or resync) is downgraded to an every-row partial update. The dominant scroll delta is then voted from row hashes; ambiguous repeated rows such as blanks don't vote. Every dirty row identical to the old row at `y + delta` (exact `Cell` equality, so a hash collision can't corrupt the screen) is sent as a `(dst, src)` copy instead of being re-encoded. Copies are ordered so they can be applied in place before `dirty_rows`, and `Frame::copy_row` carries the cached row hash and decoration flag along, so copied rows skip decoding, rehashing and shaping on the GUI. A full frame sent to only one client (late attach) invalidates the shadow until every client is back in sync. This is Alacritty's ring-buffer scroll rotation, moved onto the wire. `scroll_one_line_pipeline_{plain,reuse}` (a one-line scroll of a full 220×68 screen: snapshot, encode, decode, apply): **857.7 → 562.1 µs** p50 and **10.7 KB → 0.3 KB** of wire (66 of 68 rows copied). The remainder is mostly `libghostty-vt` row extraction. Floods, where each paced frame covers many lines, are unaffected (headless `vtebench` `scrolling*` within ±2%).
- **Zero-copy `postcard::to_io` framing (`crates/iskra-proto/src/framing.rs`):** `encode_frame` serializes directly into `FrameWriter`'s reusable `Vec<u8>` and patches the 4-byte little-endian length prefix in place — zero temporary `Vec<u8>` allocation or memcpy.

### 4. Text Shaping & Glyph Atlas (`iskra-gui/src/text.rs`)

- **Precomputed row-hash shaping (`shape_row_with_hash`):** Uses `Frame::row_hash(r)` directly into a content-addressed `row_cache` (bounded to 1,024 entries). Unchanged rows on a keystroke or scrolled rows on `Ctrl+d`/`Ctrl+u` skip cell hashing and HarfBuzz completely (**28.6 µs** for all 68 rows).
- **Three-tier shaping cache for cache-miss rows:**
  1. `ascii_cache`: Flat O(1) table (`0x21..=0x7E` × 4 bold/italic styles) for printable ASCII runs without adjacent ligature operators.
  2. `char_cache`: O(1) cache for single or repeated non-ASCII characters (box-drawing `─`/`│`, Nerd Font icons, Polish diacritics).
  3. `run_cache`: O(1) cache for contiguous ASCII operator ligature runs (`->`, `::`, `//`, `==`, `!=`), eliminating repeated HarfBuzz calls when Telescope scrolls a file list beside a static syntax-highlighted preview (`hb=0`).
- **Reusable scratch buffers & dirty-band atlas uploads:** `TextEngine` reuses `scratch_run_text` / `scratch_byte_to_col` across rows and uploads only the modified horizontal strip `[dirty_y_min..dirty_y_max]` of the 2048×2048 RGBA8 glyph atlas.

### 5. GPU Presentation & Scene Rendering (`iskra-gui/src/renderer.rs`, `main.rs`)

- **Triple-buffered `Mailbox` without `wl_surface.frame()` gating ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)):** Configures `PresentMode::Mailbox` with `desired_maximum_frame_latency = 2` and presents immediately on dirty `FrameUpdate` arrival without waiting for a Wayland frame callback (~0.04 ms acquire on GNOME Wayland + NVIDIA).
- **Per-row decoration fast-skip (`row_has_decor`):** Rows with no explicit backgrounds, underlines, hyperlinks, or strikethrough skip the entire 220-cell decoration scan in one branch.
- **Horizontal background quad merging:** Adjacent cells sharing the same explicit background color emit a single solid GPU instance instead of one quad per cell, cutting full-screen TUI instance counts by up to ~9×.
- **Single-pass instanced rendering:** All backgrounds, borders, selection highlights, tab chrome, cursors, undercurls, and textured glyphs draw in one instanced `wgpu` pass.

---

## External Benchmarks (`vtebench` & `notcurses-demo`)

`flake.nix` exposes two standardized external terminal benchmarks that auto-detect TTYs (running **live** inside `iskra-gui` / `alacritty` / `ghostty` when attached to a terminal, or **headlessly** end-to-end through `iskra-server` + `libghostty-vt` + `WireCellRun::Span` + `FrameAck` + `TextEngine` shaping when `--headless` is passed or stdout is non-TTY):

```bash
# Run live inside iskra-gui (or any terminal) for side-by-side comparison
nix run .#vtebench
nix run .#notcurses-bench

# Run headlessly end-to-end through iskra-server + TextEngine shaping (120x48)
nix run .#vtebench -- --headless
nix run .#notcurses-bench -- --headless
```

### Live GPU-Included `vtebench 0.3.1` Comparison (`beast`, identical `98×31` viewport, default `--max-secs 10`)

Measured live on `beast` (Intel Core i7-9700K @ 3.60 GHz, NVIDIA GeForce GTX 1060 3GB, GNOME Wayland, JetBrains Mono Nerd Font 12pt) with `stty size` verified at **`98×31`** inside every terminal (`iskra-gui` Vulkan `Mailbox`, bare `alacritty 0.17.0` OpenGL, and `alacritty 0.17.0` + `tmux 3.7b` with `window.dimensions.lines=32` so the inner tmux pane is `98×31`):

| `vtebench` workload | `iskra-gui` p50 (ms) | bare `alacritty` p50 (ms) | `alacritty + tmux` p50 (ms) | `iskra` vs `alacritty + tmux` | `iskra` vs bare `alacritty` |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `unicode` | **3.00** | 8.00 | 233.00 | **77.7× faster** | **2.67× faster** |
| `light_cells` | **3.00** | 8.00 | 18.00 | **6.00× faster** | **2.67× faster** |
| `scrolling_fullscreen` | **9.00** | 17.00 | 25.00 | **2.78× faster** | **1.89× faster** |
| `cursor_motion` | **10.00** | 9.00 | 79.00 | **7.90× faster** | 0.90× |
| `dense_cells` | **14.00** | 8.00 | 83.00 | **5.93× faster** | 0.57× |
| `scrolling_top_small_region` | **125.00** | 105.00 | 199.00 | **1.59× faster** | 0.84× |
| `scrolling_bottom_small_region` | **125.00** | 120.00 | 195.00 | **1.56× faster** | 0.96× |
| `scrolling_top_region` | **125.00** | 119.00 | 200.00 | **1.60× faster** | 0.95× |
| `scrolling_bottom_region` | **126.00** | 116.00 | 181.00 | **1.44× faster** | 0.92× |
| `scrolling` | **128.00** | 118.00 | 202.00 | **1.58× faster** | 0.92× |

Key takeaways:
- **`iskra-gui` beats `alacritty + tmux` on all 10/10 workloads** by **1.44× to 77.7×** while providing full client–server persistence and multiplexing.
- **Against bare single-process `alacritty`**, `iskra-gui` is **1.89×–2.67× faster** on `unicode`, `light_cells`, and `scrolling_fullscreen`, within **4%–10%** on `cursor_motion` (`10 ms` vs `9 ms`) and 4 of the 5 small-line `scrolling*` workloads, and sits near the pure `libghostty-vt` `vt_write` + Linux PTY floor on `dense_cells` (`14 ms`, `84.7 MiB/s` sustained, ~69% pure `libghostty-vt` parsing and only `3.7%` snapshot/wire encoding).
- **Live GPU presentation adds no throughput regression:** `1-in-flight FrameAck` backpressure + display-rate burst pacing + Vulkan `Mailbox` keeps PTY ingestion decoupled from GPU frame pacing while preserving 0 ms interactive key-to-frame flush (`37.1 µs` p50).

### Live GPU-Included `notcurses-demo 3.0.17` (`beast`, `iskra-gui`, `98×31`, `-c -d 0`, all 25 demos)

- **Total:** `29.60 s` wall time, **7,617 demo frames**, **2.39 GiB** raw VT output (~83 MiB/s sustained), **0 failed renders / 0 failed rasters / 0 input errors** (`7,651` writes in `9.05 s`, avg `1.18 ms`/write).
- Highlights: `highcon` **6,550 fps**, `whiteout` **6,491 fps**, `sliders` **6,246 fps**, `animate` **5,247 fps**, `fission` **4,974 fps**, `mojibake` (emoji) **4,416 fps**, `luigi` **3,982 fps**, `uniblock` (Unicode) **2,385 fps**, `chunli` **1,437 fps**, `yield` **1.62 s** (`64.1 fps`, `301.7 MiB`), `grid` **480 fps** (`63.9 MiB`), `view` **137.6 fps** (`189.2 MiB`), `xray` **42.5 fps** (`1.77 GiB`, `15.50 s`).
- Caveat: `notcurses` emitted `2.20 GiB` (`94.4%` of total bytes) of Kitty graphics / bitmap payloads across `xray`/`view`/`yield`. This run predates Kitty graphics rendering ([ADR-0006](adr/0006-kitty-graphics-forwarding.md)), so those payloads were parsed and discarded at the time; the numbers need re-measuring with images live.

### Headless `vtebench 0.3.1` (`beast`, `120×48`, `--max-secs 3`, **554.3 fps**, `563.3 µs/frame` decode+apply+shape)

| `vtebench` workload | samples | min (ms) | p50 (ms) | mean (ms) | max (ms) |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `unicode` | 717 | 3.00 | **4.00** | 3.67 | 18.00 |
| `light_cells` | 568 | 4.00 | **5.00** | 4.92 | 7.00 |
| `scrolling_fullscreen` | 284 | 9.00 | **10.00** | 10.15 | 21.00 |
| `cursor_motion` | 215 | 12.00 | **14.00** | 13.50 | 15.00 |
| `dense_cells` | 143 | 19.00 | **21.00** | 20.64 | 23.00 |
| `scrolling_bottom_small_region` | 24 | 121.00 | **127.00** | 127.17 | 140.00 |
| `scrolling_top_small_region` | 24 | 123.00 | **129.00** | 128.75 | 133.00 |
| `scrolling_bottom_region` | 23 | 123.00 | **130.00** | 130.57 | 139.00 |
| `scrolling_top_region` | 23 | 125.00 | **131.00** | 131.09 | 141.00 |
| `scrolling` | 23 | 127.00 | **132.00** | 132.00 | 140.00 |

### Headless `notcurses-demo 3.0.17` (`beast`, `120×48`, `-c -d 0`, all 25 demos)

- **Total:** `34.52 s` wall time, **10,019 demo frames**, **2.90 GiB** raw VT output (~86 MiB/s sustained), **0 failed renders / 0 input errors**, **7,004** paced `iskra` frames (**202.8 fps**, `413.9 µs/frame` decode+apply+shape).
- Highlights: `highcon` **4,016 fps**, `whiteout` **4,008 fps**, `animate` **3,396 fps**, `fission` **3,174 fps**, `sliders` **3,039 fps**, `mojibake` (emoji) **2,708 fps**, `uniblock` (Unicode) **1,974 fps**, `grid` (128.9 MiB) **245 fps**, `view` (201.9 MiB) **128 fps**.

---

### Kitty Graphics ([ADR-0006](adr/0006-kitty-graphics-forwarding.md))

- **Generation-gated refresh:** `PaneKitty::refresh` reads one `u64` storage generation per frame build and returns immediately for panes that never used graphics (`kitty_idle_refresh` < 0.05 µs). Placements are recomputed only on generation change, dirty rows (scrolling), or full frames.
- **Frame-time pixel reads:** Image pixels are copied from `libghostty-vt` storage only when a frame is built for a client, so animation retransmissions overwritten between `FrameAck`s are never serialized.
- **Header-only placement updates:** Placement changes without dirty rows ship a row-less `WireFrameUpdate` (`Terminal::snapshot_header`) instead of a forced full snapshot.
- **Byte-string chunks:** `WireImageChunk::bytes` serializes as a single postcard byte string (memcpy) in 4 MiB chunks.
- **One draw when image-free:** The GPU pass splits into per-image draw segments only where image quads occur.
- `kitty_retransmit_256_frame` (256×256 RGBA retransmit + refresh + chunking, VT decode included) ≈ **1.1 ms** p50 on `beast`.

## Regression Guardrails & Telemetry

- **Headless regression gate:**
  ```bash
  # Save a baseline on the current machine
  nix run .#bench -- --save /tmp/iskra-bench-baseline.json

  # Verify changes stay within +15% p50 regression budget
  nix run .#bench -- --check /tmp/iskra-bench-baseline.json
  ```
- **Live GPU + server latency telemetry (zero overhead when unset):**
  ```bash
  ISKRA_DEBUG_RENDER=1 iskra-gui
  ```

---

## Credits

- **[btmux](https://github.com/btmux-dev/btmux):** Inspired our low-latency client–server pipeline audit, contiguous style-span transmission (`WireCellRun::Span`), incremental dirty-row GUI updates, zero-timer local push, and explicit `IUTF8`/`ECHOK`/`IMAXBEL` PTY `termios` setup.
- **[key-to-photon](https://github.com/buntec/key-to-photon):** Inspired our `server_key_to_frame_single_char` benchmark and end-to-end single-keystroke latency methodology.
- **[vtebench](https://github.com/alacritty/vtebench):** Standardized terminal PTY/VT throughput benchmark integrated via `nix run .#vtebench`.
- **[notcurses](https://github.com/dankamongmen/notcurses):** Rich truecolor/Unicode/TUI rendering stress suite (`notcurses-demo`) integrated via `nix run .#notcurses-bench`.
