//! Kitty graphics protocol support on top of `libghostty-vt`'s image storage.
//!
//! `libghostty-vt` owns APC parsing, chunk reassembly, zlib inflation, storage
//! accounting, and placement bookkeeping. This module only:
//!
//! 1. enables storage per terminal (`set_kitty_graphics`),
//! 2. installs a process-global PNG decoder (the library delegates PNG to the
//!    embedder),
//! 3. exposes cheap change detection (`kitty_generation`) plus placement and
//!    image snapshots for forwarding to clients.
//!
//! Borrowed image pixels ([`KittyImageRef::data`]) are tied to `&Terminal`, so
//! the borrow checker enforces the library rule that storage handles are
//! invalidated by the next mutating terminal call.

use std::ffi::c_void;
use std::io::Cursor;
use std::ptr;
use std::sync::Once;

use crate::{Terminal, ffi};

/// Default per-terminal image storage limit (matches Ghostty's default).
pub const DEFAULT_STORAGE_LIMIT_BYTES: u64 = 320 * 1024 * 1024;

/// Upper bound on bytes the PNG decoder may allocate for a single image.
const PNG_DECODE_LIMIT_BYTES: usize = 256 * 1024 * 1024;

/// Per-terminal Kitty graphics configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyGraphicsOptions {
    /// Storage limit in bytes; `0` disables the protocol entirely.
    pub storage_limit_bytes: u64,
    /// Allow `t=f` (regular file) transmission.
    pub allow_file: bool,
    /// Allow `t=t` (temporary file) transmission, restricted to the system temp dir.
    pub allow_temp_file: bool,
    /// Allow `t=s` (POSIX shared memory) transmission.
    pub allow_shared_mem: bool,
}

impl Default for KittyGraphicsOptions {
    fn default() -> Self {
        Self {
            storage_limit_bytes: DEFAULT_STORAGE_LIMIT_BYTES,
            allow_file: true,
            allow_temp_file: true,
            allow_shared_mem: true,
        }
    }
}

impl KittyGraphicsOptions {
    pub const DISABLED: Self = Self {
        storage_limit_bytes: 0,
        allow_file: false,
        allow_temp_file: false,
        allow_shared_mem: false,
    };
}

/// Kitty z-layer classification (thresholds from `GhosttyKittyPlacementLayer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KittyLayer {
    /// `z < i32::MIN / 2`: drawn below non-default cell backgrounds.
    BelowBg,
    /// `i32::MIN / 2 <= z < 0`: above cell backgrounds, below text.
    BelowText,
    /// `z >= 0`: above text.
    AboveText,
}

impl KittyLayer {
    pub fn from_z(z: i32) -> Self {
        if z < i32::MIN / 2 {
            Self::BelowBg
        } else if z < 0 {
            Self::BelowText
        } else {
            Self::AboveText
        }
    }
}

/// Pixel format of stored image data (always decoded and uncompressed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KittyImageFormat {
    Rgb,
    Rgba,
    Gray,
    GrayAlpha,
}

impl KittyImageFormat {
    fn from_raw(raw: i32) -> Option<Self> {
        match raw {
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGB => Some(Self::Rgb),
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_RGBA => Some(Self::Rgba),
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY => Some(Self::Gray),
            ffi::GHOSTTY_KITTY_IMAGE_FORMAT_GRAY_ALPHA => Some(Self::GrayAlpha),
            _ => None,
        }
    }

    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba => 4,
            Self::Gray => 1,
            Self::GrayAlpha => 2,
        }
    }
}

/// A visible, non-virtual placement with fully resolved render geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    /// Generation of the referenced image (changes on every retransmission).
    pub image_generation: u64,
    pub z: i32,
    pub layer: KittyLayer,
    /// Viewport-relative top-left cell; may be negative when partially scrolled off.
    pub viewport_col: i32,
    pub viewport_row: i32,
    /// Pixel offset inside the top-left cell.
    pub x_offset: u32,
    pub y_offset: u32,
    /// Rendered size in pixels.
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Resolved source rectangle in image pixels.
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

/// Borrowed view of a stored image's decoded pixels.
#[derive(Debug, Clone, Copy)]
pub struct KittyImageRef<'a> {
    pub id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub format: KittyImageFormat,
    pub data: &'a [u8],
}

static PNG_DECODER: Once = Once::new();

/// Install the process-global PNG decode hook (idempotent).
pub fn install_png_decoder() {
    PNG_DECODER.call_once(|| unsafe {
        let f: ffi::GhosttySysDecodePngFn = decode_png;
        ffi::ghostty_sys_set(ffi::GHOSTTY_SYS_OPT_DECODE_PNG, f as *const c_void);
    });
}

extern "C" fn decode_png(
    _userdata: *mut c_void,
    allocator: *const ffi::GhosttyAllocator,
    data: *const u8,
    data_len: usize,
    out: *mut ffi::GhosttySysImage,
) -> bool {
    if data.is_null() || out.is_null() {
        return false;
    }
    let input = unsafe { std::slice::from_raw_parts(data, data_len) };
    let Ok(Some((width, height, rgba))) = std::panic::catch_unwind(|| decode_png_rgba(input))
    else {
        return false;
    };
    let buf = unsafe { ffi::ghostty_alloc(allocator, rgba.len()) };
    if buf.is_null() {
        return false;
    }
    unsafe {
        ptr::copy_nonoverlapping(rgba.as_ptr(), buf, rgba.len());
        *out = ffi::GhosttySysImage {
            width,
            height,
            data: buf,
            data_len: rgba.len(),
        };
    }
    true
}

/// Decode a PNG into tightly packed RGBA8 (first frame only for APNG).
pub(crate) fn decode_png_rgba(input: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(input),
        png::Limits {
            bytes: PNG_DECODE_LIMIT_BYTES,
        },
    );
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (info_w, info_h) = (reader.info().width as usize, reader.info().height as usize);
    let rgba_cap = info_w.checked_mul(info_h)?.checked_mul(4)?;
    if rgba_cap == 0 || rgba_cap > PNG_DECODE_LIMIT_BYTES {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width as usize, info.height as usize);
    let rgba_len = w.checked_mul(h)?.checked_mul(4)?;
    if rgba_len == 0 || rgba_len > PNG_DECODE_LIMIT_BYTES {
        return None;
    }
    let src = buf.get(..info.buffer_size())?;
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return None,
    };
    let row_bytes = w.checked_mul(channels)?;
    if info.bit_depth != png::BitDepth::Eight || info.line_size < row_bytes {
        return None;
    }
    if channels == 4 && info.line_size == row_bytes {
        if buf.len() >= rgba_len {
            buf.truncate(rgba_len);
            return Some((info.width, info.height, buf));
        }
        return None;
    }
    let mut rgba = Vec::with_capacity(rgba_len);
    for row in src.chunks_exact(info.line_size).take(h) {
        for px in row[..row_bytes].chunks_exact(channels) {
            match *px {
                [g] => rgba.extend_from_slice(&[g, g, g, 255]),
                [g, a] => rgba.extend_from_slice(&[g, g, g, a]),
                [r, g, b] => rgba.extend_from_slice(&[r, g, b, 255]),
                [r, g, b, a] => rgba.extend_from_slice(&[r, g, b, a]),
                _ => return None,
            }
        }
    }
    (rgba.len() == rgba_len).then_some((info.width, info.height, rgba))
}

impl Terminal {
    /// Enable/disable Kitty graphics and configure transmission media.
    ///
    /// Setting a zero storage limit disables the protocol and deletes all
    /// stored images and placements.
    pub fn set_kitty_graphics(&mut self, opts: &KittyGraphicsOptions) {
        install_png_decoder();
        let limit: u64 = opts.storage_limit_bytes;
        let enabled = limit > 0;
        let allow_file = enabled && opts.allow_file;
        let allow_shm = enabled && opts.allow_shared_mem;
        let temp_dir = std::env::temp_dir();
        let temp_dir = temp_dir.to_string_lossy();
        let temp_str = ffi::GhosttyString {
            ptr: temp_dir.as_ptr(),
            len: temp_dir.len(),
        };
        unsafe {
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,
                (&limit as *const u64).cast(),
            );
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
                (&allow_file as *const bool).cast(),
            );
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM,
                (&allow_shm as *const bool).cast(),
            );
            let temp_ptr: *const c_void = if enabled && opts.allow_temp_file {
                (&temp_str as *const ffi::GhosttyString).cast()
            } else {
                ptr::null()
            };
            ffi::ghostty_terminal_set(
                self.raw,
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE,
                temp_ptr,
            );
        }
    }

    /// Current Kitty image storage limit in bytes (`0` = disabled).
    pub fn kitty_storage_limit(&self) -> u64 {
        let mut out: u64 = 0;
        unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_KITTY_IMAGE_STORAGE_LIMIT,
                (&mut out as *mut u64).cast(),
            );
        }
        out
    }

    fn kitty_storage(&self) -> Option<ffi::GhosttyKittyGraphics> {
        let mut handle: ffi::GhosttyKittyGraphics = ptr::null_mut();
        let res = unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&mut handle as *mut ffi::GhosttyKittyGraphics).cast(),
            )
        };
        (res == ffi::GHOSTTY_SUCCESS && !handle.is_null()).then_some(handle)
    }

    /// Storage-wide generation stamp of the active screen; `0` means the
    /// storage was never mutated. Cheap enough to call after every PTY read.
    pub fn kitty_generation(&self) -> u64 {
        let Some(storage) = self.kitty_storage() else {
            return 0;
        };
        let mut generation: u64 = 0;
        unsafe {
            ffi::ghostty_kitty_graphics_get(
                storage,
                ffi::GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,
                (&mut generation as *mut u64).cast(),
            );
        }
        generation
    }

    /// Collect all visible, non-virtual placements of the active screen into
    /// `out` (cleared first), in storage iteration order.
    ///
    /// Returns `true` if storage contains any placement at all (including scrolled-off
    /// placements that might re-enter the viewport on scrollback).
    pub fn kitty_placements(&mut self, out: &mut Vec<KittyPlacement>) -> bool {
        out.clear();
        let Some(storage) = self.kitty_storage() else {
            return false;
        };
        if self.kitty_iter.is_null() {
            let res = unsafe {
                ffi::ghostty_kitty_graphics_placement_iterator_new(
                    ptr::null(),
                    &mut self.kitty_iter,
                )
            };
            if res != ffi::GHOSTTY_SUCCESS {
                self.kitty_iter = ptr::null_mut();
                return false;
            }
        }
        let res = unsafe {
            ffi::ghostty_kitty_graphics_get(
                storage,
                ffi::GHOSTTY_KITTY_GRAPHICS_DATA_PLACEMENT_ITERATOR,
                (&mut self.kitty_iter as *mut ffi::GhosttyKittyGraphicsPlacementIterator).cast(),
            )
        };
        if res != ffi::GHOSTTY_SUCCESS {
            return false;
        }
        let iter = self.kitty_iter;

        const KEYS: [i32; 6] = [
            ffi::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IMAGE_ID,
            ffi::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_PLACEMENT_ID,
            ffi::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_IS_VIRTUAL,
            ffi::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_X_OFFSET,
            ffi::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_Y_OFFSET,
            ffi::GHOSTTY_KITTY_GRAPHICS_PLACEMENT_DATA_Z,
        ];
        let mut any_in_storage = false;
        while unsafe { ffi::ghostty_kitty_graphics_placement_next(iter) } {
            any_in_storage = true;
            let (mut image_id, mut placement_id, mut is_virtual) = (0u32, 0u32, false);
            let (mut x_offset, mut y_offset, mut z) = (0u32, 0u32, 0i32);
            let mut values: [*mut c_void; 6] = [
                (&mut image_id as *mut u32).cast(),
                (&mut placement_id as *mut u32).cast(),
                (&mut is_virtual as *mut bool).cast(),
                (&mut x_offset as *mut u32).cast(),
                (&mut y_offset as *mut u32).cast(),
                (&mut z as *mut i32).cast(),
            ];
            let res = unsafe {
                ffi::ghostty_kitty_graphics_placement_get_multi(
                    iter,
                    KEYS.len(),
                    KEYS.as_ptr(),
                    values.as_mut_ptr(),
                    ptr::null_mut(),
                )
            };
            if res != ffi::GHOSTTY_SUCCESS || is_virtual {
                continue;
            }
            let image = unsafe { ffi::ghostty_kitty_graphics_image(storage, image_id) };
            if image.is_null() {
                continue;
            }
            let mut info = ffi::GhosttyKittyGraphicsPlacementRenderInfo::default();
            let res = unsafe {
                ffi::ghostty_kitty_graphics_placement_render_info(iter, image, self.raw, &mut info)
            };
            if res != ffi::GHOSTTY_SUCCESS
                || !info.viewport_visible
                || info.pixel_width == 0
                || info.pixel_height == 0
            {
                continue;
            }
            out.push(KittyPlacement {
                image_id,
                placement_id,
                image_generation: image_generation(image),
                z,
                layer: KittyLayer::from_z(z),
                viewport_col: info.viewport_col,
                viewport_row: info.viewport_row,
                x_offset,
                y_offset,
                pixel_width: info.pixel_width,
                pixel_height: info.pixel_height,
                source_x: info.source_x,
                source_y: info.source_y,
                source_width: info.source_width,
                source_height: info.source_height,
            });
        }
        any_in_storage
    }

    /// Borrow a stored image's decoded pixels. Returns `None` if the image does
    /// not exist or its payload is still pending (chunked transmission).
    pub fn kitty_image(&self, image_id: u32) -> Option<KittyImageRef<'_>> {
        let storage = self.kitty_storage()?;
        let image = unsafe { ffi::ghostty_kitty_graphics_image(storage, image_id) };
        if image.is_null() {
            return None;
        }
        let (mut width, mut height, mut format) = (0u32, 0u32, 0i32);
        let (mut len, mut generation) = (0usize, 0u64);
        let mut data_ptr: *const u8 = ptr::null();
        // DATA_PTR last: it is the only key that may legitimately fail (pending payload).
        const KEYS: [i32; 6] = [
            ffi::GHOSTTY_KITTY_IMAGE_DATA_WIDTH,
            ffi::GHOSTTY_KITTY_IMAGE_DATA_HEIGHT,
            ffi::GHOSTTY_KITTY_IMAGE_DATA_FORMAT,
            ffi::GHOSTTY_KITTY_IMAGE_DATA_DATA_LEN,
            ffi::GHOSTTY_KITTY_IMAGE_DATA_GENERATION,
            ffi::GHOSTTY_KITTY_IMAGE_DATA_DATA_PTR,
        ];
        let mut values: [*mut c_void; 6] = [
            (&mut width as *mut u32).cast(),
            (&mut height as *mut u32).cast(),
            (&mut format as *mut i32).cast(),
            (&mut len as *mut usize).cast(),
            (&mut generation as *mut u64).cast(),
            (&mut data_ptr as *mut *const u8).cast(),
        ];
        let res = unsafe {
            ffi::ghostty_kitty_graphics_image_get_multi(
                image,
                KEYS.len(),
                KEYS.as_ptr(),
                values.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        if res != ffi::GHOSTTY_SUCCESS || data_ptr.is_null() {
            return None;
        }
        let format = KittyImageFormat::from_raw(format)?;
        let expected_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(format.bytes_per_pixel())?;
        if len != expected_len {
            return None;
        }
        let data = unsafe { std::slice::from_raw_parts(data_ptr, len) };
        Some(KittyImageRef {
            id: image_id,
            generation,
            width,
            height,
            format,
            data,
        })
    }
}

fn image_generation(image: ffi::GhosttyKittyGraphicsImage) -> u64 {
    let mut generation: u64 = 0;
    let keys = [ffi::GHOSTTY_KITTY_IMAGE_DATA_GENERATION];
    let mut values: [*mut c_void; 1] = [(&mut generation as *mut u64).cast()];
    unsafe {
        ffi::ghostty_kitty_graphics_image_get_multi(
            image,
            1,
            keys.as_ptr(),
            values.as_mut_ptr(),
            ptr::null_mut(),
        );
    }
    generation
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(input: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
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

    fn apc(control: &str, payload: &[u8]) -> Vec<u8> {
        format!("\x1b_G{control};{}\x1b\\", b64(payload)).into_bytes()
    }

    fn rgba_2x2() -> Vec<u8> {
        vec![
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 255, 128,
        ]
    }

    fn encode_png(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, width, height);
            enc.set_color(color);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer.write_image_data(data).expect("png data");
        }
        out
    }

    #[test]
    fn layer_thresholds_match_header() {
        assert_eq!(KittyLayer::from_z(i32::MIN), KittyLayer::BelowBg);
        assert_eq!(KittyLayer::from_z(i32::MIN / 2 - 1), KittyLayer::BelowBg);
        assert_eq!(KittyLayer::from_z(i32::MIN / 2), KittyLayer::BelowText);
        assert_eq!(KittyLayer::from_z(-1), KittyLayer::BelowText);
        assert_eq!(KittyLayer::from_z(0), KittyLayer::AboveText);
        assert_eq!(KittyLayer::from_z(7), KittyLayer::AboveText);
    }

    #[test]
    fn untouched_storage_reports_generation_zero() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write(b"hello");
        assert_eq!(term.kitty_generation(), 0);
        let mut out = Vec::new();
        term.kitty_placements(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn raw_rgba_transmit_and_place() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write(b"\x1b[3;5H");
        term.vt_write(&apc("a=T,f=32,s=2,v=2,i=7,q=2", &rgba_2x2()));
        let generation = term.kitty_generation();
        assert!(generation > 0);

        let mut placements = Vec::new();
        term.kitty_placements(&mut placements);
        assert_eq!(placements.len(), 1);
        let p = placements[0];
        assert_eq!(p.image_id, 7);
        assert_eq!((p.viewport_col, p.viewport_row), (4, 2));
        assert_eq!((p.pixel_width, p.pixel_height), (2, 2));
        assert_eq!((p.source_width, p.source_height), (2, 2));
        assert_eq!(p.layer, KittyLayer::AboveText);
        assert!(p.image_generation > 0);

        let img = term.kitty_image(7).expect("image stored");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(img.format, KittyImageFormat::Rgba);
        assert_eq!(img.generation, p.image_generation);
        assert_eq!(img.data, rgba_2x2().as_slice());
    }

    #[test]
    fn png_transmit_is_decoded_to_rgba() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        let rgb = [10u8, 20, 30, 40, 50, 60, 70, 80, 90];
        let png_bytes = encode_png(3, 1, png::ColorType::Rgb, &rgb);
        term.vt_write(&apc("a=T,f=100,i=3,q=2", &png_bytes));
        let img = term.kitty_image(3).expect("png image stored");
        assert_eq!((img.width, img.height), (3, 1));
        assert_eq!(img.format, KittyImageFormat::Rgba);
        assert_eq!(
            img.data,
            &[10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255][..]
        );
    }

    #[test]
    fn decode_png_rgba_expands_gray_alpha() {
        let png_bytes = encode_png(2, 1, png::ColorType::GrayscaleAlpha, &[5, 6, 7, 8]);
        let (w, h, rgba) = decode_png_rgba(&png_bytes).expect("decode");
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![5, 5, 5, 6, 7, 7, 7, 8]);
        assert!(decode_png_rgba(b"not a png").is_none());
    }

    #[test]
    fn z_index_selects_layer() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write(&apc("a=T,f=32,s=2,v=2,i=1,z=-1,q=2", &rgba_2x2()));
        term.vt_write(&apc("a=T,f=32,s=2,v=2,i=2,z=-1073741825,q=2", &rgba_2x2()));
        let mut placements = Vec::new();
        term.kitty_placements(&mut placements);
        let layer_of = |id| {
            placements
                .iter()
                .find(|p| p.image_id == id)
                .map(|p| p.layer)
        };
        assert_eq!(layer_of(1), Some(KittyLayer::BelowText));
        assert_eq!(layer_of(2), Some(KittyLayer::BelowBg));
    }

    #[test]
    fn delete_clears_placements_and_bumps_generation() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write(&apc("a=T,f=32,s=2,v=2,i=9,q=2", &rgba_2x2()));
        let before = term.kitty_generation();
        term.vt_write(b"\x1b_Ga=d,d=A,q=2\x1b\\");
        assert!(term.kitty_generation() > before);
        let mut placements = Vec::new();
        term.kitty_placements(&mut placements);
        assert!(placements.is_empty());
        assert!(term.kitty_image(9).is_none());
    }

    #[test]
    fn scrolling_moves_placement_above_viewport_top() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        // 2x2 cells (20x40 px) placed at row 0.
        term.vt_write(&apc("a=T,f=32,s=2,v=2,c=2,r=2,i=4,q=2", &rgba_2x2()));
        term.vt_write(b"\x1b[10;1H\n");
        let mut placements = Vec::new();
        term.kitty_placements(&mut placements);
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].viewport_row, -1);
        assert_eq!(
            (placements[0].pixel_width, placements[0].pixel_height),
            (20, 40)
        );
        term.vt_write(b"\n\n");
        term.kitty_placements(&mut placements);
        assert!(
            placements.is_empty(),
            "fully scrolled-off placement is hidden"
        );
    }

    #[test]
    fn disabled_storage_rejects_images() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.set_kitty_graphics(&KittyGraphicsOptions::DISABLED);
        assert_eq!(term.kitty_storage_limit(), 0);
        term.vt_write(&apc("a=T,f=32,s=2,v=2,i=7,q=2", &rgba_2x2()));
        assert!(term.kitty_image(7).is_none());
        let mut placements = Vec::new();
        term.kitty_placements(&mut placements);
        assert!(placements.is_empty());
    }

    #[test]
    fn query_action_replies_on_pty() {
        let mut term = Terminal::new(40, 10, 10, 20).expect("terminal init");
        term.vt_write(&apc("a=q,i=31,s=1,v=1,f=24", &[0, 0, 0]));
        let reply = String::from_utf8(term.take_pty_writes().concat()).expect("utf8 reply");
        assert!(reply.contains("\x1b_Gi=31;OK\x1b\\"), "reply was {reply:?}");
    }
}
