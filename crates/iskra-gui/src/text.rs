//! Font discovery, HarfBuzz/rustybuzz ligature shaping, content-addressed row caching,
//! O(1) ASCII non-ligature fast path, and RGBA8 glyph atlas.

use std::collections::{HashMap, HashSet};

use cosmic_text::{
    Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent,
    Weight, Wrap,
};
use iskra_vt::{Cell, CellWidth, hash_row_cells};

use crate::{block_elements, box_drawing};

pub const ATLAS_SIZE: u32 = 2048;
const MAX_CACHED_ROWS: usize = 1024;
const ASCII_MIN: u8 = 0x21;
const ASCII_MAX: u8 = 0x7E;
const ASCII_COUNT: usize = (ASCII_MAX - ASCII_MIN + 1) as usize;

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

/// Per-frame text-shaping telemetry (used by `ISKRA_DEBUG_RENDER=1`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ShapeStats {
    pub row_hits: u32,
    pub row_misses: u32,
    pub ascii_fast_runs: u32,
    pub harfbuzz_runs: u32,
}

#[derive(Clone, Copy)]
struct CachedAsciiGlyph {
    entry: AtlasEntry,
    dx: f32,
    dy: f32,
}

#[derive(Clone, Copy)]
struct RelativeGlyph {
    dx: f32,
    dy: f32,
    entry: AtlasEntry,
    color: [f32; 4],
}

struct CachedRow {
    last_used: u64,
    glyphs: Vec<RelativeGlyph>,
}

pub struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
    scratch_buffer: Buffer,
    family_name: String,
    line_height_mult: f32,
    metrics: CellMetrics,
    atlas_pixels: Vec<u8>,
    dirty_y_min: u32,
    dirty_y_max: u32,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    atlas_generation: u64,
    entries: HashMap<CacheKey, Option<AtlasEntry>>,
    /// Flat O(1) cache for single printable ASCII glyphs (`0x21..=0x7E` x 4 bold/italic variants).
    ascii_cache: Vec<Option<Option<CachedAsciiGlyph>>>,
    /// O(1) cache for single-char or repeated-char non-ASCII glyphs (Nerd Font icons, `ą`, etc.).
    char_cache: HashMap<(char, u8), Option<CachedAsciiGlyph>>,
    /// O(1) cache for contiguous narrow HarfBuzz runs (ASCII operator ligatures like `->`, `::`, `//`, `==`).
    run_cache: HashMap<(String, u8), Vec<CachedAsciiGlyph>>,
    /// Procedurally rasterized, exactly cell-sized Block Elements (`█▀▄▌▐▖…`) and Box Drawing
    /// (`─│┌╭═╬…`); see `block_elements` and `box_drawing`.
    builtin_cache: HashMap<char, Option<AtlasEntry>>,
    /// Content-addressed row cache keyed by row hash so vertical scrolling (`Ctrl+d`/`Ctrl+u`)
    /// reuses already-shaped rows at any screen Y without re-shaping.
    row_cache: HashMap<u64, CachedRow>,
    scratch_run_text: String,
    scratch_byte_to_col: Vec<usize>,
    cache_tick: u64,
    stats: ShapeStats,
}

impl TextEngine {
    pub fn new(font_size_pt: f32, scale_factor: f32) -> Self {
        Self::with_options(None, font_size_pt, 1.25, scale_factor)
    }

    pub fn with_options(
        family_override: Option<&str>,
        font_size_pt: f32,
        line_height_mult: f32,
        scale_factor: f32,
    ) -> Self {
        let mut font_system = FontSystem::new();
        let swash_cache = SwashCache::new();
        let family_name = pick_font_family(&font_system, family_override);
        let line_height_mult = line_height_mult.clamp(0.9, 2.5);
        let font_px = (font_size_pt * (96.0 / 72.0) * scale_factor)
            .round()
            .max(8.0);
        let metrics = measure_cell(&mut font_system, &family_name, font_px, line_height_mult);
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
            line_height_mult,
            metrics,
            atlas_pixels: vec![0u8; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize],
            dirty_y_min: 0,
            dirty_y_max: ATLAS_SIZE,
            shelf_x: 1,
            shelf_y: 1,
            shelf_h: 0,
            atlas_generation: 0,
            entries: HashMap::new(),
            ascii_cache: vec![None; ASCII_COUNT * 4],
            char_cache: HashMap::with_capacity(128),
            run_cache: HashMap::with_capacity(256),
            builtin_cache: HashMap::with_capacity(32),
            row_cache: HashMap::with_capacity(256),
            scratch_run_text: String::with_capacity(256),
            scratch_byte_to_col: Vec::with_capacity(256),
            cache_tick: 0,
            stats: ShapeStats::default(),
        }
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    pub fn family_name(&self) -> &str {
        &self.family_name
    }

    pub fn atlas_generation(&self) -> u64 {
        self.atlas_generation
    }

    pub fn take_stats(&mut self) -> ShapeStats {
        std::mem::take(&mut self.stats)
    }

    pub fn set_scale(&mut self, font_size_pt: f32, scale_factor: f32) {
        let family = self.family_name.clone();
        self.reconfigure(
            Some(&family),
            font_size_pt,
            self.line_height_mult,
            scale_factor,
        );
    }

    /// Reconfigure font family, point size, line-height multiplier, and HiDPI scale factor.
    /// Returns `true` when metrics or family changed (and clears/rebuilds the glyph atlas).
    pub fn reconfigure(
        &mut self,
        family_override: Option<&str>,
        font_size_pt: f32,
        line_height_mult: f32,
        scale_factor: f32,
    ) -> bool {
        let new_family = pick_font_family(&self.font_system, family_override);
        let new_lh_mult = line_height_mult.clamp(0.9, 2.5);
        let font_px = (font_size_pt * (96.0 / 72.0) * scale_factor)
            .round()
            .max(8.0);
        if new_family == self.family_name
            && (font_px - self.metrics.font_size).abs() < 0.25
            && (new_lh_mult - self.line_height_mult).abs() < 0.005
        {
            return false;
        }
        self.family_name = new_family;
        self.line_height_mult = new_lh_mult;
        self.metrics = measure_cell(
            &mut self.font_system,
            &self.family_name,
            font_px,
            self.line_height_mult,
        );
        self.scratch_buffer.set_metrics(
            &mut self.font_system,
            Metrics::new(self.metrics.font_size, self.metrics.height),
        );
        self.clear_atlas();
        true
    }

    pub fn clear_atlas(&mut self) {
        self.atlas_pixels.fill(0);
        self.shelf_x = 1;
        self.shelf_y = 1;
        self.shelf_h = 0;
        self.atlas_generation = self.atlas_generation.wrapping_add(1);
        self.entries.clear();
        self.ascii_cache.fill(None);
        self.char_cache.clear();
        self.run_cache.clear();
        self.builtin_cache.clear();
        self.row_cache.clear();
        self.dirty_y_min = 0;
        self.dirty_y_max = ATLAS_SIZE;
    }

    pub fn prune_panes(&mut self, _keep: &HashSet<u64>) {
        // Row cache is content-addressed and self-bounding (`MAX_CACHED_ROWS`).
        self.evict_row_cache_if_needed();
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

    /// Shape a single terminal row, reusing content-addressed cached glyphs whenever the row's
    /// visual content matches — even if it scrolled vertically to a new row index or pane origin.
    pub fn shape_row_cached(
        &mut self,
        pane_id: u64,
        row_idx: usize,
        row_cells: &[Cell],
        origin_x: f32,
        origin_y: f32,
        out: &mut Vec<PositionedGlyph>,
    ) {
        let hash = hash_row_cells(row_cells);
        self.shape_row_with_hash(pane_id, row_idx, row_cells, hash, origin_x, origin_y, out);
    }

    /// Shape a single terminal row using a precomputed `Frame::row_hash`, skipping per-cell
    /// hashing completely for rows untouched since the last dirty update.
    #[allow(clippy::too_many_arguments)]
    pub fn shape_row_with_hash(
        &mut self,
        _pane_id: u64,
        _row_idx: usize,
        row_cells: &[Cell],
        hash: u64,
        origin_x: f32,
        origin_y: f32,
        out: &mut Vec<PositionedGlyph>,
    ) {
        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;

        if let Some(cached) = self.row_cache.get_mut(&hash) {
            cached.last_used = tick;
            self.stats.row_hits += 1;
            out.reserve(cached.glyphs.len());
            for g in &cached.glyphs {
                out.push(PositionedGlyph {
                    x: origin_x + g.dx,
                    y: origin_y + g.dy,
                    entry: g.entry,
                    color: g.color,
                });
            }
            return;
        }

        self.stats.row_misses += 1;
        let gen_before = self.atlas_generation;
        let mut rel_glyphs = Vec::with_capacity(row_cells.len());
        self.shape_row_relative(row_cells, &mut rel_glyphs);

        out.reserve(rel_glyphs.len());
        for g in &rel_glyphs {
            out.push(PositionedGlyph {
                x: origin_x + g.dx,
                y: origin_y + g.dy,
                entry: g.entry,
                color: g.color,
            });
        }

        if self.atlas_generation == gen_before {
            self.evict_row_cache_if_needed();
            self.row_cache.insert(
                hash,
                CachedRow {
                    last_used: tick,
                    glyphs: rel_glyphs,
                },
            );
        }
    }

    fn evict_row_cache_if_needed(&mut self) {
        if self.row_cache.len() < MAX_CACHED_ROWS {
            return;
        }
        // Drop the oldest half of entries so eviction happens rarely and amortized O(1).
        let cutoff = self.cache_tick.saturating_sub((MAX_CACHED_ROWS / 2) as u64);
        self.row_cache.retain(|_, v| v.last_used >= cutoff);
        if self.row_cache.len() >= MAX_CACHED_ROWS {
            self.row_cache.clear();
        }
    }

    fn shape_row_relative(&mut self, row_cells: &[Cell], out: &mut Vec<RelativeGlyph>) {
        let cols = row_cells.len();
        let mut col = 0;
        let mut run_text = std::mem::take(&mut self.scratch_run_text);
        let mut byte_to_col = std::mem::take(&mut self.scratch_byte_to_col);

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

            if let Some(ch) = builtin_glyph_char(cell) {
                if let Some(entry) = self.get_or_rasterize_builtin(ch) {
                    let alpha = if cell.faint { 0.65 } else { 1.0 };
                    out.push(RelativeGlyph {
                        dx: col as f32 * self.metrics.width,
                        dy: 0.0,
                        entry,
                        color: cell.fg.to_f32_rgba(alpha),
                    });
                }
                col += 1;
                continue;
            }

            let start_col = col;
            let bold = cell.bold;
            let italic = cell.italic;
            let faint = cell.faint;
            let fg = cell.fg;

            run_text.clear();
            byte_to_col.clear();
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
                if c.text == " " || builtin_glyph_char(c).is_some() {
                    break;
                }
                let cell_col = col;
                run_text.push_str(&c.text);
                byte_to_col.resize(run_text.len(), cell_col);
                col += 1;
            }

            if run_text.is_empty() {
                continue;
            }

            let alpha = if faint { 0.65 } else { 1.0 };
            let color = fg.to_f32_rgba(alpha);

            if is_ascii_fast_run(&run_text) {
                self.stats.ascii_fast_runs += 1;
                let cell_w = self.metrics.width;
                for (offset, &b) in run_text.as_bytes().iter().enumerate() {
                    if let Some(g) = self.get_or_shape_ascii(b, bold, italic) {
                        let cell_col = start_col + offset;
                        out.push(RelativeGlyph {
                            dx: cell_col as f32 * cell_w + g.dx,
                            dy: g.dy,
                            entry: g.entry,
                            color,
                        });
                    }
                }
            } else if let Some(ch) = single_or_repeated_non_ligature_char(&run_text) {
                self.stats.ascii_fast_runs += 1;
                let cell_w = self.metrics.width;
                if let Some(g) = self.get_or_shape_unicode_char(ch, bold, italic) {
                    let mut byte_idx = 0;
                    for c in run_text.chars() {
                        let cell_col = byte_to_col.get(byte_idx).copied().unwrap_or(start_col);
                        out.push(RelativeGlyph {
                            dx: cell_col as f32 * cell_w + g.dx,
                            dy: g.dy,
                            entry: g.entry,
                            color,
                        });
                        byte_idx += c.len_utf8();
                    }
                }
            } else {
                self.shape_grid_run_relative(&run_text, &byte_to_col, (bold, italic), color, out);
            }
        }

        self.scratch_run_text = run_text;
        self.scratch_byte_to_col = byte_to_col;
    }

    fn get_or_shape_ascii(
        &mut self,
        byte: u8,
        bold: bool,
        italic: bool,
    ) -> Option<CachedAsciiGlyph> {
        let style_idx = (usize::from(bold) << 1) | usize::from(italic);
        let slot = (byte - ASCII_MIN) as usize * 4 + style_idx;
        if let Some(cached) = self.ascii_cache[slot] {
            return cached;
        }

        let buf = [byte];
        let s = std::str::from_utf8(&buf).ok()?;
        let attrs = Attrs::new()
            .family(Family::Name(&self.family_name))
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });

        self.scratch_buffer
            .set_text(&mut self.font_system, s, &attrs, Shaping::Advanced);
        self.scratch_buffer
            .shape_until_scroll(&mut self.font_system, false);

        let mut shaped: Option<(CacheKey, i32, i32)> = None;
        for run in self.scratch_buffer.layout_runs() {
            if let Some(glyph) = run.glyphs.first() {
                let physical = glyph.physical((-glyph.x, run.line_y), 1.0);
                shaped = Some((physical.cache_key, physical.x, physical.y));
                break;
            }
        }

        let gen_before = self.atlas_generation;
        let result = shaped.and_then(|(key, px, py)| {
            let entry = self.get_or_rasterize(key)?;
            Some(CachedAsciiGlyph {
                entry,
                dx: (px + entry.left) as f32,
                dy: (py - entry.top) as f32,
            })
        });
        if self.atlas_generation == gen_before {
            self.ascii_cache[slot] = Some(result);
        }
        result
    }

    fn get_or_shape_unicode_char(
        &mut self,
        ch: char,
        bold: bool,
        italic: bool,
    ) -> Option<CachedAsciiGlyph> {
        let style_idx = ((u8::from(bold)) << 1) | u8::from(italic);
        let key = (ch, style_idx);
        if let Some(&cached) = self.char_cache.get(&key) {
            return cached;
        }

        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let attrs = Attrs::new()
            .family(Family::Name(&self.family_name))
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });

        self.scratch_buffer
            .set_text(&mut self.font_system, s, &attrs, Shaping::Advanced);
        self.scratch_buffer
            .shape_until_scroll(&mut self.font_system, false);

        let mut shaped: Option<(CacheKey, i32, i32)> = None;
        for run in self.scratch_buffer.layout_runs() {
            if let Some(glyph) = run.glyphs.first() {
                let physical = glyph.physical((-glyph.x, run.line_y), 1.0);
                shaped = Some((physical.cache_key, physical.x, physical.y));
                break;
            }
        }

        let gen_before = self.atlas_generation;
        let result = shaped.and_then(|(ckey, px, py)| {
            let entry = self.get_or_rasterize(ckey)?;
            Some(CachedAsciiGlyph {
                entry,
                dx: (px + entry.left) as f32,
                dy: (py - entry.top) as f32,
            })
        });
        if self.atlas_generation == gen_before {
            self.char_cache.insert(key, result);
        }
        result
    }

    /// Shape a terminal grid run with HarfBuzz (preserving ligatures & combining marks)
    /// while snapping every cluster strictly to its terminal cell column `col * cell_w`.
    fn shape_grid_run_relative(
        &mut self,
        text: &str,
        byte_to_col: &[usize],
        style: (bool, bool),
        color: [f32; 4],
        out: &mut Vec<RelativeGlyph>,
    ) {
        let (bold, italic) = style;
        let style_idx = ((u8::from(bold)) << 1) | u8::from(italic);
        let cell_w = self.metrics.width;
        let base_col = byte_to_col.first().copied().unwrap_or(0);
        let cacheable = text.is_ascii()
            && text.len() <= 64
            && byte_to_col.len() == text.len()
            && byte_to_col
                .iter()
                .enumerate()
                .all(|(i, &c)| c == base_col + i);

        if cacheable && let Some(cached) = self.run_cache.get(&(text.to_string(), style_idx)) {
            self.stats.ascii_fast_runs += 1;
            let base_x = base_col as f32 * cell_w;
            out.reserve(cached.len());
            for g in cached {
                out.push(RelativeGlyph {
                    dx: base_x + g.dx,
                    dy: g.dy,
                    entry: g.entry,
                    color,
                });
            }
            return;
        }

        self.stats.harfbuzz_runs += 1;
        let attrs = Attrs::new()
            .family(Family::Name(&self.family_name))
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(if italic { Style::Italic } else { Style::Normal });

        self.scratch_buffer
            .set_text(&mut self.font_system, text, &attrs, Shaping::Advanced);
        self.scratch_buffer
            .shape_until_scroll(&mut self.font_system, false);

        let mut pending: Vec<(CacheKey, i32, i32)> = Vec::new();
        for run in self.scratch_buffer.layout_runs() {
            let mut prev_cluster: Option<usize> = None;
            let mut cluster_origin_x = 0.0f32;
            for glyph in run.glyphs.iter() {
                let cluster = glyph.start;
                let cell_col = byte_to_col
                    .get(cluster)
                    .copied()
                    .or_else(|| byte_to_col.last().copied())
                    .unwrap_or(base_col);
                let rel_col = if cacheable {
                    cell_col.saturating_sub(base_col)
                } else {
                    cell_col
                };
                let target_x = snapped_cluster_x(
                    0.0,
                    cell_w,
                    rel_col,
                    glyph.x,
                    &mut prev_cluster,
                    &mut cluster_origin_x,
                    cluster,
                );
                let physical = glyph.physical((target_x - glyph.x, run.line_y), 1.0);
                pending.push((physical.cache_key, physical.x, physical.y));
            }
        }

        let gen_before = self.atlas_generation;
        let mut cached_glyphs = if cacheable {
            Vec::with_capacity(pending.len())
        } else {
            Vec::new()
        };
        let base_x = if cacheable {
            base_col as f32 * cell_w
        } else {
            0.0
        };

        for (key, px, py) in pending {
            if let Some(entry) = self.get_or_rasterize(key) {
                let dx = (px + entry.left) as f32;
                let dy = (py - entry.top) as f32;
                out.push(RelativeGlyph {
                    dx: base_x + dx,
                    dy,
                    entry,
                    color,
                });
                if cacheable {
                    cached_glyphs.push(CachedAsciiGlyph { entry, dx, dy });
                }
            }
        }

        if cacheable && self.atlas_generation == gen_before {
            if self.run_cache.len() >= 1024 {
                self.run_cache.clear();
            }
            self.run_cache
                .insert((text.to_string(), style_idx), cached_glyphs);
        }
    }

    /// Measure the shaped pixel width of a UI chrome label without rasterizing glyphs.
    pub fn measure_label(&mut self, text: &str, bold: bool) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let attrs = Attrs::new()
            .family(Family::Name(&self.family_name))
            .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
            .style(Style::Normal);

        self.scratch_buffer
            .set_text(&mut self.font_system, text, &attrs, Shaping::Advanced);
        self.scratch_buffer
            .shape_until_scroll(&mut self.font_system, false);

        self.scratch_buffer
            .layout_runs()
            .fold(0.0f32, |acc, run| acc.max(run.line_w))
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

        let (ax, ay) = self.alloc_atlas_slot(w, h);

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

    /// Reserve a `w * h` shelf slot in the atlas (clearing it when full). Callers must write the
    /// pixels and extend the dirty band themselves.
    fn alloc_atlas_slot(&mut self, w: u32, h: u32) -> (u32, u32) {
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
        (ax, ay)
    }

    /// Exactly cell-sized alpha mask for a Block Element or Box Drawing char, placed at the cell's
    /// top-left corner.
    fn get_or_rasterize_builtin(&mut self, ch: char) -> Option<AtlasEntry> {
        if let Some(&cached) = self.builtin_cache.get(&ch) {
            return cached;
        }
        // Cell metrics are whole pixels (`measure_cell` rounds width and ceils height).
        let w = self.metrics.width as u32;
        let h = self.metrics.height as u32;
        let entry = block_elements::rasterize(ch, w, h)
            .or_else(|| box_drawing::rasterize(ch, w, h))
            .filter(|_| w > 0 && h > 0)
            .map(|mask| {
                let (ax, ay) = self.alloc_atlas_slot(w, h);
                for (row, src) in mask.chunks_exact(w as usize).enumerate() {
                    let start = (((ay + row as u32) * ATLAS_SIZE + ax) * 4) as usize;
                    let dst = &mut self.atlas_pixels[start..start + (w * 4) as usize];
                    for (px, &a) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                        px.copy_from_slice(&[255, 255, 255, a]);
                    }
                }
                self.dirty_y_min = self.dirty_y_min.min(ay);
                self.dirty_y_max = self.dirty_y_max.max(ay + h);
                AtlasEntry {
                    x: ax,
                    y: ay,
                    width: w,
                    height: h,
                    left: 0,
                    top: 0,
                    is_color: false,
                }
            });
        self.builtin_cache.insert(ch, entry);
        entry
    }
}

/// The block element or box-drawing char a single narrow cell holds, if any (drawn procedurally,
/// not from the font).
fn builtin_glyph_char(cell: &Cell) -> Option<char> {
    if cell.width != CellWidth::Narrow {
        return None;
    }
    let mut chars = cell.text.chars();
    let ch = chars.next()?;
    let builtin = block_elements::is_block_element(ch) || box_drawing::is_box_drawing(ch);
    (chars.next().is_none() && builtin).then_some(ch)
}

/// Operator characters that commonly participate in JetBrains Mono / Fira Code ligatures.
/// Delimiters like `()`, `{}`, `[]`, `,`, `;`, `"`, `'`, `_` do not form ligatures with each other.
fn is_ligature_punct(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'/'
            | b':'
            | b'<'
            | b'='
            | b'>'
            | b'?'
            | b'@'
            | b'\\'
            | b'^'
            | b'|'
            | b'~'
    )
}

/// Returns `true` when every byte is printable ASCII (`0x21..=0x7E`) and there are no adjacent
/// operator characters that could form a programming ligature (`->`, `!=`, `===`, `::`, `//`, etc.).
fn is_ascii_fast_run(s: &str) -> bool {
    let mut prev_op = false;
    for &b in s.as_bytes() {
        if !(ASCII_MIN..=ASCII_MAX).contains(&b) {
            return false;
        }
        let is_op = is_ligature_punct(b);
        if is_op && prev_op {
            return false;
        }
        prev_op = is_op;
    }
    true
}

/// Returns `Some(ch)` when `s` is a single Unicode scalar (e.g. `│`, `󰈔`, `ą`) or a repetition of
/// the same non-ASCII-punctuation scalar (e.g. `────────────` in Telescope borders), allowing O(1)
/// glyph lookup without invoking HarfBuzz while keeping ASCII operator ligatures (`===`, `//`) intact.
fn single_or_repeated_non_ligature_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let first = chars.next()?;
    let mut count = 1usize;
    for c in chars {
        if c != first {
            return None;
        }
        count += 1;
    }
    if count > 1 && first.is_ascii_punctuation() {
        return None;
    }
    Some(first)
}

fn pick_font_family(font_system: &FontSystem, override_name: Option<&str>) -> String {
    if let Some(wanted) = override_name.map(str::trim).filter(|s| !s.is_empty()) {
        for face in font_system.db().faces() {
            if let Some((exact, _)) = face
                .families
                .iter()
                .find(|(fam, _)| fam.eq_ignore_ascii_case(wanted))
            {
                return exact.clone();
            }
        }
        if wanted.eq_ignore_ascii_case("monospace") {
            return "monospace".to_string();
        }
    }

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

fn measure_cell(
    font_system: &mut FontSystem,
    family_name: &str,
    font_px: f32,
    line_height_mult: f32,
) -> CellMetrics {
    let line_height = (font_px * line_height_mult).ceil().max(font_px.ceil());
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

fn snapped_cluster_x(
    origin_x: f32,
    cell_w: f32,
    cell_col: usize,
    glyph_x: f32,
    prev_cluster: &mut Option<usize>,
    cluster_origin_x: &mut f32,
    cluster: usize,
) -> f32 {
    let rel_x = if *prev_cluster == Some(cluster) {
        glyph_x - *cluster_origin_x
    } else {
        *prev_cluster = Some(cluster);
        *cluster_origin_x = glyph_x;
        0.0
    };
    origin_x + cell_col as f32 * cell_w + rel_x
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_vt::{Rgb, UnderlineStyle};

    fn make_cell(ch: char, fg: Rgb) -> Cell {
        Cell {
            text: iskra_vt::CellText::from_char(ch),
            fg,
            bg: Rgb::default(),
            has_explicit_bg: false,
            bold: false,
            italic: false,
            faint: false,
            invisible: false,
            strikethrough: false,
            has_hyperlink: false,
            underline: UnderlineStyle::None,
            width: CellWidth::Narrow,
        }
    }

    #[test]
    fn ascii_fast_path_preserves_ligatures_and_unicode() {
        assert!(is_ascii_fast_run("flake"));
        assert!(is_ascii_fast_run("\"sha256-0123456789abcdef\""));
        assert!(is_ascii_fast_run("foo(a,b);"));
        assert!(is_ascii_fast_run("{},"));
        assert!(is_ascii_fast_run(","));
        assert!(is_ascii_fast_run("foo.bar_baz"));
        assert!(!is_ascii_fast_run("a->b"));
        assert!(!is_ascii_fast_run("!="));
        assert!(!is_ascii_fast_run("==="));
        assert!(!is_ascii_fast_run("zażółć"));
        assert!(!is_ascii_fast_run("───┬───"));
        assert_eq!(single_or_repeated_non_ligature_char("│"), Some('│'));
        assert_eq!(single_or_repeated_non_ligature_char("──────"), Some('─'));
        assert_eq!(single_or_repeated_non_ligature_char("==="), None);
        assert_eq!(single_or_repeated_non_ligature_char("───┬───"), None);
    }

    #[test]
    fn snapped_cluster_x_eliminates_fractional_advance_drift() {
        let cell_w = 10.0;
        let font_advance = 9.6;
        let mut prev = None;
        let mut cluster_ox = 0.0;

        let mut last_x = 0.0;
        for i in 0..=55 {
            last_x = snapped_cluster_x(
                0.0,
                cell_w,
                i,
                i as f32 * font_advance,
                &mut prev,
                &mut cluster_ox,
                i,
            );
        }
        assert!((last_x - 550.0).abs() < 1e-4);

        let mut prev2 = None;
        let mut cluster_ox2 = 0.0;
        let x0 = snapped_cluster_x(0.0, cell_w, 10, 96.0, &mut prev2, &mut cluster_ox2, 4);
        let x1 = snapped_cluster_x(0.0, cell_w, 10, 105.6, &mut prev2, &mut cluster_ox2, 4);
        assert!((x0 - 100.0).abs() < 1e-4);
        assert!((x1 - 109.6).abs() < 1e-4);
    }

    #[test]
    fn builtin_glyphs_tile_the_cell_grid_at_any_scale() {
        if FontSystem::new().db().is_empty() {
            return;
        }
        // Includes fractional scale factors, where the font's `█` advance is furthest from the
        // rounded cell width.
        for (pt, scale) in [(12.0, 1.0), (11.0, 1.25), (13.0, 1.5), (10.0, 2.0)] {
            let mut engine = TextEngine::new(pt, scale);
            let m = engine.metrics();
            let fg = Rgb::new(0xd7, 0x77, 0x57);
            // Claude Code logo row plus box drawing, mixed with each other and with text.
            let row: Vec<Cell> = "a▐▛███▜▌b▀▄─┼╭║"
                .chars()
                .map(|ch| make_cell(ch, fg))
                .collect();
            let mut out = Vec::new();
            engine.shape_row_cached(0, 0, &row, 0.0, 0.0, &mut out);
            let blocks: Vec<&PositionedGlyph> = out
                .iter()
                .filter(|g| g.entry.width == m.width as u32 && g.entry.height == m.height as u32)
                .collect();
            assert_eq!(blocks.len(), 13, "{pt}pt @ {scale}x: {m:?}");
            let cols: Vec<usize> = blocks
                .iter()
                .map(|g| {
                    assert_eq!(g.y, 0.0);
                    assert_eq!(g.x.fract(), 0.0);
                    (g.x / m.width) as usize
                })
                .collect();
            assert_eq!(cols, vec![1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14]);
            // The surrounding text still goes through the font path.
            assert_eq!(out.len(), 15);
        }
    }

    #[test]
    fn long_colored_string_does_not_drift_before_punctuation() {
        if FontSystem::new().db().is_empty() {
            return;
        }
        let mut engine = TextEngine::new(12.0, 1.0);
        let cell_w = engine.metrics().width;

        let green = Rgb::new(0x98, 0xbb, 0x6c);
        let punct = Rgb::new(0xdc, 0xd7, 0xba);
        let s = "\"sha256-0123456789abcdef0123456789abcdef0123456789abcdef=\"";
        let mut row: Vec<Cell> = s.chars().map(|ch| make_cell(ch, green)).collect();
        row.push(make_cell(',', punct));

        let mut glyphs = Vec::new();
        engine.shape_row_cached(1, 0, &row, 0.0, 0.0, &mut glyphs);
        assert!(glyphs.len() >= 2);

        let last_quote = glyphs[glyphs.len() - 2];
        let comma = glyphs[glyphs.len() - 1];
        let dx = comma.x - last_quote.x;
        assert!(
            dx > 0.0 && dx < cell_w * 1.8,
            "expected comma ~1 cell ({cell_w}px) after quote, got dx={dx}px (quote_x={}, comma_x={})",
            last_quote.x,
            comma.x
        );
    }
}
