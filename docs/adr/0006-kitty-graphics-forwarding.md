# ADR-0006: Kitty Graphics Forwarding & GPU Compositing

- **Status:** Accepted
- **Date:** 2026-11-27

## Context

Kitty graphics protocol payloads (APC `ESC _ G … ESC \`) were parsed and discarded by `libghostty-vt`, because iskra never set an image storage limit or installed a PNG decoder. Image tools (`kitty +kitten icat`, `chafa`, `notcurses`, image.nvim, yazi/ranger previews) showed nothing. In the `notcurses-demo` benchmark, 94% of the emitted bytes were bitmaps that were never rendered.

`libghostty-vt` already provides a complete embedder API (`<ghostty/vt/kitty_graphics.h>`):
- Per-screen image storage, with chunk reassembly, zlib inflation, quota accounting and query replies.
- A placement iterator.
- `ghostty_kitty_graphics_placement_render_info`, which returns viewport position, pixel size and source rect in one call.
- Generation stamps that increase monotonically across the process: one for the whole storage and one per image.

PNG decoding is delegated to the embedder through `GHOSTTY_SYS_OPT_DECODE_PNG`.

Constraints:
- [ADR-0001](0001-single-parse-client-server.md): VT is parsed exactly once, on the server. The GUI never sees escape sequences.
- 1-in-flight `FrameAck` pacing and a 0 ms interactive flush. Panes that don't use graphics must pay nothing.
- A single wire message is capped at `MAX_FRAME_LEN` (32 MiB), but decoded images can be larger.
- Several clients can attach to one session at different times.

## Decision

1. **The server owns all protocol state; `iskra-vt` stays a thin wrapper.**
   - `Terminal::set_kitty_graphics(&KittyGraphicsOptions)` sets the storage limit and the allowed transmission media. The `[graphics]` config section provides these values, and they hot-reload.
   - A process-global PNG decoder uses the pure-Rust `png` crate and normalizes to RGBA8. It is installed once.
   - `kitty_generation()`, `kitty_placements()` and `kitty_image()` expose storage. Borrowed pixels are tied to `&Terminal`, so the borrow checker enforces the library rule that "handles are invalid after the next mutation".
   - *Amended 2026-12-25:* the library no longer opens files by itself. It opened what a command named (`t=f`, `t=t`, `t=s`) on the daemon's only thread, and a FIFO there blocked every session. `iskra-vt/src/image_files.rs` holds such a command back until it is complete, checks through an `O_PATH` descriptor that it names a regular file, and has the library load that descriptor.
2. **Change detection is driven by generations, and pixels are read when a frame is built.**
   - `PaneKitty::refresh` (`iskra-server/src/kitty.rs`) recomputes placements only when one of these holds:
     - the storage generation changed (any transmit, place or delete, including switching between the main and alternate screens);
     - rows are dirty, since scrolling moves placements;
     - a full frame is requested.
   - A generation of `0` together with no published state returns immediately.
   - Pixels are copied out of `libghostty-vt` storage only when a frame is actually built for a client. Under `FrameAck` pacing, retransmissions that are overwritten between frames (animations) are therefore coalesced automatically. The server keeps no pixel cache.
3. **Wire contract (`PROTOCOL_VERSION = 15`).**
   - `WireFrameUpdate::placements: Option<Vec<WirePlacement>>`:
     - `None` means unchanged.
     - `Some(vec![])` means clear.
     - Full frames always carry `Some`.
     - A placement-only change produces a header-only update (`Terminal::snapshot_header`) with no rows.
   - `ServerMsg::ImageData(WireImageChunk)` carries decoded pixels in in-order chunks of `IMAGE_CHUNK_BYTES` (4 MiB). They are encoded as a postcard byte string, so there is no per-byte overhead.
   - `ServerMsg::ImageDrop { pane, image_id }` lets clients free textures early.
   - **Ordering invariant:** on each client's stream, all `ImageData` an update refers to is queued before that `FrameUpdate`.
4. **Delivery is tracked per client.** `ClientConn::images` (`ClientImages`) records `pane → image id → generation` delivered. The rules:
   - A late or reattaching client receives everything its first full frame refers to.
   - The record is reset on `Attach` and `SwitchSession`, because the GUI clears its textures on `Attached`.
   - When a pane exits, an `ImageDrop` is sent for each of its images.
   - *Amended 2026-12-26:* a client is not queued more than about 1 MiB of image data beyond the chunk that passes it. The rest follows when its socket has taken that (`ClientImages::partial`), so a slow client costs the daemon one chunk, not every image. The ordering invariant above then holds for the frame's first chunks only: the GUI draws a placement once its texture is complete.
5. **GPU compositing in `iskra-gui`.**
   - Each image is uploaded as its own `Rgba8Unorm` texture with a Linear sampler. It reuses the existing pipeline and bind group layout, with a new instance kind `5` that takes normalized UVs.
   - Image quads are clipped on the CPU against the pane rect (UVs are trimmed proportionally), which matches the renderer's existing no-scissor design.
   - Layering follows the Kitty z thresholds inside `emit_pane_contents`:

     | Layer | z range | Drawn |
     | :--- | :--- | :--- |
     | `BelowBg` | `z < i32::MIN/2` | after the pane's default bg, before explicit cell bgs |
     | `BelowText` | `i32::MIN/2 ≤ z < 0` | after bgs, search and selection, before the cursor and glyphs |
     | `AboveText` | `z ≥ 0` | after glyphs, before the copy-mode cursor, flash, scrollbar and all chrome |

   - The single draw call is split into segments only where image quads occur, so frames with no images still issue exactly one draw.
   - A placement is drawn with whatever texture is resident for its `(pane, image_id)`, even if that texture's generation is newer or older. Retransmitted animation frames therefore never blank for a frame.

## Consequences

- **Pros:**
  - Kitty images render with zero escape-sequence handling outside `libghostty-vt`, which keeps the single-parse invariant.
  - No measurable overhead when graphics are unused. `kitty_idle_refresh` is below 0.05 µs. `vt_snapshot_dirty_sparse` and `server_key_to_frame_single_char` stay within noise of the pre-change baseline.
  - Animations coalesce under the existing backpressure. A slow client holds back only its own pane frames, through the existing busy-writer check.
- **Tradeoffs and guardrails:**
  - `PROTOCOL_VERSION` bumps from `14` to `15`.
  - Pixels cross the socket decoded: RGBA is about 4 bytes per pixel, while PNG is often 5 to 20 times smaller. Each client receives its own copy. *Amended 2026-12-18: a client on a slow link asks for zstd-compressed chunks ([ADR-0028](0028-compressed-image-chunks-for-remote-clients.md)).*
  - *Amended 2026-12-18: Unicode-placeholder (virtual) placements (`U+10EEEE`, `a=p,U=1`) are drawn, and still need no wire change.*
    - The server decodes them. `Terminal::kitty_placements` notes the virtual placements (with their `c=`/`r=`) while iterating storage. If there are any, it scans the viewport's rows that `libghostty-vt` flags as holding a placeholder (`GHOSTTY_ROW_DATA_KITTY_VIRTUAL_PLACEHOLDER`), through grid refs, so the scan follows a scrolled view's viewport too.
    - A cell's foreground color is the image id (a 256-color index, or 24 bits of RGB), its underline color the placement id, and its first three diacritics the image row, the image column and the id's high 8 bits.
    - Cells on one row that continue each other form a run, by kitty's rules: same ids, and a column that is the next one or left out. Each run becomes one ordinary `WirePlacement`: its slice of the image, fitted into the placement's cells with the aspect ratio kept and centered. The fitting is Ghostty's (`graphics_unicode.zig`), checked against its test values. The GUI draws it like any other placement.
    - Placeholder images sit at `z = -1` (`BelowText`), as in Ghostty, so the cursor draws over them.
    - The snapshot sends placeholder cells with no text, so no client draws the `U+10EEEE` glyph. `iskra capture` still reads them.
    - Cost: none for a screen with no virtual placement. With one, each refresh that has dirty rows reads one row flag per viewport row, and the cells of the flagged rows (`kitty_placeholder_refresh`).
  - Images larger than the device's `max_texture_dimension_2d` are skipped. They are logged under `ISKRA_DEBUG_RENDER`.
  - Texture filtering happens on sRGB-encoded values. This is slightly gamma-incorrect when images are scaled, the same as most terminals.
