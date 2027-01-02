//! Kitty Unicode placeholders: cells of `U+10EEEE` that show a slice of an image placed with
//! `a=p,U=1` (a virtual placement).
//!
//! A placeholder cell names its image in its foreground color (the low 24 bits, or a 256-color
//! index) and optionally its placement in its underline color. Combining diacritics after the
//! placeholder give the image row, the image column and the high 8 bits of the image id. Cells
//! that continue the one before them may leave the diacritics out. A run of such cells on one
//! row becomes one [`KittyPlacement`] covering that slice of the image, so a client draws it the
//! way it draws any other placement.
//!
//! The decoding and the fitting of the image into the placement's cells follow Ghostty
//! (`src/terminal/kitty/graphics_unicode.zig`), which follows kitty.

use crate::ffi;
use crate::kitty_graphics::{KittyLayer, KittyPlacement};

/// The Unicode placeholder codepoint.
pub const KITTY_PLACEHOLDER: u32 = 0x10EEEE;

/// Placeholder images draw above cell backgrounds and below text, where Ghostty draws them.
const PLACEHOLDER_Z: i32 = -1;

/// A virtual placement: the cells an image is fitted into (`0` = from the image size).
#[derive(Debug, Clone, Copy)]
pub(crate) struct VirtualPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub columns: u32,
    pub rows: u32,
}

/// An image as far as fitting it into cells needs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageSize {
    pub width: u32,
    pub height: u32,
    pub generation: u64,
}

/// What one placeholder cell says. `None` fields were left out.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlaceholderCell {
    pub image_id_low: u32,
    pub image_id_high: Option<u32>,
    pub placement_id: Option<u32>,
    pub row: Option<u32>,
    pub col: Option<u32>,
}

impl PlaceholderCell {
    /// Decode a placeholder cell from its foreground and underline colors (as image and
    /// placement ids) and the diacritics after the placeholder. Unknown diacritics count as
    /// left out, as in kitty.
    pub fn decode(fg_id: u32, underline_id: u32, diacritics: &[u32]) -> Self {
        let index = |i: usize| diacritics.get(i).and_then(|&cp| diacritic_index(cp));
        Self {
            image_id_low: fg_id,
            image_id_high: index(2).filter(|&h| h <= 0xFF),
            placement_id: (underline_id != 0).then_some(underline_id),
            row: index(0),
            col: index(1),
        }
    }
}

/// A run of placeholder cells on one row that show consecutive columns of one image row.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlaceholderRun {
    /// Viewport column of the run's first cell.
    pub x: u16,
    first: PlaceholderCell,
    row: u32,
    col: u32,
    width: u32,
}

impl PlaceholderRun {
    pub fn start(x: u16, cell: PlaceholderCell) -> Self {
        Self {
            x,
            first: cell,
            row: cell.row.unwrap_or(0),
            col: cell.col.unwrap_or(0),
            width: 1,
        }
    }

    /// Extend the run with the next cell on the row; `false` when that cell starts a new run.
    pub fn append(&mut self, next: &PlaceholderCell) -> bool {
        let continues = next.image_id_low == self.first.image_id_low
            && next.placement_id == self.first.placement_id
            && next.row.is_none_or(|r| r == self.row)
            && next
                .col
                .is_none_or(|c| Some(c) == self.col.checked_add(self.width))
            && next
                .image_id_high
                .is_none_or(|h| Some(h) == self.first.image_id_high);
        if continues {
            self.width += 1;
        }
        continues
    }

    pub fn image_id(&self) -> u32 {
        self.first.image_id_low | (self.first.image_id_high.unwrap_or(0) << 24)
    }

    pub fn placement_id(&self) -> u32 {
        self.first.placement_id.unwrap_or(0)
    }

    /// The virtual placement this run shows: the one with its placement id, or the image's
    /// first virtual placement when the run names none.
    pub fn find_placement<'a>(&self, all: &'a [VirtualPlacement]) -> Option<&'a VirtualPlacement> {
        let (image_id, placement_id) = (self.image_id(), self.placement_id());
        all.iter().find(|v| {
            v.image_id == image_id && (placement_id == 0 || v.placement_id == placement_id)
        })
    }

    /// The run's part of `image`, fitted into `placement`'s cells with its aspect ratio kept and
    /// centered, as a placement at viewport row `y`. `None` when none of the image falls in it.
    pub fn render(
        &self,
        y: u16,
        placement: &VirtualPlacement,
        image: ImageSize,
        cell_width: u32,
        cell_height: u32,
    ) -> Option<KittyPlacement> {
        if image.width == 0 || image.height == 0 || cell_width == 0 || cell_height == 0 {
            return None;
        }
        // The placement's size in cells; a missing side fits the image at its own size.
        let grid_rows = match placement.rows {
            0 => image.height.div_ceil(cell_height),
            r => r,
        };
        let grid_cols = match placement.columns {
            0 => image.width.div_ceil(cell_width),
            c => c,
        };
        let max = u32::from(u16::MAX);
        if grid_rows == 0 || grid_cols == 0 || grid_rows > max || grid_cols > max {
            return None;
        }
        let (img_w, img_h) = (f64::from(image.width), f64::from(image.height));
        let grid_w = f64::from(grid_cols) * f64::from(cell_width);
        let grid_h = f64::from(grid_rows) * f64::from(cell_height);

        // Scale the image to fit the placement and center it: padding on two sides.
        let (scale, pad_x, pad_y) = if img_w * grid_h > img_h * grid_w {
            let scale = grid_w / img_w;
            (scale, 0.0, (grid_h - img_h * scale) / 2.0)
        } else {
            let scale = grid_h / img_h;
            (scale, (grid_w - img_w * scale) / 2.0, 0.0)
        };
        // The run's slice of the padded image on each axis, trimmed to the image itself: the
        // padding has no pixels.
        let mut across = Span::of_run(
            self.col,
            self.width,
            grid_cols,
            img_w,
            pad_x / scale,
            cell_width,
        );
        let mut down = Span::of_run(self.row, 1, grid_rows, img_h, pad_y / scale, cell_height);
        across.trim(img_w, scale);
        down.trim(img_h, scale);
        if across.len <= 0.0 || down.len <= 0.0 {
            return None;
        }

        let px = |v: f64| v.round().max(0.0) as u32;
        let rendered = KittyPlacement {
            image_id: self.image_id(),
            placement_id: self.placement_id(),
            image_generation: image.generation,
            z: PLACEHOLDER_Z,
            layer: KittyLayer::from_z(PLACEHOLDER_Z),
            viewport_col: i32::from(self.x),
            viewport_row: i32::from(y),
            x_offset: px(across.offset * scale),
            y_offset: px(down.offset * scale),
            pixel_width: px(across.dest),
            pixel_height: px(down.dest),
            source_x: px(across.start),
            source_y: px(down.start),
            source_width: px(across.len),
            source_height: px(down.len),
        };
        (rendered.pixel_width > 0 && rendered.pixel_height > 0).then_some(rendered)
    }
}

/// One axis of a run's slice of an image fitted into its placement's cells.
struct Span {
    /// Start and length in the padded image (the image with the centering padding added on
    /// both sides), in image pixels.
    start: f64,
    len: f64,
    /// Padding on either side of the image, in image pixels.
    pad: f64,
    /// Length on screen, in pixels.
    dest: f64,
    /// How far into the run's cells the image starts, in image pixels.
    offset: f64,
}

impl Span {
    /// The slice that cells `index..index + cells` of a placement `grid` cells long show of an
    /// image `image` pixels long with `pad` pixels of padding on either side.
    fn of_run(index: u32, cells: u32, grid: u32, image: f64, pad: f64, cell_px: u32) -> Self {
        let padded = image + pad * 2.0;
        let grid = f64::from(grid);
        Self {
            start: padded * (f64::from(index) / grid),
            len: padded * (f64::from(cells) / grid),
            pad,
            dest: f64::from(cells) * f64::from(cell_px),
            offset: 0.0,
        }
    }

    /// Cut the padding off the slice, shrinking what it covers on screen to match (`scale`
    /// screen pixels per image pixel). Afterwards `start` and `len` are in image pixels.
    fn trim(&mut self, image: f64, scale: f64) {
        let padded = image + self.pad * 2.0;
        if self.start < self.pad {
            // Begins in the leading padding: the image starts `offset` into the cells.
            let skipped = self.pad - self.start;
            self.len -= skipped;
            self.offset = skipped;
            self.dest -= skipped * scale;
            self.start = 0.0;
            // Spans both paddings.
            if self.len > image {
                self.len = image;
                self.dest = image * scale;
            }
        } else if self.start + self.len > padded - self.pad {
            // Ends in the trailing padding.
            self.start -= self.pad;
            self.len = image - self.start;
            self.dest = self.len * scale;
        } else {
            self.start -= self.pad;
        }
    }
}

/// Kitty image/placement id carried by a cell color: a 256-color index, or the 24 bits of an
/// RGB color.
pub(crate) fn color_to_id(color: ffi::GhosttyStyleColor) -> u32 {
    match color.tag {
        ffi::GHOSTTY_STYLE_COLOR_PALETTE => u32::from(unsafe { color.value.palette }),
        ffi::GHOSTTY_STYLE_COLOR_RGB => {
            let rgb = unsafe { color.value.rgb };
            (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b)
        }
        _ => 0,
    }
}

/// The value a row/column diacritic stands for: its index in kitty's table.
fn diacritic_index(cp: u32) -> Option<u32> {
    DIACRITICS.binary_search(&cp).ok().map(|i| i as u32)
}

/// kitty's `rowcolumn-diacritics.txt`: the diacritic at index `n` encodes the number `n`.
const DIACRITICS: [u32; 297] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615,
    0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
    0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB,
    0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
    0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822,
    0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71,
    0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4,
    0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
    0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7,
    0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2,
    0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE,
    0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1,
    0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED,
    0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1,
    0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186,
    0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];

impl crate::Terminal {
    /// Append a placement for each run of placeholder cells in the viewport that shows one of
    /// `virtuals` (the active screen's virtual placements, from `storage`).
    pub(crate) fn push_placeholder_placements(
        &self,
        storage: ffi::GhosttyKittyGraphics,
        virtuals: &[VirtualPlacement],
        out: &mut Vec<KittyPlacement>,
    ) {
        let (cols, rows, cell_w, cell_h) = {
            let cb = self.callbacks_ref();
            (cb.cols, cb.rows, cb.cell_width_px, cb.cell_height_px)
        };
        let mut emit = |run: &PlaceholderRun, y: u16| {
            let Some(placement) = run.find_placement(virtuals) else {
                return;
            };
            let Some(image) = image_size(storage, run.image_id()) else {
                return;
            };
            if let Some(p) = run.render(y, placement, image, cell_w, cell_h) {
                out.push(p);
            }
        };
        for y in 0..rows {
            let Some(mut gref) = self.viewport_grid_ref(y) else {
                continue;
            };
            if !row_has_placeholder(&gref) {
                continue;
            }
            let mut run: Option<PlaceholderRun> = None;
            for x in 0..cols {
                gref.x = x;
                let cell = placeholder_cell(&gref);
                if let (Some(r), Some(c)) = (run.as_mut(), cell.as_ref())
                    && r.append(c)
                {
                    continue;
                }
                if let Some(r) = run.take() {
                    emit(&r, y);
                }
                run = cell.map(|c| PlaceholderRun::start(x, c));
            }
            if let Some(r) = run {
                emit(&r, y);
            }
        }
    }

    /// Reference to the first cell of viewport row `y`.
    fn viewport_grid_ref(&self, y: u16) -> Option<ffi::GhosttyGridRef> {
        let point = ffi::GhosttyPoint {
            tag: ffi::GHOSTTY_POINT_TAG_VIEWPORT,
            value: ffi::GhosttyPointValue {
                coordinate: ffi::GhosttyPointCoordinate {
                    x: 0,
                    y: u32::from(y),
                },
            },
        };
        let mut gref = ffi::GhosttyGridRef::default();
        let res = unsafe { ffi::ghostty_terminal_grid_ref(self.raw, point, &mut gref) };
        (res == ffi::GHOSTTY_SUCCESS).then_some(gref)
    }
}

/// Whether the row under `gref` holds a placeholder cell (a flag `libghostty-vt` keeps per row).
fn row_has_placeholder(gref: &ffi::GhosttyGridRef) -> bool {
    let mut raw_row: ffi::GhosttyRow = 0;
    if unsafe { ffi::ghostty_grid_ref_row(gref, &mut raw_row) } != ffi::GHOSTTY_SUCCESS {
        return false;
    }
    let mut has = false;
    unsafe {
        ffi::ghostty_row_get(
            raw_row,
            ffi::GHOSTTY_ROW_DATA_KITTY_VIRTUAL_PLACEHOLDER,
            (&mut has as *mut bool).cast(),
        );
    }
    has
}

/// The placeholder cell under `gref`, or `None` for any other cell.
fn placeholder_cell(gref: &ffi::GhosttyGridRef) -> Option<PlaceholderCell> {
    let mut raw_cell: ffi::GhosttyCell = 0;
    if unsafe { ffi::ghostty_grid_ref_cell(gref, &mut raw_cell) } != ffi::GHOSTTY_SUCCESS {
        return None;
    }
    let mut codepoint: u32 = 0;
    unsafe {
        ffi::ghostty_cell_get(
            raw_cell,
            ffi::GHOSTTY_CELL_DATA_CODEPOINT,
            (&mut codepoint as *mut u32).cast(),
        );
    }
    if codepoint != KITTY_PLACEHOLDER {
        return None;
    }
    let mut style = ffi::GhosttyStyle::default();
    if unsafe { ffi::ghostty_grid_ref_style(gref, &mut style) } != ffi::GHOSTTY_SUCCESS {
        return None;
    }
    // The placeholder, then at most three diacritics that mean something; more are ignored.
    let mut cps = [0u32; 4];
    let mut len: usize = 0;
    let res =
        unsafe { ffi::ghostty_grid_ref_graphemes(gref, cps.as_mut_ptr(), cps.len(), &mut len) };
    let diacritics: &[u32] = match res {
        ffi::GHOSTTY_SUCCESS => cps.get(1..len.min(cps.len())).unwrap_or(&[]),
        ffi::GHOSTTY_OUT_OF_SPACE => {
            // More than three diacritics: read them all and keep the first three.
            let mut all = vec![0u32; len];
            let mut len2: usize = 0;
            let res = unsafe {
                ffi::ghostty_grid_ref_graphemes(gref, all.as_mut_ptr(), all.len(), &mut len2)
            };
            if res == ffi::GHOSTTY_SUCCESS {
                let n = len2.min(cps.len());
                cps[..n].copy_from_slice(&all[..n]);
                cps.get(1..n).unwrap_or(&[])
            } else {
                &[]
            }
        }
        _ => &[],
    };
    Some(PlaceholderCell::decode(
        color_to_id(style.fg_color),
        color_to_id(style.underline_color),
        diacritics,
    ))
}

/// Size and generation of a stored image whose pixels have arrived.
fn image_size(storage: ffi::GhosttyKittyGraphics, image_id: u32) -> Option<ImageSize> {
    let image = unsafe { ffi::ghostty_kitty_graphics_image(storage, image_id) };
    if image.is_null() {
        return None;
    }
    let (mut width, mut height, mut generation) = (0u32, 0u32, 0u64);
    let mut pixels = ffi::GhosttyString::default();
    // PIXELS last: it fails while the payload is still arriving.
    const KEYS: [i32; 4] = [
        ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH,
        ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT,
        ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION,
        ffi::GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS,
    ];
    let mut values: [*mut std::ffi::c_void; 4] = [
        (&mut width as *mut u32).cast(),
        (&mut height as *mut u32).cast(),
        (&mut generation as *mut u64).cast(),
        (&mut pixels as *mut ffi::GhosttyString).cast(),
    ];
    let res = unsafe {
        ffi::ghostty_kitty_graphics_image_get_multi(
            image,
            KEYS.len(),
            KEYS.as_ptr(),
            values.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    (res == ffi::GHOSTTY_SUCCESS && !pixels.ptr.is_null()).then_some(ImageSize {
        width,
        height,
        generation,
    })
}
