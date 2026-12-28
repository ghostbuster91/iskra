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
| `server_key_to_frame_single_char` | **31.3 µs** | Full 1-char `KeyInput` → PTY echo → `libghostty-vt` → IPC decode → `apply_wire_update` → 68-row `TextEngine` shape (**0.031 ms**, down from 39.4 µs) |
| `vt_write_telescope_full` | **72.3 µs** | 23.6 KB Telescope ANSI frame parsed by `libghostty-vt` + unified `memchr2` scanner (down from 137.6 µs) |
| `vt_snapshot_dirty_sparse` | **11.6 µs** | 3/68 dirty rows extracted via batched FFI + `raw_cell` repeat cache (down from 16.2 µs) |
| `vt_snapshot_dirty_full` | **340.7 µs** | 66/68 dirty rows extracted (down from 1,165.9 µs → 481.8 µs → 340.7 µs) |
| `vt_snapshot_osc8_hyperlinks` | **223.4 µs** | 20 OSC 8 hyperlink rows + lookup (down from 351.2 µs) |
| `ipc_wire_encode_telescope` | **145.3 µs** | **11.1 KB wire** via flat binary `rows_blob` vs 23.6 KB raw ANSI (down from 107.2 KB / 938.0 µs → 18.6 KB / 202.1 µs) |
| `ipc_wire_decode_apply` | **46.2 µs** | Zero-alloc `rows_blob` decode directly into `Frame` with fused inline hash/decor (down from 711.9 µs → 405.8 µs) |
| `scroll_one_line_pipeline_reuse` | **352.9 µs** | 1-line scroll snapshot + `RowShadow` O(1) swap/move + `rows_blob` encode/decode (**0.3 KB wire**, 66 copied / 1 encoded row, down from 543.7 µs) |
| `row_shadow_sparse_update` | **17.9 µs** | 4 dirty rows through `RowShadow` (down from 25.4 µs) |
| `server_scroll_line_two_viewers` | **337.9 µs** | One of two viewers moves a line inside history, until it has its frame: a full snapshot of its view, diffed against that view's own `RowShadow` (down from 415.7 µs when the frame went to both) |
| `server_echo_after_peer_scroll` | **318.4 µs** | The other viewer types right after, until the echo is on its screen: the full snapshot a view's frame leaves the next live frame (down from 447.7 µs when the key first pulled both viewers to the bottom) |
| `server_type_after_scroll` | **534.8 µs** | The only viewer is three lines up and types a character, until the echo is on its screen: the way back to the bottom is a diff against the rows its view held (**0.2 KB** of rows, down from 676.3 µs and 3.6 KB as a full frame) |
| `server_flood_parked_viewer` | **15.0 ms** | 6,400 lines with the only viewer parked in history, until all of it is parsed: 4 frames without rows per burst, for the scrollbar (15.0 ms before, with no frames) |
| `text_shape_row_cache_hit` | **27.3 µs** | 68/68 rows cached using precomputed `Frame::row_hash` + identity hasher (down from 320.9 µs) |
| `text_shape_vertical_scroll` | **27.2 µs** | Content-addressed `Ctrl+d` half-page scroll reuse (down from 323.1 µs) |
| `text_shape_telescope_split_scroll` | **171.2 µs** | 100% row-cache misses, `fast=515 hb=0` (down from 470.8 µs → 184.8 µs) |
| `kitty_retransmit_256_frame` | **106.2 µs** | 256×256 RGBA retransmit + VT decode + refresh + chunking (down from 1,028.0 µs) |
| Live GPU surface acquire (`Mailbox`) | **~0.04 ms** | Triple-buffered (`desired_maximum_frame_latency = 2`, down from 10–15.6 ms stalls) |

---

## Core Optimizations by Pipeline Stage

### 1. Architecture & Event Loop (`iskra-server`, `iskra-gui`)

- **Single-parse client–server ([ADR-0001](adr/0001-single-parse-client-server.md)):** PTY bytes are parsed **once** inside `iskra-server` by `libghostty-vt`. Terminal queries (`DA1`/`DA2`/`DA3`, `XTVERSION`, `CSI ? 996 n`, size reports, OSC 7/8/9/52/133/777) are handled directly on the server with zero client round-trip.
- **Single-threaded zero-lock `calloop` daemon (`crates/iskra-server/src/server.rs`):** All PTY master fds, `libghostty-vt` terminals, layout state, and Unix domain sockets run on one epoll loop with zero mutexes and zero cross-thread hops.
- **Zero-timer immediate flush on input + display-rate burst pacing:** Keystrokes, mouse input, paste, and idle→active output flush immediately on the same event-loop turn (**0 ms delay**, **37.1 µs** key-to-frame p50). During sustained high-volume PTY floods (where `Mailbox` otherwise acks frames at 770–1,458 fps), `iskra-server` caps consecutive unprompted broadcasts per pane to 90% of the refresh period of the fastest display reported by a client viewing that pane (`ClientMsg::DisplayRefresh`, from the `wl_output` current mode of every output the window overlaps; e.g. 15 ms at 60 Hz, 6.25 ms at 144 Hz), clamped to 4–33 ms. Panes with any non-reporting viewer (CLI, headless bench) keep the 4 ms (~250 fps) cap. A viewer is a client whose attached session shows the pane or that watches it ([ADR-0015](adr/0015-pane-views-separate-from-layout.md)); a pane nobody views is never snapshotted. Snapshots the display could never show are no longer taken on the single server thread that also parses PTY output (the idea comes from Alacritty, which draws at most once per vblank). Any final dirty frame is still flushed immediately on pane exit. Output nobody typed for also waits for a **0.5 ms quiet period** (`OUTPUT_SETTLE`, from foot's `delayed-render-lower`) before its frame is built. A screen update split across several writes (erase, then redraw) therefore ships as one frame instead of flashing a half-drawn one. The wait is capped at one frame interval since the first unsent output, and is skipped for input echo (`immediate_flush_requested`) and for output that ends a DEC 2026 synchronized update.
- **Chunked read-and-parse PTY ingestion (from foot):** `handle_pty_readable` reads 64 KiB per `read(2)` straight into the reusable buffer (no stack bounce) and runs `vt_write` on each chunk immediately, up to 256 KiB per wakeup. Before, it gathered up to 256 KiB and only then parsed. The program writing can refill the PTY while the previous chunk is parsed, and each chunk is parsed while still in cache. Headless `vtebench` A/B (`beast`, 120×48, 3 interleaved rounds, p50): `scrolling_fullscreen` −27%, `cursor_motion` −20%, `light_cells` −17%, `dense_cells` −16%, `scrolling` −15%, `unicode` −14%, `scrolling_*region` −9…−11%. The headless table below predates this change.
- **Input a program does not read costs nothing (`Pty::wants_quick_flush`):** what a terminal has no room for is tried again every millisecond while the program reads. After 250 ms without progress (a paste into a stopped or hung program) it waits for the daemon's ordinary 50 ms turn.
- **1-in-flight `FrameAck` backpressure pacing:** Each client viewing a pane allows at most one unacknowledged `WireFrameUpdate` in flight (50 ms safety fallback). A client that is still behind after those 50 ms is left out while another viewer keeps up, and gets a full frame when it has caught up, so a frozen window does not freeze the pane in the others. A client that scrolled is not waited for while others follow the pane: the frame it could not take is sent when it is ready. Of several panes that wait for one client, the one that was sent a frame longest ago goes first. Under heavy TUI bursts (e.g. Neovim Telescope scrolling), intermediate frames coalesce cleanly in `libghostty-vt` instead of queuing stale frames on the socket.
- **DEC Mode 2026 synchronized output deferral:** While an application brackets a redraw with `CSI ? 2026 h` … `CSI ? 2026 l`, `iskra-server` defers frame snapshotting (up to a 32 ms watchdog timeout, checked with a 4 ms epoll wakeup while deferred) so half-drawn TUI frames are not serialized or rendered. That holds for a pane that was already waiting to be sent (pacing, a missing `FrameAck`) when the update began: it waits for the end too.
- **1 MiB Unix socket buffers & zero local compression:** `SO_SNDBUF` / `SO_RCVBUF` are tuned to 1 MiB, and local Unix domain sockets skip compression and Nagle overhead completely. Only a client that asks for it (a GUI attached through `iskra remote`) gets image chunks compressed ([ADR-0028](adr/0028-compressed-image-chunks-for-remote-clients.md)).
- **ThinLTO release profile (`Cargo.toml`):** `[profile.release]` enables `lto = "thin"` so hot paths across `iskra-vt`, `iskra-proto`, `iskra-server`, `iskra-gui`, and `postcard` inline across crate boundaries.
- **Zero-clone single-client broadcast, scratch reuse & throttled polling:** When one GUI client is attached, `WireFrameUpdate` is moved rather than cloned (`broadcast_pane_frame` and `broadcast_layout_and_frames`); `flush_all_clients` iterates `&mut self.clients` with zero allocation; `handle_client_readable`, `targets`, and `encode_key_into`/`encode_mouse_into` reuse scratch buffers on `ServerState`; periodic `waitpid(WNOHANG)` reaping is throttled to 100 ms and fallback `/proc/<pid>/cwd` polling to 500 ms (normal exits and OSC 7 updates remain immediate).
- **Direct-write PTY fast path & O(1) pending-write cursor (`crates/iskra-server/src/pty.rs`):** `Pty::queue_write` writes straight to the master fd when no bytes are buffered (zero allocation on keystrokes) and uses an offset cursor in `flush_writes` instead of `drain(..n)` (eliminating O(N²) `memmove` on multi-megabyte pastes).
- **Computed GUI idle timer (`crates/iskra-gui/src/main.rs`):** Instead of a fixed 250 ms poll and per-event `SystemTime::now()` + tab/sidebar scans, the GUI computes the exact next deadline for toasts, non-idle agent clocks, and waiting-agent previews — sleeping at 0 Hz when completely idle.
- **Skip redundant key-release IPC:** `iskra-gui` drops `WireKeyAction::Release` events when Kitty `REPORT_EVENTS` (`0b00010`) is disabled, avoiding unnecessary server wakeups on key-up during normal typing.
- **Proper PTY `termios` flags (`crates/iskra-server/src/pty.rs`):** Explicitly sets `IUTF8`, `ECHOK`, and `IMAXBEL` after `openpty()` so UTF-8 input/line discipline works cleanly without shell workarounds.

### 2. VT State Extraction & Cell Storage (`iskra-vt`)

- **32-byte packed `Cell` + inline stack `CellText` (`crates/iskra-vt/src/lib.rs`):** 24-byte `CellText` stores up to 15 UTF-8 bytes inline on the stack (spilling to `Box<str>` only for >15-byte ZWJ clusters) with canonical zero-padded 16-byte SIMD `PartialEq`. All 7 attribute booleans, `UnderlineStyle` (3 bits), and `CellWidth` (2 bits) pack into `Cell::flags: u16` aligned 1:1 with `iskra_proto::WIRE_FLAG_*` bits, shrinking `Cell` from **40 B → 32 B** (two cells per 64 B cache line, compile-time asserted).
- **One row lookup per row (`Terminal::row_grid_ref`):** Finding a screen row walks libghostty's page list from the top, hundreds of pages with a full scrollback. Code that reads a row's cells looks it up once and steps `x`. With 100,000 rows at 200 columns, listing the last 200 command outputs took 316 ms with a lookup per cell and takes 11 ms.
- **One SIMD `memchr2` pass for OSC 7501/7502, OSC 133;A, 133;C and 133;D, RIS, `CSI 3 J`, and DEC 2026 (`osc7501.rs`):** All custom byte-stream scanners share a single `memchr::memchr2(0x1b, 0x9d, ...)` jump loop that skips non-escape bytes and unrelated escapes (`ESC [` SGR/CUP, `ESC _` Kitty APC base64 payloads) without scalar per-byte transitions — cutting `vt_write_telescope_full` by **−47.5%** (`137.6 → 72.3 µs`) and `kitty_retransmit_256_frame` by **−89.7%** (`1,028.0 → 106.2 µs`). Don't add another per-byte scanner for a new sequence; extend this one.
- **Per-row `raw_cell: u64` repeat/blank short-circuit & batched `libghostty-vt` FFI (`extract_dirty_frame`):** Immediately after reading the opaque `GhosttyCell` (`u64`), consecutive identical non-grapheme cells and previously seen plain blanks skip `ghostty_cell_get_multi`, color FFI, UTF-8 encoding, and style lookup completely. Unstyled non-hyperlink rows drop `STYLE_ID` from `ghostty_cell_get_multi` (3 keys instead of 4), and `Terminal` reuses `cached_colors` (784 B) across snapshots — cutting `vt_snapshot_dirty_full` from **481.8 → 340.7 µs (−29.3%)** and `vt_snapshot_dirty_sparse` from **16.2 → 11.6 µs (−28.7%)**.
- **Direct codepoint & background-only fast paths:** Single-codepoint ASCII cells construct `CellText::from_ascii_byte` directly without UTF-8 encoding; non-ASCII single codepoints bypass `GRAPHEMES_UTF8`; background-only cells (`BG_COLOR_PALETTE` / `BG_COLOR_RGB`) resolve directly against `colors.palette`.
- **Generation-tagged `style_id` direct-mapped cache:** A 64-slot cache hoisted outside the row loop uses a monotonic per-row `u32` generation tag (0 B zeroed per dirty row instead of 1 KB/row) and caches pre-packed `u16` style flags while remaining 100% sound across Ghostty page boundaries.
- **Incremental fused `Frame` metadata & full-frame bitset apply:** `hash_and_decor_row_cells` computes the 64-bit `row_hashes` (branchless 32-bit LE load for `len <= 4` + single multiply/cell) and split `row_decor_flags` (`ROW_DECOR_BG` / `ROW_DECOR_LINE`) in one pass. Full frames on unchanged dimensions track written rows in a stack `[u64; 8]` bitset instead of clearing and blank-filling 500+ KB before overwriting every row.

### 3. Wire Protocol & Framing (`iskra-proto`, `iskra-server`, `iskra-gui`)

- **Flat binary `rows_blob` codec + fused direct-to-`Frame` decode (`PROTOCOL_VERSION = 26`, `crates/iskra-proto/src/rows_blob.rs`, `convert.rs`, `client.rs`):**
  - Replaces nested `Vec<(u16, Vec<WireCellRun>)>` (~68 `Vec`s + ~500 `String`s allocated per full frame on both server and GUI) with a single `#[serde(with = "serde_byte_buf")] rows_blob: Vec<u8>` serialized as one `memcpy`.
  - Compact opcodes encode `Blank` (2 B / 5 B with bg), `SingleAscii` (5–10 B), `Span` (with `HAS_BG`, `HAS_ATTRS`, `IS_ASCII`, `SAME_STYLE` row-local style reuse, and 1- or 2-byte length), and general `Cell` (wide/spacer/grapheme).
  - Consecutive plain spaces following a span only bridge into the span up to `MAX_INLINE_SPACE_RUN = 8`; trailing/padding spaces collapse into `Blank` RLE runs, shrinking a 220×68 Telescope frame from **18.6 KB → 11.1 KB** (vs 23.6 KB raw ANSI).
  - On the GUI, `apply_wire_update` iterates `RowBlobIter` directly into `Frame.cells` with zero intermediate `DirtyFrame` / `Vec<Cell>` allocations and computes `row_hashes` and `row_decor_flags` inline per run — cutting `ipc_wire_encode_telescope` from **202.1 → 145.3 µs (−28.1%)** and `ipc_wire_decode_apply` from **405.8 → 46.2 µs (−88.6%)**.
- **Soft-wrap mark on the row's first cell (`PROTOCOL_VERSION = 49`, `CELL_FLAG_WRAP_CONTINUATION`):** hints, URL clicks and local selection copies need to know which rows are one line. `libghostty-vt` keeps that per row; the snapshot reads it with the row's other metadata (one more key in the same `ghostty_row_get_multi`) and puts it in the flags of the row's first cell. It then needs no channel of its own: `RowShadow`'s exact `Cell` equality, `row_copies` and `rows_blob` carry it as they carry any cell flag, a row that did not wrap costs nothing, and a row that did costs one extra run for its first cell. The mark is not in `hash_and_decor_row_cells`, so the GUI's shaping caches hit as before; keep it out of the hash.
- **Scroll reuse & unchanged-row elision via `RowShadow` (`PROTOCOL_VERSION = 16`, `crates/iskra-server/src/rowcopy.rs`):** `libghostty-vt` reports a scroll as a full redraw. Each pane's `RowShadow` remembers the rows last published to every viewer that follows the pane (which is why a frame is never sent to only some of them, [ADR-0015](adr/0015-pane-views-separate-from-layout.md)), downgrades unforced full redraws to partial updates, elides byte-identical unchanged rows (`delta == 0`: static borders/statuslines), and votes the dominant scroll delta using a zero-dep identity hasher on precomputed row hashes. Every dirty row identical to `y + delta` (verified by exact `Cell` equality) is sent as an in-place `(dst, src)` copy before `rows_blob`. On commit, `RowShadow` uses O(1) `Vec::swap` for overwritten copy sources and moves `dirty.dirty_rows` directly into the shadow (`plan` + `commit_owned`, zero `Cell::clone`s on scrolls and full frames). `scroll_one_line_pipeline_reuse`: **543.7 → 352.9 µs (−35.1%)** and **0.3 KB wire** (66 copied / 1 encoded row).
- **Command times stop at the first one off screen ([ADR-0035](adr/0035-time-marks.md), `crates/iskra-server/src/commands.rs`):** a live frame looks up the rows of the commands it shows, newest first, and one more, however many the pane remembers. They are sent only when they changed, and a pane whose shell marks nothing pays a branch. Text of rows is read when a command or a prompt starts, never per frame.
- **A search reads the scrollback once (`Terminal::search_scrollback`):** formatting the whole screen as text is what a search costs, and it runs on the daemon's only thread for every key typed. The text is written in one pass into a buffer of the expected size, and kept until the terminal changes or the client lets go of its view. With 100,000 full rows at 120 columns the first key takes about 87 ms and the ones after it 25 to 40 ms. Only a row that is full to its last column is also looked at together with the one below, for text that wraps there. `iskra capture --lines N` formats only the end of the screen: 0.1 ms for 20 lines.
- **Scrolled views borrow the viewport ([ADR-0027](adr/0027-per-client-scroll-position.md), `crates/iskra-server/src/view.rs`):** each client has its own scroll position, and the terminal's viewport stays on the live screen. With nobody scrolled, a frame costs one extra comparison (`scrolled_views == 0`). A scrolled viewer's rows are read with `Terminal::with_viewport_at`: the viewport moves to the view, one full snapshot is taken, and it moves back, so there is one extraction path and Kitty placements come out relative to the view. The frame is diffed against a `RowShadow` of the view's own, so a wheel tick is still row copies, and goes to that client alone. The move discards the terminal's dirty rows, so the pane's next live frame is a full snapshot too (`Pane::live_stale`) and the shared `RowShadow` elides what did not change: about 0.3 ms of server CPU after each view frame, no extra bytes. Returning to the bottom takes no snapshot of its own: the shared rows are brought up to date (the frame the other followers were due, or nothing on the wire when there are none) and the returning client is sent them diffed against the rows its view held, so nobody else pays for it. A view parked in history is not rebuilt as output arrives. It is sent a frame without rows when the scrollbar numbers change, at the pane's pacing. A view that reaches into the live screen, or sits at the top of a scrollback being pruned, is rebuilt with every frame.
- **Zero-copy `FrameWriter` & direct-read `FrameReader` (`crates/iskra-proto/src/framing.rs`):** `encode_frame` serializes via `postcard::serialize_with_flavor` (`VecExtend`, bypassing `io::Write` error plumbing) straight into `FrameWriter`'s reusable `Vec<u8>`. `FrameReader::read_step` reads directly into its reusable initialized buffer with zero per-call 16 KiB stack `memset` and zero `extend_from_slice` copy, shrinking back to 64 KiB after transient >256 KiB bursts (e.g. 4 MiB image chunks).

### 4. Text Shaping & Glyph Atlas (`iskra-gui/src/text.rs`)

- **Precomputed row-hash shaping (`emit_row_with_hash` / `shape_row_with_hash`):** Uses `Frame::row_hash(r)` directly into a content-addressed `row_cache` (bounded to 1,024 exact-sized `Box<[RelativeGlyph]>` entries) backed by an **identity hasher** (zero SipHash on pre-hashed `u64` keys). Unchanged rows on a keystroke or scrolled rows on `Ctrl+d`/`Ctrl+u` skip cell hashing and HarfBuzz completely (**27.2 µs** for all 68 rows).
- **Four-tier shaping cache for cache-miss rows & UI chrome:**
  1. `ascii_cache`: Flat O(1) table (`0x21..=0x7E` × 4 bold/italic styles), driven by a single-pass ASCII run scan that skips `scratch_run_text` and `scratch_byte_to_col` completely.
  2. `builtin_cache`: Flat 160-entry O(1) array for procedural Block Elements & Box Drawing (`U+2500..=U+259F`) with a 2-byte UTF-8 prefix fast-reject (`0xE2 0x94..=0x96`) so ASCII cells never decode UTF-8.
  3. `char_cache` & `run_cache`: FxHash caches for repeated non-ASCII glyphs and contiguous ASCII ligature runs (`->`, `::`, `//`, `==`, `!=`); `run_cache` is partitioned by `style_idx` (`[HashMap<String, _>; 4]`) so lookups borrow `&str` with zero `String` allocation (`hb=0`).
  4. `label_cache`: Bounded FxHash cache for `shape_label` / `measure_label` (partitioned by `bold`) so repeated tab bar, sidebar, and status labels skip HarfBuzz across frames.
- **Reusable scratch buffers & exact dirty-band atlas uploads:** `TextEngine` reuses `scratch_run_text`, `scratch_byte_to_col`, `scratch_pending`, and `scratch_rel_glyphs`, initializes `dirty_y_min = ATLAS_SIZE, dirty_y_max = 0` (avoiding a 16 MiB empty upload on frame 1), and uploads only the modified horizontal strip `[dirty_y_min..dirty_y_max]` of the 2048×2048 RGBA8 glyph atlas.

### 5. GPU Presentation & Scene Rendering (`iskra-gui/src/renderer.rs`, `shader.wgsl`, `main.rs`)

- **Triple-buffered `Mailbox` without `wl_surface.frame()` gating ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)):** Configures `PresentMode::Mailbox` with `desired_maximum_frame_latency = 2` and presents immediately on dirty `FrameUpdate` arrival without waiting for a Wayland frame callback (~0.04 ms acquire on GNOME Wayland + NVIDIA).
- **Compact 40 B `Instance` + 4-vertex `TriangleStrip` quads + direct glyph emission:** Packing `color` as `Unorm8x4` (`[u8; 4]`) and dropping `_pad` shrinks `Instance` from **64 B → 40 B (−37.5% CPU→GPU bandwidth)**. Switching quads from `TriangleList` (6 verts) to `TriangleStrip` (4 verts via `vid & 1u`, `vid >> 1u`) cuts vertex shader invocations by **33%**, and `shader.wgsl` uses `textureSampleLevel(..., 0.0)` for 1-mip textures. `emit_pane_contents` emits glyphs directly into `self.instances` via `emit_row_with_hash`, removing the ~520 KB/frame `self.glyphs` double-buffering pass.
- **Split per-row decoration fast-skip (`ROW_DECOR_BG` vs `ROW_DECOR_LINE`) & per-pane instance caching:** Rows with no decorations skip the scan in one branch; bg-only TUI rows run a tight horizontal background-merge loop without checking underline/hyperlink/strikethrough. In multi-pane splits, untouched sibling panes reuse cached `Vec<Instance>` slices keyed by `Frame::generation` and layout/focus/atlas state. What a pane shows beyond that key (a selection, Copy Mode, a yank highlight, a hovered link, the labels of a flash or hint session that covers the pane) makes it uncacheable while it lasts, and drops its entry: an overlay drawn on a pane has to be in the key or in that list.
- **Single-pass instanced rendering:** All backgrounds, borders, selection highlights, tab chrome, cursors, undercurls, and textured glyphs draw in one instanced `wgpu` pass.
- **Custom shaders cost nothing unless configured ([ADR-0019](adr/0019-custom-shader-pass.md)):** Without `[shader] path` the frame is that single pass, the surface is not a copy source and no frame callback is requested. With one, a drawn frame adds a copy of the shader's target (the focused pane, or the window), a fragment pass of that size and a 4.5 KB uniform upload. By default the window draws for the shader only for `animation_secs` after the cursor moves or focus changes, then is at 0 Hz again; `animation = "focused"` / `"always"` give that up on purpose. Animation frames are stepped by `wl_surface.frame()` callbacks, paced to `max_fps` (unset: the display's rate for `"cursor"`, 60 for the two continuous modes), and **replayed**: `GpuRenderer::replay_scene` draws the instances already on the GPU with new uniforms and builds no scene (about 4 ms against 13–17 ms for a full frame under lavapipe, debug build). Input and server frames still present at once and are never paced.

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

- **Generation-gated & storage-aware refresh:** `PaneKitty::refresh` reads one `u64` storage generation per frame build and returns immediately when storage has no placements (including after images are deleted, `kitty_idle_refresh` < 0.05 µs). Placements are compared against the previous set in place without intermediate `Vec<WirePlacement>` allocation.
- **Zero-copy frame-time streaming & single-chunk assembly:** `ClientImages::sync_pane_into_writer` serializes `ServerMsgImageDataRef` directly from `libghostty-vt`'s borrowed pixel slice into `FrameWriter` (eliminating 4 MiB intermediate `Vec<u8>` copies). On the GUI, `ImageAssembler::push_chunk` fast-paths single-chunk images (≤ 4 MiB) straight into pre-allocated `to_rgba`, and `decode_png_rgba` returns tightly packed RGBA8 buffers without an extra copy.
- **In-place GPU texture reuse:** `GpuRenderer::apply_image_ops` calls `queue.write_texture` into the existing `wgpu::Texture` + `BindGroup` when an animation retransmits the same `(pane, image_id)` at identical dimensions, avoiding per-frame Vulkan texture/bind-group churn.
- **Header-only placement updates:** Placement changes without dirty rows ship a row-less `WireFrameUpdate` (`Terminal::snapshot_header`) instead of a forced full snapshot.
- **One draw when image-free:** The GPU pass splits into per-image draw segments only where image quads occur.
- **Unicode placeholders are free until used:** the viewport scan for `U+10EEEE` runs only when the storage holds a virtual placement, reads one row flag per viewport row, and reads cells only on the rows `libghostty-vt` flags as holding a placeholder. Blanking placeholder text in the snapshot is one compare on cells that already left the fast paths. Guarded by `kitty_placeholder_refresh` and the `vt_snapshot_*` benches.
- **Compression only for clients that ask, per chunk ([ADR-0028](adr/0028-compressed-image-chunks-for-remote-clients.md)):** a client with `Zstd` gets each 4 MiB chunk compressed at level 1 with a zstd context kept for it. The output buffer is one byte smaller than the chunk, so a chunk that would not shrink fails fast and goes raw. Local clients keep the zero-copy raw path. This runs on the daemon thread: `kitty_page_delivery_zstd` against `kitty_page_delivery_raw` is its cost on a document page.
- `kitty_retransmit_256_frame` (256×256 RGBA retransmit + refresh + chunking, VT decode included): **106.2 µs** p50 (down from 1,028.0 µs).

## Regression Guardrails & Telemetry

- **Headless regression gate:**
  ```bash
  # Save a baseline on the current machine
  nix run .#bench -- --save /tmp/iskra-bench-baseline.json

  # Verify changes stay within +15% p50 regression budget
  nix run .#bench -- --check /tmp/iskra-bench-baseline.json
  ```
  A benchmark of the baseline that did not run (renamed, or no font to shape with) is listed as `NOT RUN` and does not fail the gate.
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
