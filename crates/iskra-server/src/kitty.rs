//! Kitty graphics forwarding state: per-pane published placements and
//! per-client image delivery tracking.
//!
//! Pixels are never cached here: they are read from `libghostty-vt` storage at
//! frame-build time (coalescing intermediate retransmissions for free under
//! `FrameAck` pacing) and copied straight into outgoing `ImageData` chunks, compressed
//! first for a client that asked for that (ADR-0028).

use std::collections::HashMap;
use std::io;

use iskra_config::GraphicsConfig;
use iskra_proto::framing::FrameWriter;
use iskra_proto::{
    IMAGE_CHUNK_BYTES, PaneId, ServerMsg, ServerMsgImageDataRef, WireImageChunk, WireImageChunkRef,
    WireImageEncoding, WireImageFormat, WireImageLayer, WirePlacement,
};
use iskra_vt::{
    KittyGraphicsOptions, KittyImageFormat, KittyImageRef, KittyLayer, KittyPlacement, Terminal,
};

pub fn graphics_options(cfg: &GraphicsConfig) -> KittyGraphicsOptions {
    KittyGraphicsOptions {
        storage_limit_bytes: cfg.storage_limit_bytes(),
        allow_file: cfg.allow_file,
        allow_temp_file: cfg.allow_temp_file,
        allow_shared_mem: cfg.allow_shared_mem,
    }
}

pub fn placement_to_wire(p: &KittyPlacement) -> WirePlacement {
    WirePlacement {
        image_id: p.image_id,
        placement_id: p.placement_id,
        image_generation: p.image_generation,
        z: p.z,
        layer: match p.layer {
            KittyLayer::BelowBg => WireImageLayer::BelowBg,
            KittyLayer::BelowText => WireImageLayer::BelowText,
            KittyLayer::AboveText => WireImageLayer::AboveText,
        },
        col: p.viewport_col,
        row: p.viewport_row,
        x_offset: p.x_offset,
        y_offset: p.y_offset,
        pixel_width: p.pixel_width,
        pixel_height: p.pixel_height,
        source_x: p.source_x,
        source_y: p.source_y,
        source_width: p.source_width,
        source_height: p.source_height,
    }
}

fn format_to_wire(f: KittyImageFormat) -> WireImageFormat {
    match f {
        KittyImageFormat::Rgb => WireImageFormat::Rgb,
        KittyImageFormat::Rgba => WireImageFormat::Rgba,
        KittyImageFormat::Gray => WireImageFormat::Gray,
        KittyImageFormat::GrayAlpha => WireImageFormat::GrayAlpha,
    }
}

/// zstd level for image chunks: the fastest that still shrinks documents and diagrams 30-50x
/// (measured in ADR-0028).
const ZSTD_LEVEL: i32 = 1;

/// Compresses one client's image chunks, reusing a zstd context and an output buffer.
struct ChunkEncoder {
    zstd: zstd::bulk::Compressor<'static>,
    buf: Vec<u8>,
}

impl ChunkEncoder {
    fn zstd() -> Option<Self> {
        Some(Self {
            zstd: zstd::bulk::Compressor::new(ZSTD_LEVEL).ok()?,
            buf: Vec::new(),
        })
    }

    /// The bytes to send for `pixels` and how they hold them: compressed, unless that would not
    /// make them smaller.
    fn encode<'a>(&'a mut self, pixels: &'a [u8]) -> (WireImageEncoding, &'a [u8]) {
        self.buf.clear();
        // Room for less than the pixels: output that would not be smaller fails and goes raw.
        self.buf.reserve(pixels.len().saturating_sub(1));
        match self.zstd.compress_to_buffer(pixels, &mut self.buf) {
            Ok(_) if self.buf.len() < pixels.len() => (WireImageEncoding::Zstd, &self.buf),
            _ => (WireImageEncoding::Raw, pixels),
        }
    }
}

/// Hand `f` an image's pixels in in-order chunks of [`IMAGE_CHUNK_BYTES`] as
/// `(offset, encoding, bytes)`, compressed by `encoder` when there is one.
fn for_each_chunk(
    img: &KittyImageRef<'_>,
    from: usize,
    mut encoder: Option<&mut ChunkEncoder>,
    mut f: impl FnMut(u32, WireImageEncoding, &[u8]) -> io::Result<bool>,
) -> io::Result<Option<usize>> {
    let mut offset = from;
    // `chunks` yields nothing for empty data; images always have >= 1 pixel.
    for chunk in img
        .data
        .get(from..)
        .unwrap_or_default()
        .chunks(IMAGE_CHUNK_BYTES)
    {
        let Ok(at) = u32::try_from(offset) else {
            return Ok(None);
        };
        let go_on = match encoder.as_deref_mut() {
            Some(enc) => {
                let (encoding, bytes) = enc.encode(chunk);
                f(at, encoding, bytes)?
            }
            None => f(at, WireImageEncoding::Raw, chunk)?,
        };
        offset += chunk.len();
        if !go_on && offset < img.data.len() {
            return Ok(Some(offset));
        }
    }
    Ok(None)
}

/// What syncing a pane's images queued for one client.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncStats {
    /// `ImageDrop` and `ImageData` messages.
    pub msgs: usize,
    /// Pixel bytes of the images sent.
    pub pixel_bytes: usize,
    /// Bytes of chunk payload queued for them (less than `pixel_bytes` when compressed).
    pub wire_bytes: usize,
    /// The client has enough to read for now; some image data is still to be sent.
    pub more: bool,
}

/// Split an image's pixels into in-order `ImageData` chunks, raw.
pub fn push_image_chunks(pane: PaneId, img: &KittyImageRef<'_>, out: &mut Vec<ServerMsg>) {
    push_encoded_chunks(pane, img, None, out);
}

fn push_encoded_chunks(
    pane: PaneId,
    img: &KittyImageRef<'_>,
    encoder: Option<&mut ChunkEncoder>,
    out: &mut Vec<ServerMsg>,
) -> usize {
    let Ok(total_len) = u32::try_from(img.data.len()) else {
        return 0;
    };
    let format = format_to_wire(img.format);
    let mut wire_bytes = 0;
    let _ = for_each_chunk(img, 0, encoder, |offset, encoding, bytes| {
        wire_bytes += bytes.len();
        out.push(ServerMsg::ImageData(WireImageChunk {
            pane,
            image_id: img.id,
            generation: img.generation,
            width: img.width,
            height: img.height,
            format,
            encoding,
            total_len,
            offset,
            bytes: bytes.to_vec(),
        }));
        Ok(true)
    });
    wire_bytes
}

/// Per-pane published Kitty state (what clients were last told).
#[derive(Default)]
pub struct PaneKitty {
    generation_seen: u64,
    /// `true` if `libghostty-vt` storage contained any placement (visible or scrolled-off) on the
    /// last generation check. When `false` and generation hasn't changed, dirty rows skip FFI.
    storage_has_placements: bool,
    placements: Vec<WirePlacement>,
    /// Images referenced by `placements`: image id -> generation.
    images: HashMap<u32, u64>,
    scratch: Vec<KittyPlacement>,
}

impl PaneKitty {
    pub fn images(&self) -> &HashMap<u32, u64> {
        &self.images
    }

    /// The placements last published.
    pub fn placements(&self) -> &[WirePlacement] {
        &self.placements
    }

    /// The same published placements, for one client that holds them and is about to be shown
    /// another part of the screen: the next [`Self::refresh`] recomputes them from the terminal.
    pub fn fork(&self) -> Self {
        Self {
            generation_seen: 0,
            storage_has_placements: false,
            placements: self.placements.clone(),
            images: self.images.clone(),
            scratch: Vec::new(),
        }
    }

    /// Whether Kitty graphics storage changed since this view's last refresh.
    pub fn generation_changed(&self, term: &Terminal) -> bool {
        let generation = term.kitty_generation();
        generation != self.generation_seen
            && (generation != 0 || self.generation_seen != 0 || !self.placements.is_empty())
    }

    /// Recompute placements if anything that can move or change them happened.
    ///
    /// Returns the value for `WireFrameUpdate::placements`: `Some` when the
    /// visible placement set changed (or `force_full`), `None` otherwise.
    /// Zero-cost when the pane has no stored Kitty placements.
    pub fn refresh(
        &mut self,
        term: &mut Terminal,
        rows_dirty: bool,
        force_full: bool,
    ) -> Option<Vec<WirePlacement>> {
        let generation = term.kitty_generation();
        if generation == 0 && self.generation_seen == 0 && self.placements.is_empty() {
            return force_full.then(Vec::new);
        }
        let generation_changed = generation != self.generation_seen;
        if !generation_changed && (!self.storage_has_placements || !rows_dirty) && !force_full {
            return None;
        }
        self.generation_seen = generation;

        self.storage_has_placements = term.kitty_placements(&mut self.scratch);
        let changed = self.scratch.len() != self.placements.len()
            || self
                .scratch
                .iter()
                .zip(&self.placements)
                .any(|(a, b)| placement_to_wire(a) != *b);
        if changed {
            self.placements.clear();
            self.placements
                .extend(self.scratch.iter().map(placement_to_wire));
            self.images.clear();
            self.images.extend(
                self.placements
                    .iter()
                    .map(|p| (p.image_id, p.image_generation)),
            );
        }
        (changed || force_full).then(|| self.placements.clone())
    }
}

/// Per-client record of delivered images (pane -> (image id -> generation)), and how that client
/// wants their pixels sent.
#[derive(Default)]
pub struct ClientImages {
    sent: HashMap<PaneId, HashMap<u32, u64>>,
    /// Images sent up to a point: (pane, image id) -> (generation, bytes of pixels sent).
    partial: HashMap<(PaneId, u32), (u64, usize)>,
    /// `None` sends pixels raw, which is free for a client on the same machine.
    encoder: Option<ChunkEncoder>,
}

impl ClientImages {
    pub fn clear(&mut self) {
        self.sent.clear();
        self.partial.clear();
    }

    /// Forget every delivery; returns the panes the client had images of.
    pub fn forget_all(&mut self) -> Vec<PaneId> {
        let mut panes: Vec<PaneId> = self.sent.keys().copied().collect();
        panes.extend(self.partial.keys().map(|(pane, _)| pane));
        self.clear();
        panes
    }

    /// Send this client's image pixels with `encoding` from now on. Without a zstd context
    /// (out of memory) they go raw.
    pub fn set_encoding(&mut self, encoding: WireImageEncoding) {
        self.encoder = match encoding {
            WireImageEncoding::Raw => None,
            WireImageEncoding::Zstd => self.encoder.take().or_else(ChunkEncoder::zstd),
        };
    }

    /// Keep delivery records only for `keep` (e.g. watched panes across a session switch).
    pub fn retain_panes(&mut self, keep: &[PaneId]) {
        self.sent.retain(|p, _| keep.contains(p));
        self.partial.retain(|(p, _), _| keep.contains(p));
    }

    /// Forget a pane entirely; returns the image ids the client should drop.
    pub fn forget_pane(&mut self, pane: PaneId) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .sent
            .remove(&pane)
            .map(|m| m.into_keys().collect())
            .unwrap_or_default();
        self.partial.retain(|&(p, id), _| {
            if p == pane && !ids.contains(&id) {
                ids.push(id);
            }
            p != pane
        });
        ids
    }

    /// Append the messages that bring this client in sync with `kitty`'s
    /// referenced image set: `ImageDrop` for images no longer referenced, then
    /// `ImageData` chunks for images the client lacks (or has a stale
    /// generation of).
    pub fn sync_pane(
        &mut self,
        pane: PaneId,
        kitty: &PaneKitty,
        term: &Terminal,
        out: &mut Vec<ServerMsg>,
    ) -> SyncStats {
        let wanted = kitty.images();
        let mut stats = SyncStats::default();
        if wanted.is_empty() && self.sent.get(&pane).is_none_or(|m| m.is_empty()) {
            return stats;
        }
        let sent = self.sent.entry(pane).or_default();
        sent.retain(|&image_id, _| {
            let keep = wanted.contains_key(&image_id);
            if !keep {
                out.push(ServerMsg::ImageDrop { pane, image_id });
                stats.msgs += 1;
            }
            keep
        });
        for (&image_id, &generation) in wanted {
            if sent.get(&image_id) == Some(&generation) {
                continue;
            }
            // Pending (still-chunked) payloads are retried on the next frame.
            let Some(img) = term.kitty_image(image_id) else {
                continue;
            };
            if img.generation != generation {
                continue;
            }
            let before = out.len();
            stats.wire_bytes += push_encoded_chunks(pane, &img, self.encoder.as_mut(), out);
            stats.msgs += out.len() - before;
            stats.pixel_bytes += img.data.len();
            sent.insert(image_id, generation);
        }
        stats
    }

    /// Zero-copy variant of [`Self::sync_pane`] that encodes `ImageDrop` and borrowed `ImageData`
    /// chunks directly into `writer`, flushing via `flush_fn` between chunks. `flush_fn` returns
    /// whether the client can take more; if not, the sync stops there ([`SyncStats::more`]) and the
    /// next call goes on, in the middle of an image too.
    pub fn sync_pane_into_writer<F>(
        &mut self,
        pane: PaneId,
        kitty: &PaneKitty,
        term: &Terminal,
        writer: &mut FrameWriter,
        mut flush_fn: F,
    ) -> io::Result<SyncStats>
    where
        F: FnMut(&mut FrameWriter) -> io::Result<bool>,
    {
        let wanted = kitty.images();
        let mut stats = SyncStats::default();
        if wanted.is_empty()
            && self.sent.get(&pane).is_none_or(|m| m.is_empty())
            && self.partial.is_empty()
        {
            return Ok(stats);
        }
        let sent = self.sent.entry(pane).or_default();
        // The client holds the start of an image it is not to get the rest of.
        self.partial.retain(|&(p, image_id), _| {
            let drop = p == pane && !wanted.contains_key(&image_id);
            if drop {
                sent.entry(image_id).or_default();
            }
            !drop
        });
        let mut encode_err: Option<io::Error> = None;
        sent.retain(|&image_id, _| {
            let keep = wanted.contains_key(&image_id);
            if !keep && encode_err.is_none() {
                if let Err(e) = writer.enqueue(&ServerMsg::ImageDrop { pane, image_id }) {
                    encode_err = Some(e);
                } else {
                    stats.msgs += 1;
                }
            }
            keep
        });
        if let Some(e) = encode_err {
            return Err(e);
        }
        for (&image_id, &generation) in wanted {
            if sent.get(&image_id) == Some(&generation) {
                continue;
            }
            let Some(img) = term.kitty_image(image_id) else {
                continue;
            };
            if img.generation != generation {
                continue;
            }
            let Ok(total_len) = u32::try_from(img.data.len()) else {
                continue;
            };
            let format = format_to_wire(img.format);
            let from = match self.partial.remove(&(pane, image_id)) {
                Some((g, offset)) if g == generation => offset,
                _ => 0,
            };
            let mut room = true;
            let stopped = for_each_chunk(
                &img,
                from,
                self.encoder.as_mut(),
                |offset, encoding, bytes| {
                    writer.reserve(bytes.len() + 64);
                    writer.enqueue(&ServerMsgImageDataRef(WireImageChunkRef {
                        pane,
                        image_id: img.id,
                        generation: img.generation,
                        width: img.width,
                        height: img.height,
                        format,
                        encoding,
                        total_len,
                        offset,
                        bytes,
                    }))?;
                    room = flush_fn(writer)?;
                    stats.msgs += 1;
                    stats.wire_bytes += bytes.len();
                    Ok(room)
                },
            )?;
            stats.pixel_bytes += stopped.unwrap_or(img.data.len()) - from;
            match stopped {
                Some(offset) => {
                    self.partial.insert((pane, image_id), (generation, offset));
                }
                None => {
                    sent.insert(image_id, generation);
                }
            }
            if !room {
                stats.more = true;
                break;
            }
        }
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B64_RGBA_2X2: &str = "/wAA/wD/AP8AAP//////gA==";

    fn transmit(term: &mut Terminal, id: u32) {
        term.vt_write(format!("\x1b_Ga=T,f=32,s=2,v=2,i={id},q=2;{B64_RGBA_2X2}\x1b\\").as_bytes());
    }

    fn image_msgs(msgs: &[ServerMsg]) -> Vec<(u32, u64)> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::ImageData(c) => Some((c.image_id, c.generation)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn untouched_pane_is_free_and_full_frames_carry_empty_placements() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        let mut kitty = PaneKitty::default();
        assert_eq!(kitty.refresh(&mut term, true, false), None);
        assert_eq!(kitty.refresh(&mut term, false, true), Some(Vec::new()));
    }

    #[test]
    fn refresh_reports_changes_once() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        let mut kitty = PaneKitty::default();
        transmit(&mut term, 5);
        let placements = kitty
            .refresh(&mut term, true, false)
            .expect("new placement");
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].image_id, 5);
        assert_eq!(kitty.images().len(), 1);
        // Nothing changed: no resend even though rows are dirty.
        assert_eq!(kitty.refresh(&mut term, true, false), None);
        // Full frames always carry the set.
        assert_eq!(kitty.refresh(&mut term, false, true), Some(placements));
    }

    #[test]
    fn retransmission_changes_generation_and_resends() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        let mut kitty = PaneKitty::default();
        let mut client = ClientImages::default();
        transmit(&mut term, 5);
        kitty.refresh(&mut term, true, false);
        let mut out = Vec::new();
        assert_eq!(
            client
                .sync_pane(PaneId(1), &kitty, &term, &mut out)
                .pixel_bytes,
            16
        );
        let first = image_msgs(&out);
        assert_eq!(first.len(), 1);

        out.clear();
        assert_eq!(
            client
                .sync_pane(PaneId(1), &kitty, &term, &mut out)
                .pixel_bytes,
            0
        );
        assert!(out.is_empty(), "already delivered");

        // Same id, new pixels. libghostty-vt 1.1 drops the placements of an image that is sent
        // again under its id, so the new one is placed again.
        transmit(&mut term, 5);
        let placements = kitty
            .refresh(&mut term, false, false)
            .expect("generation bump");
        assert_ne!(placements[0].image_generation, first[0].1);
        client.sync_pane(PaneId(1), &kitty, &term, &mut out);
        assert_eq!(image_msgs(&out), vec![(5, placements[0].image_generation)]);
    }

    #[test]
    fn zstd_clients_get_raw_chunks_that_would_not_shrink() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        let mut kitty = PaneKitty::default();
        transmit(&mut term, 5);
        kitty.refresh(&mut term, true, false);
        let mut client = ClientImages::default();
        client.set_encoding(WireImageEncoding::Zstd);
        let mut out = Vec::new();
        let stats = client.sync_pane(PaneId(1), &kitty, &term, &mut out);
        // 16 bytes of pixels: a zstd frame around them is longer.
        let [ServerMsg::ImageData(chunk)] = out.as_slice() else {
            panic!("expected one chunk, got {out:?}");
        };
        assert_eq!(chunk.encoding, WireImageEncoding::Raw);
        assert_eq!(chunk.bytes.len(), 16);
        assert_eq!((stats.pixel_bytes, stats.wire_bytes), (16, 16));
    }

    #[test]
    fn delete_sends_drop_and_late_client_gets_everything() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        let mut kitty = PaneKitty::default();
        let mut early = ClientImages::default();
        transmit(&mut term, 1);
        transmit(&mut term, 2);
        kitty.refresh(&mut term, true, false);
        let mut out = Vec::new();
        early.sync_pane(PaneId(1), &kitty, &term, &mut out);
        assert_eq!(image_msgs(&out).len(), 2);

        let mut late = ClientImages::default();
        out.clear();
        late.sync_pane(PaneId(1), &kitty, &term, &mut out);
        assert_eq!(image_msgs(&out).len(), 2);

        term.vt_write(b"\x1b_Ga=d,d=I,i=1,q=2\x1b\\");
        let placements = kitty.refresh(&mut term, false, false).expect("changed");
        assert_eq!(placements.len(), 1);
        out.clear();
        early.sync_pane(PaneId(1), &kitty, &term, &mut out);
        assert_eq!(
            out,
            vec![ServerMsg::ImageDrop {
                pane: PaneId(1),
                image_id: 1
            }]
        );
        assert_eq!(late.forget_pane(PaneId(1)).len(), 2);
    }

    #[test]
    fn large_images_are_chunked_in_order() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        // 1100x1000 RGB = 3.3 MB raw -> sent in a single transmission chunk sequence.
        let (w, h) = (1100u32, 1000u32);
        let rgb = vec![7u8; (w * h * 3) as usize];
        let payload = base64_encode(&rgb);
        let mut seq = Vec::new();
        let bytes = payload.as_bytes();
        let mut chunks = bytes.chunks(4096).peekable();
        let mut first = true;
        while let Some(c) = chunks.next() {
            let more = u8::from(chunks.peek().is_some());
            let ctrl = if first {
                format!("a=T,f=24,s={w},v={h},i=9,q=2,m={more}")
            } else {
                format!("m={more}")
            };
            first = false;
            seq.extend_from_slice(format!("\x1b_G{ctrl};").as_bytes());
            seq.extend_from_slice(c);
            seq.extend_from_slice(b"\x1b\\");
        }
        term.vt_write(&seq);
        let img = term.kitty_image(9).expect("stored");
        let mut out = Vec::new();
        push_image_chunks(PaneId(2), &img, &mut out);
        assert_eq!(out.len(), (img.data.len()).div_ceil(IMAGE_CHUNK_BYTES));
        let mut expect_offset = 0u32;
        for m in &out {
            let ServerMsg::ImageData(c) = m else {
                panic!("unexpected {m:?}")
            };
            assert_eq!(c.offset, expect_offset);
            assert_eq!(c.total_len as usize, img.data.len());
            expect_offset += c.bytes.len() as u32;
        }
        assert_eq!(expect_offset as usize, img.data.len());
    }

    fn base64_encode(input: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn images_go_on_where_a_slow_client_stopped() {
        let mut term = Terminal::new(20, 5, 10, 20).unwrap();
        let (width, height) = (1500usize, 1500usize);
        let pixels: Vec<u8> = (0..width * height * 4).map(|i| (i % 251) as u8).collect();
        let dir = std::env::temp_dir().join(format!("iskra-kitty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for id in [5, 6] {
            let file = dir.join(format!("{id}.rgba"));
            std::fs::write(&file, &pixels).unwrap();
            let name = file.to_str().unwrap();
            let name = base64(name.as_bytes());
            term.vt_write(
                format!("\x1b_Ga=T,f=32,t=f,s={width},v={height},c=2,r=2,i={id},q=2;{name}\x1b\\")
                    .as_bytes(),
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        let mut kitty = PaneKitty::default();
        kitty.refresh(&mut term, true, false);
        assert_eq!(kitty.images().len(), 2);

        let mut client = ClientImages::default();
        let mut got: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut rounds = 0;
        loop {
            // The client takes one chunk, then has enough.
            let mut writer = FrameWriter::new();
            let stats = client
                .sync_pane_into_writer(PaneId(1), &kitty, &term, &mut writer, |_| Ok(false))
                .unwrap();
            assert!(stats.msgs <= 1);
            let mut wire = Vec::new();
            writer.flush_nonblocking(&mut wire).unwrap();
            if let Some(ServerMsg::ImageData(chunk)) =
                iskra_proto::framing::read_frame_blocking(&mut &wire[..]).unwrap()
            {
                let have = got.entry(chunk.image_id).or_default();
                assert_eq!(have.len(), chunk.offset as usize, "in order");
                have.extend_from_slice(&chunk.bytes);
            }
            rounds += 1;
            if !stats.more {
                break;
            }
        }
        // 9 MB are three chunks each. The last chunk also says there may be more.
        assert_eq!(rounds, 7);
        assert!(got[&5] == pixels && got[&6] == pixels);

        // Half an image the pane no longer shows is dropped by the client as well.
        let mut client = ClientImages::default();
        let mut writer = FrameWriter::new();
        client
            .sync_pane_into_writer(PaneId(1), &kitty, &term, &mut writer, |_| Ok(false))
            .unwrap();
        assert_eq!(client.forget_pane(PaneId(1)).len(), 1);
    }

    fn base64(bytes: &[u8]) -> String {
        const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        bytes
            .chunks(3)
            .flat_map(|c| {
                let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
                (0..4).map(move |i| match i <= c.len() {
                    true => char::from(ABC[(n >> (18 - 6 * i)) as usize & 63]),
                    false => '=',
                })
            })
            .collect()
    }
}
