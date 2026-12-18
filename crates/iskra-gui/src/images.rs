//! Client-side Kitty graphics: chunk reassembly, pixel conversion, quad
//! clipping, and draw-call segmentation.
//!
//! Everything here is GPU-free so it can be unit tested; `renderer.rs` owns the
//! textures and consumes [`ImageOp`]s at draw time (so images that arrive
//! before the Wayland surface / GPU renderer exists are not lost).

use std::collections::HashMap;
use std::ops::Range;

use iskra_proto::{IMAGE_CHUNK_BYTES, PaneId, WireImageChunk, WireImageEncoding, WireImageFormat};

/// Images are scoped per pane (Kitty image ids are per terminal).
pub type ImageKey = (PaneId, u32);

/// A fully received image, converted to tightly packed RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedImage {
    pub key: ImageKey,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Texture-store mutation, applied in arrival order by the renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageOp {
    Upload(CompletedImage),
    Drop(ImageKey),
    /// Drop every texture (session attach / switch).
    Clear,
}

#[derive(Debug)]
struct Pending {
    generation: u64,
    width: u32,
    height: u32,
    format: WireImageFormat,
    total_len: usize,
    data: Vec<u8>,
}

/// Image bytes received so far: on the wire, and as pixels once decompressed (ADR-0028).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImageTraffic {
    pub wire_bytes: u64,
    pub pixel_bytes: u64,
}

/// Reassembles `ServerMsg::ImageData` chunks into [`ImageOp`]s.
#[derive(Debug, Default)]
pub struct ImageAssembler {
    pending: HashMap<ImageKey, Pending>,
    ops: Vec<ImageOp>,
    traffic: ImageTraffic,
}

impl ImageAssembler {
    /// Feed one chunk; returns `true` when it completed an image.
    ///
    /// Malformed or out-of-order chunks discard the partial image (the server
    /// only marks an image delivered once all chunks are queued in order, so
    /// this only happens on protocol bugs).
    pub fn push_chunk(&mut self, mut chunk: WireImageChunk) -> bool {
        let key = (chunk.pane, chunk.image_id);
        let total_len = chunk.total_len as usize;
        let expected = (chunk.width as usize)
            .checked_mul(chunk.height as usize)
            .and_then(|px| px.checked_mul(chunk.format.bytes_per_pixel()))
            .unwrap_or(0);
        if expected == 0 || total_len != expected {
            self.pending.remove(&key);
            return false;
        }
        if chunk.encoding == WireImageEncoding::Zstd {
            // A chunk holds at most `IMAGE_CHUNK_BYTES` of what is left of the image, which bounds
            // what decompressing it may allocate.
            let room = total_len
                .saturating_sub(chunk.offset as usize)
                .min(IMAGE_CHUNK_BYTES);
            match zstd::bulk::decompress(&chunk.bytes, room) {
                Ok(pixels) => {
                    self.traffic.wire_bytes += chunk.bytes.len() as u64;
                    chunk.bytes = pixels;
                }
                Err(_) => {
                    self.pending.remove(&key);
                    return false;
                }
            }
        } else {
            self.traffic.wire_bytes += chunk.bytes.len() as u64;
        }
        self.traffic.pixel_bytes += chunk.bytes.len() as u64;
        // Zero-copy fast path for single-chunk images (<= 4 MiB, the common case): move
        // `chunk.bytes` straight into `to_rgba` without touching `self.pending` or memcpying.
        if chunk.offset == 0 && chunk.bytes.len() == total_len {
            self.pending.remove(&key);
            self.ops.push(ImageOp::Upload(CompletedImage {
                key,
                generation: chunk.generation,
                width: chunk.width,
                height: chunk.height,
                rgba: to_rgba(chunk.format, chunk.bytes),
            }));
            return true;
        }
        if chunk.offset == 0 {
            self.pending.insert(
                key,
                Pending {
                    generation: chunk.generation,
                    width: chunk.width,
                    height: chunk.height,
                    format: chunk.format,
                    total_len,
                    data: Vec::with_capacity(total_len),
                },
            );
        }
        let Some(p) = self.pending.get_mut(&key) else {
            return false;
        };
        if p.generation != chunk.generation
            || p.data.len() != chunk.offset as usize
            || p.data.len() + chunk.bytes.len() > p.total_len
        {
            self.pending.remove(&key);
            return false;
        }
        p.data.extend_from_slice(&chunk.bytes);
        if p.data.len() < p.total_len {
            return false;
        }
        let Some(p) = self.pending.remove(&key) else {
            return false;
        };
        self.ops.push(ImageOp::Upload(CompletedImage {
            key,
            generation: p.generation,
            width: p.width,
            height: p.height,
            rgba: to_rgba(p.format, p.data),
        }));
        true
    }

    pub fn drop_image(&mut self, key: ImageKey) {
        self.pending.remove(&key);
        self.ops.push(ImageOp::Drop(key));
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.ops.clear();
        self.ops.push(ImageOp::Clear);
    }

    pub fn has_ops(&self) -> bool {
        !self.ops.is_empty()
    }

    /// Texture changes not yet taken by a renderer, oldest first.
    pub fn queued_ops(&self) -> &[ImageOp] {
        &self.ops
    }

    /// Image bytes received since the GUI started.
    pub fn traffic(&self) -> ImageTraffic {
        self.traffic
    }

    pub fn take_ops(&mut self) -> Vec<ImageOp> {
        std::mem::take(&mut self.ops)
    }
}

/// Expand decoded pixels to RGBA8 (the only texture format we upload).
pub fn to_rgba(format: WireImageFormat, data: Vec<u8>) -> Vec<u8> {
    match format {
        WireImageFormat::Rgba => data,
        WireImageFormat::Rgb => {
            let chunks = data.as_chunks::<3>().0;
            let mut out = Vec::with_capacity(chunks.len() * 4);
            for &[r, g, b] in chunks {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        WireImageFormat::Gray => {
            let mut out = Vec::with_capacity(data.len() * 4);
            for &g in &data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        WireImageFormat::GrayAlpha => {
            let chunks = data.as_chunks::<2>().0;
            let mut out = Vec::with_capacity(chunks.len() * 4);
            for &[g, a] in chunks {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
    }
}

/// Axis-aligned rectangle in physical surface pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Intersect an image quad with `clip`, shrinking normalized UVs
/// (`[u0, v0, u1, v1]`) proportionally. Returns `None` when nothing is visible.
pub fn clip_image_quad(
    dest: QuadRect,
    uv: [f32; 4],
    clip: QuadRect,
) -> Option<(QuadRect, [f32; 4])> {
    if dest.w <= 0.0 || dest.h <= 0.0 {
        return None;
    }
    let x0 = dest.x.max(clip.x);
    let y0 = dest.y.max(clip.y);
    let x1 = (dest.x + dest.w).min(clip.x + clip.w);
    let y1 = (dest.y + dest.h).min(clip.y + clip.h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let tx0 = (x0 - dest.x) / dest.w;
    let tx1 = (x1 - dest.x) / dest.w;
    let ty0 = (y0 - dest.y) / dest.h;
    let ty1 = (y1 - dest.y) / dest.h;
    Some((
        QuadRect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        },
        [
            lerp(uv[0], uv[2], tx0),
            lerp(uv[1], uv[3], ty0),
            lerp(uv[0], uv[2], tx1),
            lerp(uv[1], uv[3], ty1),
        ],
    ))
}

/// Split `0..len` instances into draw ranges: `None` = glyph-atlas bind group,
/// `Some(key)` = that image's bind group. `marks` lists image instance indices
/// in ascending order. Consecutive atlas instances share one draw call, so a
/// frame without images is still a single draw.
pub fn draw_segments(len: u32, marks: &[(u32, ImageKey)]) -> Vec<(Range<u32>, Option<ImageKey>)> {
    let mut out = Vec::with_capacity(marks.len() * 2 + 1);
    let mut start = 0u32;
    for &(idx, key) in marks {
        if idx >= len {
            break;
        }
        if idx > start {
            out.push((start..idx, None));
        }
        out.push((idx..idx + 1, Some(key)));
        start = idx + 1;
    }
    if start < len {
        out.push((start..len, None));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(offset: u32, bytes: &[u8], generation: u64) -> WireImageChunk {
        WireImageChunk {
            pane: PaneId(1),
            image_id: 7,
            generation,
            width: 2,
            height: 1,
            format: WireImageFormat::Rgb,
            encoding: WireImageEncoding::Raw,
            total_len: 6,
            offset,
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn decompresses_zstd_chunks_in_place_of_raw_ones() {
        let mut a = ImageAssembler::default();
        let mut first = chunk(0, &zstd::bulk::compress(&[1, 2, 3, 4], 1).expect("zstd"), 5);
        first.encoding = WireImageEncoding::Zstd;
        assert!(!a.push_chunk(first));
        // Chunks of one image may mix encodings: one that would not shrink is sent raw.
        assert!(a.push_chunk(chunk(4, &[5, 6], 5)));
        let ops = a.take_ops();
        let [ImageOp::Upload(img)] = ops.as_slice() else {
            panic!("expected one upload, got {ops:?}");
        };
        assert_eq!(img.rgba, vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn discards_zstd_chunks_that_are_corrupt_or_too_long() {
        let mut a = ImageAssembler::default();
        let mut garbage = chunk(0, b"not zstd", 1);
        garbage.encoding = WireImageEncoding::Zstd;
        assert!(!a.push_chunk(garbage));
        // Decompresses to more than the 6 bytes the image has.
        let mut long = chunk(0, &zstd::bulk::compress(&[0; 7], 1).expect("zstd"), 1);
        long.encoding = WireImageEncoding::Zstd;
        assert!(!a.push_chunk(long));
        assert!(!a.has_ops());
    }

    #[test]
    fn assembles_in_order_chunks_and_converts_to_rgba() {
        let mut a = ImageAssembler::default();
        assert!(!a.push_chunk(chunk(0, &[1, 2, 3, 4], 5)));
        assert!(!a.has_ops());
        assert!(a.push_chunk(chunk(4, &[5, 6], 5)));
        assert_eq!(
            a.take_ops(),
            vec![ImageOp::Upload(CompletedImage {
                key: (PaneId(1), 7),
                generation: 5,
                width: 2,
                height: 1,
                rgba: vec![1, 2, 3, 255, 4, 5, 6, 255],
            })]
        );
        assert!(!a.has_ops());
    }

    #[test]
    fn discards_out_of_order_or_mismatched_generation() {
        let mut a = ImageAssembler::default();
        assert!(!a.push_chunk(chunk(4, &[5, 6], 5)), "no start chunk");
        a.push_chunk(chunk(0, &[1, 2, 3, 4], 5));
        assert!(!a.push_chunk(chunk(4, &[5, 6], 6)), "generation mismatch");
        assert!(!a.push_chunk(chunk(4, &[5, 6], 5)), "partial was discarded");
        // A fresh offset-0 chunk restarts cleanly.
        a.push_chunk(chunk(0, &[1, 2, 3, 4], 9));
        assert!(a.push_chunk(chunk(4, &[5, 6], 9)));
        let mut bad = chunk(0, &[0; 6], 1);
        bad.total_len = 5;
        assert!(!a.push_chunk(bad), "length inconsistent with dimensions");
    }

    #[test]
    fn drop_and_clear_are_queued_in_order() {
        let mut a = ImageAssembler::default();
        a.push_chunk(chunk(0, &[0; 6], 1));
        a.drop_image((PaneId(1), 7));
        assert_eq!(a.take_ops().len(), 2);
        a.push_chunk(chunk(0, &[0; 6], 2));
        a.clear();
        assert_eq!(a.take_ops(), vec![ImageOp::Clear]);
    }

    #[test]
    fn converts_gray_formats() {
        assert_eq!(to_rgba(WireImageFormat::Gray, vec![9]), vec![9, 9, 9, 255]);
        assert_eq!(
            to_rgba(WireImageFormat::GrayAlpha, vec![9, 3]),
            vec![9, 9, 9, 3]
        );
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> QuadRect {
        QuadRect { x, y, w, h }
    }

    #[test]
    fn clip_keeps_fully_visible_quads() {
        let (r, uv) = clip_image_quad(
            rect(10.0, 10.0, 20.0, 20.0),
            [0.0, 0.0, 1.0, 1.0],
            rect(0.0, 0.0, 100.0, 100.0),
        )
        .unwrap();
        assert_eq!(r, rect(10.0, 10.0, 20.0, 20.0));
        assert_eq!(uv, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn clip_scrolled_off_top_trims_uv() {
        // Image starts one 20px row above the pane top (negative viewport row).
        let (r, uv) = clip_image_quad(
            rect(0.0, -20.0, 40.0, 40.0),
            [0.0, 0.0, 1.0, 1.0],
            rect(0.0, 0.0, 100.0, 100.0),
        )
        .unwrap();
        assert_eq!(r, rect(0.0, 0.0, 40.0, 20.0));
        assert_eq!(uv, [0.0, 0.5, 1.0, 1.0]);
    }

    #[test]
    fn clip_respects_source_rect_and_right_edge() {
        let (r, uv) = clip_image_quad(
            rect(80.0, 0.0, 40.0, 10.0),
            [0.5, 0.0, 1.0, 1.0],
            rect(0.0, 0.0, 100.0, 100.0),
        )
        .unwrap();
        assert_eq!(r, rect(80.0, 0.0, 20.0, 10.0));
        assert_eq!(uv, [0.5, 0.0, 0.75, 1.0]);
        assert!(
            clip_image_quad(
                rect(200.0, 0.0, 10.0, 10.0),
                [0.0, 0.0, 1.0, 1.0],
                rect(0.0, 0.0, 100.0, 100.0)
            )
            .is_none()
        );
    }

    #[test]
    fn segments_merge_atlas_runs() {
        let k = |id| (PaneId(1), id);
        assert_eq!(draw_segments(5, &[]), vec![(0..5, None)]);
        assert!(draw_segments(0, &[]).is_empty());
        assert_eq!(
            draw_segments(6, &[(0, k(1)), (3, k(2)), (4, k(3))]),
            vec![
                (0..1, Some(k(1))),
                (1..3, None),
                (3..4, Some(k(2))),
                (4..5, Some(k(3))),
                (5..6, None),
            ]
        );
        assert_eq!(
            draw_segments(2, &[(1, k(1))]),
            vec![(0..1, None), (1..2, Some(k(1)))]
        );
    }
}
