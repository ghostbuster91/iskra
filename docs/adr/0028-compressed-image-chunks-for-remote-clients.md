# ADR-0028: Compressed Kitty Image Chunks for Clients on a Slow Link

- **Status:** Accepted
- **Date:** 2026-12-18

## Context

[ADR-0006](0006-kitty-graphics-forwarding.md) sends Kitty images as decoded pixels: about 4 bytes per pixel, one copy per client. Over a Unix socket that is the cheapest choice, since there is nothing to compress and nothing to decompress. Through `iskra remote` ([ADR-0014](0014-remote-attach-over-ssh.md)) the same bytes cross an SSH channel, often over a WAN.

- A 1024×1024 page is 4 MiB per send.
- `leaf` sends raw RGBA (`f=32,o=z`) and uploads a new image on every drag step of its whiteboard and browser. Its PDF and Markdown pages are re-sent after every resize.
- An image retransmitted under a placement (animation) is re-sent at the rate frames are acknowledged.

Constraints:

- **The daemon does not know a client is remote.** ADR-0014 forwards a Unix socket, and the daemon sees an ordinary local client. The client has to say what it wants.
- **Local clients must pay nothing.** No extra copy, and no compression on the zero-copy chunk path (`sync_pane_into_writer`).
- **The daemon is single-threaded** ([ADR-0001](0001-single-parse-client-server.md)). Anything it does per byte of image delays every pane's frames.
- **The frozen prefix** (`Hello`/`Inventory`/`Error`, [ADR-0016](0016-version-independent-daemon-discovery.md)) cannot gain fields.

Codecs, measured on one development machine on the RGBA of a 4000×2250 and a 2268×1512 photo, two 2560×1408 iskra screenshots and a 1693×522 desktop screenshot (size ratio, encode speed):

| Codec | Photos | Screenshots | Encode MB/s (photo / screenshot) |
| :--- | :--- | :--- | :--- |
| zlib level 6 (what `ssh -C` does) | 3.2–3.5× | 31–43× | 27–44 / 235–275 |
| PNG, `fdeflate` fast + Paeth filter (pure Rust, already a dependency) | 2.3–4.0× | 14–18× | 530–580 / 1,900–2,250 |
| lz4 (`lz4_flex`, pure Rust) | 1.8–2.0× | 21–28× | 400–415 / 2,550–3,200 |
| **zstd level 1** | **2.8–2.9×** | **36–57×** | **335–355 / 2,200–3,300** |
| zstd level 3 | 3.1–3.3× | 44–74× | ~210 / 1,950–2,600 |
| left-pixel filter, then zstd level 1 | 3.9–4.0× | 40–47× | ~290 / 1,000–1,200 |

zstd level 1 decodes at about 700–900 MB/s (photos) to 5 GB/s (screenshots).

## Decision

1. **The client chooses an encoding.** `ClientMsg::SetImageEncoding { encoding: WireImageEncoding }` is added after the existing variants, so the frozen prefix is untouched. It has no reply.
   - Every client starts with `Raw`.
   - `iskra-gui` sends `Zstd` right after `Hello` when it runs under `iskra remote` (`ISKRA_REMOTE`), before `Attach`, so the first frame's images already come compressed.
   - The CLI never asks, because it is never sent images.
2. **The encoding is per chunk.** `WireImageChunk` gains `encoding` (`Raw` | `Zstd`). `offset` and `total_len` still count pixel bytes, so reassembly is unchanged; a decoded chunk is appended where a raw one would be.
3. **The server compresses for the clients that asked.** `ClientImages` (per client) holds a zstd context and an output buffer once the client asks for `Zstd`.
   - Each 4 MiB chunk is compressed at level 1.
   - The output buffer has one byte less room than the chunk, so a chunk that would not shrink (noise, tiny images) fails fast and is sent `Raw`.
   - Clients that did not ask keep the borrowed, zero-copy path of ADR-0006.
4. **The GUI decompresses into a bounded buffer.** The buffer is at most the chunk's share of what is left of the image: `min(IMAGE_CHUNK_BYTES, total_len - offset)`. A chunk cannot make the GUI allocate more than 4 MiB, and one that is corrupt or too long discards the partial image like any malformed chunk.
5. **zstd level 1, from the C library.**
   - The `zstd` crate links libzstd, which the flake provides and `zstd-sys` finds through pkg-config (`ZSTD_SYS_USE_PKG_CONFIG`, set by the Nix build and the dev shell). It is allowlisted for `iskra-server` and `iskra-gui` (ADR-0017).
   - Level 1 is the best ratio at the speed of lz4: its output is about half lz4's on screenshot-like content and about a third smaller on photos.
   - No pure-Rust encoder is close in speed.
   - PNG re-encoding wins on photos but loses 3× on flat content, which is what `leaf`, PDF pages, diagrams and plots send.
6. `PROTOCOL_VERSION` 49 → 50.

## Consequences

- **Pros:**
  - Over `iskra remote`, screenshots are 36–57× smaller and photos about 3× smaller. `kitty_page_delivery_zstd` sends a 4 MiB synthetic document page as 52 KiB (79×).
  - The daemon and the protocol still know nothing about networks. The choice rides on the one fact the client has: that it was started by `iskra remote`.
  - A local client's bytes are unchanged except for a 1-byte encoding tag per chunk.
- **Tradeoffs and guardrails:**
  - **Compression runs on the daemon thread.**
    - A 4 MiB document page takes 1.3 ms (`kitty_page_delivery_zstd`, against 0.15 ms raw).
    - A 4 MiB chunk of photo takes about 12 ms. A 36 MB photo takes about 110 ms, and every pane's frames wait for it.
    - Images coalesce under `FrameAck` pacing, so an animation compresses only the frames actually sent.
    - If large photos over remote become common, move compression to a worker thread and send the image after the frame that references it. The GUI already draws a placement whenever its texture arrives.
  - **Each remote client compresses its own copy.** There is no cache shared between clients.
  - **No row filter before zstd.** A left-pixel filter makes photos about 30% smaller, but on flat content it more than doubles the encode time and makes the output 13–21% larger.
  - **Text frames are not compressed.** They are small (style-span and row-copy encoded, ADR-0001). `ssh -o Compression=yes` remains available for slow links, at zlib speed.
  - `ImageAssembler::traffic` counts wire and pixel bytes. With `ISKRA_DEBUG_RENDER`, the GUI logs them for each completed image, and the daemon logs `wire_bytes` next to `image_bytes`.
- **Tests:**
  - `each_client_gets_image_chunks_in_the_encoding_it_asked_for` (server): one zstd client and one raw client attached to the same pane.
  - `zstd_clients_get_raw_chunks_that_would_not_shrink` (server): the raw fallback.
  - `images::tests` (GUI): decoding, mixed encodings, corrupt and oversized chunks.
  - `scenarios::a_gui_attached_through_iskra_remote_gets_images_compressed`: a remote-mode GUI receives an image whole, with far fewer bytes on the wire than pixels.
