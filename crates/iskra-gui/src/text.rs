//! Font discovery, HarfBuzz/rustybuzz ligature shaping, per-pane row caching, and RGBA8 glyph atlas.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use cosmic_text::{
    Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent,
    Weight, Wrap,
};
use iskra_vt::{Cell, CellWidth};

pub const ATLAS_SIZE: u32 = 2048;

#[derive(Debug, Clone, Copy)]
pub struct CellMetrics {
    pub width: f32,
    pub height: f32,
    pub font_size: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct AtlasEntry {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub is_color: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct PositionedGlyph {
    pub x: f32,
    pub y: f32,
    pub entry: AtlasEntry,
    pub color: [f32; 4],
}

/// Dirty horizontal band of the glyph atlas needing GPU upload.
pub struct AtlasDirtyBand<'a> {
    pub y: u32,
    pub height: u32,
    pub pixels: &'a [u8],
}

#[derive(Default)]
struct CachedRow {
    hash: u64,
    origin_x_bits: u32,
    origin_y_bits: u32,
    glyphs: Vec<PositionedGlyph>,
}

pub struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
    scratch_buffer: Buffer,
    family_name: String,
    metrics: CellMetrics,
    atlas_pixels: Vec<u8>,
    dirty_y_min: u32,
    dirty_y_max: u32,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    atlas_generation: u64,
    entries: HashMap<CacheKey, Option<AtlasEntry>>,
    row_cache: HashMap<(u64, usize), CachedRow>,
}

impl TextEngine {
    pub fn new(font_size_pt: f32, scale_factor: f32) -> Self {
        let mut font_system = FontSystem::new();
        let swash_cache = SwashCache::new();
        let family_name = pick_font_family(&font_system);
        let font_px = (font_size_pt * (96.0 / 72.0) * scale_factor)
            .round()
            .max(8.0);
        let metrics = measure_cell(&mut font_system, &family_name, font_px);
        let mut scratch_buffer = Buffer::new(
            &mut font_system,
            Metrics::new(metrics.font_size, metrics.height),
        );
        scratch_buffer.set_wrap(&mut font_system, Wrap::None);
        scratch_buffer.set_size(&mut font_system, None, None);

        Self {
            font_system,
            swash_cache,
            scratch_buffer,
            family_name,
            metrics,
            atlas_pixels: vec![0u8; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize],
            dirty_y_min: 0,
            dirty_y_max: ATLAS_SIZE,
            shelf_x: 1,
            shelf_y: 1,
            shelf_h: 0,
            atlas_generation: 0,
            entries: HashMap::new(),
            row_cache: HashMap::new(),
        }
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    pub fn set_scale(&mut self, font_size_pt: f32, scale_factor: f32) {
        let font_px = (font_size_pt * (96.0 / 72.0) * scale_factor)
            .round()
            .max(8.0);
        if (font_px - self.metrics.font_size).abs() < 0.25 {
            return;
        }
        self.metrics = measure_cell(&mut self.font_system, &self.family_name, font_px);
        self.scratch_buffer.set_metrics(
            &mut self.font_system,
            Metrics::new(self.metrics.font_size, self.metrics.height),
        );
        self.clear_atlas();
    }

    pub fn clear_atlas(&mut self) {
        self.atlas_pixels.fill(0);
        self.shelf_x = 1;
        self.shelf_y = 1;
        self.shelf_h = 0;
        self.atlas_generation = self.atlas_generation.wrapping_add(1);
        self.entries.clear();
        self.row_cache.clear();
        self.dirty_y_min = 0;
        self.dirty_y_max = ATLAS_SIZE;
    }

    pub fn prune_panes(&mut self, keep: &HashSet<u64>) {
        self.row_cache
            .retain(|(pane_id, _), _| keep.contains(pane_id));
    }

    pub fn take_dirty_atlas(&mut self) -> Option<AtlasDirtyBand<'_>> {
        if self.dirty_y_min < self.dirty_y_max {
            let y = self.dirty_y_min;
            let height = self.dirty_y_max - self.dirty_y_min;
            self.dirty_y_min = ATLAS_SIZE;
            self.dirty_y_max = 0;
            let start = (y * ATLAS_SIZE * 4) as usize;
            let end = ((y + height) * ATLAS_SIZE * 4) as usize;
            Some(AtlasDirtyBand {
                y,
                height,
                pixels: &self.atlas_pixels[start..end],
            })
        } else {
            None
        }
    }

    /// Shape a single terminal row for `pane_id`, reusing cached shaped runs whenever
    /// the row's cells and screen origin haven't changed.
    pub fn shape_row_cached(
        &mut self,
        pane_id: u64,
        row_idx: usize,
        row_cells: &[Cell],
        origin_x: f32,
        origin_y: f32,
        out: &mut Vec<PositionedGlyph>,
    ) {
        let key = (pane_id, row_idx);
        let hash = hash_row(row_cells);
        let ox_bits = origin_x.to_bits();
        let oy_bits = origin_y.to_bits();

        if let Some(cached) = self.row_cache.get(&key)
            && cached.hash == hash
            && cached.origin_x_bits == ox_bits
            && cached.origin_y_bits == oy_bits
        {
            out.extend_from_slice(&cached.glyphs);
            return;
        }

        let gen_before = self.atlas_generation;
        let mut glyphs = self
            .row_cache
            .remove(&key)
            .map(|c| c.glyphs)
            .unwrap_or_default();
        glyphs.clear();
        self.shape_row_uncached(row_cells, origin_x, origin_y, &mut glyphs);
        out.extend_from_slice(&glyphs);

        if self.atlas_generation == gen_before {
            self.row_cache.insert(
                key,
                CachedRow {
                    hash,
                    origin_x_bits: ox_bits,
                    origin_y_bits: oy_bits,
                    glyphs,
                },
            );
        }
    }

    fn shape_row_uncached(
        &mut self,
        row_cells: &[Cell],
        origin_x: f32,
        origin_y: f32,
        out: &mut Vec<PositionedGlyph>,
    ) {
        let cols = row_cells.len();
        let mut col = 0;
        let mut run_text = String::with_capacity(cols);

        while col < cols {
            let cell = &row_cells[col];
            if matches!(cell.width, CellWidth::SpacerTail | CellWidth::SpacerHead)
                || cell.invisible
                || cell.text.is_empty()
                || cell.text == " "
            {
                col += 1;
                continue;
            }

            let start_col = col;
            let bold = cell.bold;
            let italic = cell.italic;
            let faint = cell.faint;
            let fg = cell.fg;

            run_text.clear();
            while col < cols {
                let c = &row_cells[col];
                if matches!(c.width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                    col += 1;
                    continue;
                }
                if c.invisible
                    || c.text.is_empty()
                    || c.bold != bold
                    || c.italic != italic
                    || c.faint != faint
                    || c.fg != fg
                {
                    break;
                }
                if c.text == " " {
                    break;
                }
                run_text.push_str(&c.text);
                col += 1;
            }

            if run_text.is_empty() {
                continue;
            }

            let alpha = if faint { 0.65 } else { 1.0 };
            let color = fg.to_f32_rgba(alpha);
            let run_x = origin_x + start_col as f32 * self.metrics.width;
            self.shape_text_run(&run_text, run_x, origin_y, bold, italic, color, out);
        }
    }

    /// Shape an arbitrary UI chrome label (tab bar, floating popup title/body, status badges).
    pub fn shape_label(
        &mut self,
        text: &str,
        pos: (f32, f32),
        bold: bool,
        color: [f32; 4],
        out: &mut Vec<PositionedGlyph>,
    ) -> f32 {
        self.shape_text_run(text, pos.0, pos.1, bold, false, color, out)
    }

    #[allow(clippy::too_many_arguments)]
    fn shape_text_run(
        &mut self,
        text: &str,
        origin_x: f32,
        origin_y: f32,
        bold: bool,
        italic: bool,
        color: [f32; 4],
        out: &mut Vec<PositionedGlyph>,
    ) -> f32 {
        let attrs = Attrs::new()
            .family(Family::Name(&self.family_name))
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });

        self.scratch_buffer
            .set_text(&mut self.font_system, text, &attrs, Shaping::Advanced);
        self.scratch_buffer
            .shape_until_scroll(&mut self.font_system, false);

        let mut pending: Vec<(CacheKey, i32, i32)> = Vec::new();
        let mut advance_w = 0.0f32;
        for run in self.scratch_buffer.layout_runs() {
            advance_w = advance_w.max(run.line_w);
            for glyph in run.glyphs.iter() {
                let physical = glyph.physical((origin_x, origin_y + run.line_y), 1.0);
                pending.push((physical.cache_key, physical.x, physical.y));
            }
        }

        for (key, px, py) in pending {
            if let Some(entry) = self.get_or_rasterize(key) {
                out.push(PositionedGlyph {
                    x: (px + entry.left) as f32,
                    y: (py - entry.top) as f32,
                    entry,
                    color,
                });
            }
        }
        advance_w
    }

    fn get_or_rasterize(&mut self, key: CacheKey) -> Option<AtlasEntry> {
        if let Some(&cached) = self.entries.get(&key) {
            return cached;
        }

        let image = self
            .swash_cache
            .get_image_uncached(&mut self.font_system, key)?;
        let w = image.placement.width;
        let h = image.placement.height;
        if w == 0 || h == 0 {
            self.entries.insert(key, None);
            return None;
        }

        let pad = 1;
        if self.shelf_x + w + pad >= ATLAS_SIZE {
            self.shelf_x = 1;
            self.shelf_y += self.shelf_h + pad;
            self.shelf_h = 0;
        }
        if self.shelf_y + h + pad >= ATLAS_SIZE {
            self.clear_atlas();
        }

        let ax = self.shelf_x;
        let ay = self.shelf_y;
        self.shelf_x += w + pad;
        self.shelf_h = self.shelf_h.max(h);

        let is_color = matches!(image.content, SwashContent::Color);
        match image.content {
            SwashContent::Mask => {
                for row in 0..h {
                    for col in 0..w {
                        let a = image.data[(row * w + col) as usize];
                        let dst = (((ay + row) * ATLAS_SIZE + (ax + col)) * 4) as usize;
                        self.atlas_pixels[dst] = 255;
                        self.atlas_pixels[dst + 1] = 255;
                        self.atlas_pixels[dst + 2] = 255;
                        self.atlas_pixels[dst + 3] = a;
                    }
                }
            }
            SwashContent::Color => {
                for row in 0..h {
                    for col in 0..w {
                        let src = ((row * w + col) * 4) as usize;
                        let dst = (((ay + row) * ATLAS_SIZE + (ax + col)) * 4) as usize;
                        self.atlas_pixels[dst..dst + 4].copy_from_slice(&image.data[src..src + 4]);
                    }
                }
            }
            SwashContent::SubpixelMask => {
                for row in 0..h {
                    for col in 0..w {
                        let src = ((row * w + col) * 4) as usize;
                        let a = ((image.data[src] as u16
                            + image.data[src + 1] as u16
                            + image.data[src + 2] as u16)
                            / 3) as u8;
                        let dst = (((ay + row) * ATLAS_SIZE + (ax + col)) * 4) as usize;
                        self.atlas_pixels[dst] = 255;
                        self.atlas_pixels[dst + 1] = 255;
                        self.atlas_pixels[dst + 2] = 255;
                        self.atlas_pixels[dst + 3] = a;
                    }
                }
            }
        }

        self.dirty_y_min = self.dirty_y_min.min(ay);
        self.dirty_y_max = self.dirty_y_max.max(ay + h);

        let entry = AtlasEntry {
            x: ax,
            y: ay,
            width: w,
            height: h,
            left: image.placement.left,
            top: image.placement.top,
            is_color,
        };
        self.entries.insert(key, Some(entry));
        Some(entry)
    }
}

fn hash_row(row_cells: &[Cell]) -> u64 {
    let mut h = DefaultHasher::new();
    row_cells.len().hash(&mut h);
    for c in row_cells {
        c.text.hash(&mut h);
        c.fg.r.hash(&mut h);
        c.fg.g.hash(&mut h);
        c.fg.b.hash(&mut h);
        let flags = (c.bold as u8)
            | ((c.italic as u8) << 1)
            | ((c.faint as u8) << 2)
            | ((c.invisible as u8) << 3)
            | ((c.width as u8) << 4);
        flags.hash(&mut h);
    }
    h.finish()
}

fn pick_font_family(font_system: &FontSystem) -> String {
    let preferred = [
        "JetBrains Mono Nerd Font",
        "JetBrainsMono Nerd Font",
        "JetBrains Mono",
        "DejaVu Sans Mono",
    ];
    for name in preferred {
        if font_system.db().faces().any(|f| {
            f.families
                .iter()
                .any(|(fam, _)| fam.eq_ignore_ascii_case(name))
        }) {
            return name.to_string();
        }
    }
    "monospace".to_string()
}

fn measure_cell(font_system: &mut FontSystem, family_name: &str, font_px: f32) -> CellMetrics {
    let line_height = (font_px * 1.25).ceil();
    let mut buffer = Buffer::new(font_system, Metrics::new(font_px, line_height));
    buffer.set_wrap(font_system, Wrap::None);
    buffer.set_size(font_system, None, None);
    let attrs = Attrs::new().family(Family::Name(family_name));
    buffer.set_text(font_system, "M", &attrs, Shaping::Advanced);
    buffer.shape_until_scroll(font_system, false);

    let cell_w = buffer
        .layout_runs()
        .next()
        .and_then(|r| r.glyphs.first().map(|g| g.w))
        .unwrap_or(font_px * 0.6)
        .round()
        .max(4.0);

    CellMetrics {
        width: cell_w,
        height: line_height,
        font_size: font_px,
    }
}
