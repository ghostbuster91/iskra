//! `wgpu` multi-pane GPU renderer targeting a raw Wayland `wl_surface` on Linux.
//!
//! Renders tiled split trees with crisp 1.5–2px borders, a native bottom tab strip,
//! floating PTY popup frames, and optional diagnostic overlays in a single instanced pass.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use iskra_config::{ChromeColors, ClickModifier, Config, ThemePalette};
use iskra_proto::{
    Direction, LayoutSnapshot, PaneId, PanePlacement, TabId, WireAgentState, WireBlockedKind,
    WireCommandTime, WireImageLayer, WireMailDelivery, WirePickOption, WirePlacement,
    WireProgressState, WireScrollbar,
};
use iskra_vt::{
    Cell, CellWidth, CursorStyle, Frame, ROW_DECOR_BG, ROW_DECOR_LINE, Rgb, UnderlineStyle,
};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use wgpu::util::DeviceExt;

use crate::box_drawing::light_stroke;
use crate::copymode::CopyMode;
use crate::custom_shader::{Globals, ShaderTarget};
use crate::flash::{FlashMode, FlashTarget, HintAction};
use crate::history_search::{
    HistorySearch, cells_of, cut_chars_to_cells, cut_to_cells, wrap_to_cells,
};
use crate::images::{ImageKey, ImageOp, QuadRect, clip_image_quad, draw_segments};
use crate::inbox::{
    DetailRoom, InboxHitbox, InboxInputMode, InboxItem, InboxState, flow_in_rows, lay_out_detail,
    mail_badge,
};
use crate::palette::{ModalBounds, ModalHitbox, ModalKind, TextField, UiModal};
use crate::pane_geom::{Area, PaneGeom};
use crate::pane_pick::{DropTarget, PanePick, drop_preview_area, tab_bounds};
use crate::selection::{Selection, SelectionMode};
use crate::sidebar::{
    SidebarHitbox, SidebarRow, SidebarState, agent_status_elapsed, agent_status_glyph,
    format_elapsed,
};
use crate::text::{ATLAS_SIZE, AtlasEntry, PositionedGlyph, TextEngine};
use crate::time_marks::{failure_bar, failure_marks, time_marks};
use crate::titlebar::{Decorations, TitlebarButton};

const KIND_SOLID: u32 = 0;
const KIND_GLYPH_MASK: u32 = 1;
const KIND_GLYPH_COLOR: u32 = 2;
const KIND_ROUNDED_CARD: u32 = 3;
const KIND_UNDERCURL: u32 = 4;
const KIND_IMAGE: u32 = 5;

/// Opacity of the PTY cursor in a pane with keyboard focus, and in one without.
pub const CURSOR_ALPHA_FOCUSED: u8 = 255;
pub const CURSOR_ALPHA_UNFOCUSED: u8 = 102;

/// Where a cursor of `style` sits on its `cells` cells of size `cell` ([`cursor_cells`]): left,
/// top, width and height from the first one's top-left corner. A hollow block is an outline of the
/// same extent.
pub fn cursor_rect(style: CursorStyle, cell: (f32, f32), cells: usize) -> [f32; 4] {
    let line = light_stroke(cell.0);
    let width = cells as f32 * cell.0;
    match style {
        CursorStyle::Bar => [0.0, 0.0, 2.0 * line, cell.1],
        CursorStyle::Underline => [0.0, cell.1 - 2.5 * line, width, 2.5 * line],
        CursorStyle::Block | CursorStyle::BlockHollow => [0.0, 0.0, width, cell.1],
    }
}

/// The cells a cursor at `col` of `row` is on: both of a wide character.
pub fn cursor_cells(row: &[Cell], col: usize) -> Range<usize> {
    let width = |col: usize| row.get(col).map(Cell::width);
    let first = if width(col) == Some(CellWidth::SpacerTail) {
        col.saturating_sub(1)
    } else {
        col
    };
    let cells = 1 + usize::from(width(first) == Some(CellWidth::Wide));
    first..(first + cells).min(row.len())
}

/// Vertex stage of the custom shader pass: one triangle covering the target.
const FULLSCREEN_VS: &str = "
@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}
";

/// Height in physical pixels reserved for the native bottom tab strip.
pub fn tab_bar_height(cell_height: f32) -> f32 {
    (cell_height + 10.0).round()
}

/// Clickable tab pill hitbox in physical surface pixels.
#[derive(Debug, Clone, Copy)]
pub struct TabHitbox {
    pub id: iskra_proto::TabId,
    pub index: usize,
    pub x0: f32,
    pub x1: f32,
    pub y0: f32,
    pub y1: f32,
}

/// Clickable hitboxes returned by `GpuRenderer::render_scene`.
#[derive(Debug, Default)]
pub struct SceneHitboxes {
    pub tabs: Vec<TabHitbox>,
    pub sidebar: Vec<SidebarHitbox>,
    pub modal_rows: Vec<ModalHitbox>,
    pub modal_bounds: ModalBounds,
    pub inbox_rows: Vec<InboxHitbox>,
    pub inbox_bounds: ModalBounds,
    pub inbox_detail: DetailRoom,
    /// `false` if surface acquisition failed (`Lost`/`Outdated`/`Timeout`) and the frame was not
    /// presented, so the caller should keep `needs_redraw` armed.
    pub presented: bool,
}

/// Local color remapping used only while live-previewing a theme in the picker, so the GUI
/// previews terminal fg/bg/cursor/ANSI colors without mutating the daemon theme or broadcasting
/// full frames to every attached window.
#[derive(Debug, Clone, Copy)]
pub struct ThemeRemap {
    rgb_pairs: [(Rgb, Rgb); 19],
}

impl ThemeRemap {
    pub fn new(from: &ThemePalette, to: &ThemePalette) -> Self {
        let to_vt = |c: iskra_proto::WireRgb| Rgb::new(c.r, c.g, c.b);
        let mut rgb_pairs = [(Rgb::new(0, 0, 0), Rgb::new(0, 0, 0)); 19];
        rgb_pairs[0] = (to_vt(from.background), to_vt(to.background));
        rgb_pairs[1] = (to_vt(from.foreground), to_vt(to.foreground));
        rgb_pairs[2] = (to_vt(from.cursor), to_vt(to.cursor));
        for i in 0..16 {
            rgb_pairs[3 + i] = (to_vt(from.ansi_16[i]), to_vt(to.ansi_16[i]));
        }
        Self { rgb_pairs }
    }

    #[inline]
    fn map_rgb(&self, c: Rgb) -> Rgb {
        for &(from, to) in &self.rgb_pairs {
            if c == from {
                return to;
            }
        }
        c
    }
}

/// Brief visual highlight flashed over yanked rows (e.g. `YankLastOutput` / Copy Mode `Y`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YankHighlight {
    pub pane: PaneId,
    /// Inclusive absolute screen row range (`start_row..=end_row`).
    pub start_row: u64,
    pub end_row: u64,
}

impl YankHighlight {
    /// Viewport-relative `(first_row, row_count)` intersecting `[vp_offset..vp_offset + vis_rows)`.
    pub fn visible_row_span(&self, vp_offset: u64, vis_rows: usize) -> Option<(usize, usize)> {
        if vis_rows == 0 {
            return None;
        }
        let vp_end = vp_offset.saturating_add(vis_rows as u64 - 1);
        let sr = self.start_row.max(vp_offset);
        let er = self.end_row.min(vp_end);
        if sr <= er {
            Some(((sr - vp_offset) as usize, (er - sr + 1) as usize))
        } else {
            None
        }
    }
}

/// Scene-level UI chrome state passed to `GpuRenderer::render_scene`.
pub struct SceneChrome<'a> {
    pub padding: f32,
    pub window_focused: bool,
    pub show_overlay: bool,
    pub leader_active: bool,
    pub kitty_flags: u8,
    pub session_name: &'a str,
    pub theme_name: &'a str,
    pub font_info: &'a str,
    pub leader_label: &'a str,
    pub chrome_colors: &'a ChromeColors,
    /// Present only while previewing another theme in the theme picker.
    pub theme_remap: Option<ThemeRemap>,
    pub selection: Option<Selection>,
    pub copy_mode: Option<&'a CopyMode>,
    /// Notes taken on the copy-mode pane (shown in its status bar).
    pub copy_mode_notes: usize,
    pub yank_highlight: Option<YankHighlight>,
    pub sidebar: &'a SidebarState,
    pub modal: Option<&'a UiModal>,
    pub inbox: Option<&'a InboxState>,
    pub inbox_badge_count: usize,
    pub config: &'a Config,
    pub pane_scrollbars: &'a HashMap<PaneId, WireScrollbar>,
    /// Kitty graphics placements per visible pane (viewport-relative).
    pub pane_placements: &'a HashMap<PaneId, Vec<WirePlacement>>,
    /// When the commands in each visible pane ran and how they ended.
    pub command_times: &'a HashMap<PaneId, Vec<WireCommandTime>>,
    pub show_time_marks: bool,
    /// Wall-clock now (Unix ms), set while time marks are on.
    pub local_now_ms: u64,
    pub rename_prompt: Option<&'a str>,
    /// Active "swap with…" picker: labels drawn over the active tab's panes.
    pub pane_pick: Option<&'a PanePick>,
    pub attention_tabs: &'a HashSet<TabId>,
    pub progress: Option<(WireProgressState, Option<u8>)>,
    pub hovered_link: Option<&'a HoveredLink>,
    pub toast: Option<(&'a str, &'a str)>,
    /// The shown server is unreachable or has no session (ADR-0029): what to say over its last
    /// frames, which are dimmed.
    pub shown_notice: Option<&'a str>,
    /// Wall-clock now (Unix ms) for "time in state" labels.
    pub now_ms: u64,
    /// Client-side title bar; the whole scene is shifted below it.
    pub titlebar: Option<TitlebarScene<'a>>,
    /// What the custom shader runs over this frame, and its uniforms (ADR-0019).
    pub custom_shader: Option<(ShaderTarget, &'a Globals)>,
}

/// What a click opens under the pointer while its modifier is held (an OSC 8 hyperlink, a
/// plain-text URL or a file path), to underline and preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoveredLink {
    pub pane: PaneId,
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    /// What a click opens: the URI, the path as shown, or the pane a link goes to.
    pub label: String,
    /// The key held for it.
    pub modifier: ClickModifier,
}

/// Client-side title bar state (see `crate::titlebar`).
pub struct TitlebarScene<'a> {
    pub decorations: Decorations,
    pub title: &'a str,
    pub focused: bool,
    pub maximized: bool,
    pub hovered: Option<TitlebarButton>,
    pub pressed: Option<TitlebarButton>,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    viewport: [f32; 2],
    atlas_size: [f32; 2],
    /// Added to every instance position: scene space starts below the title bar.
    origin: [f32; 2],
    _pad: [f32; 2],
    /// The colour around the cards.
    card_border: [f32; 4],
}

impl Uniforms {
    fn new(width: u32, height: u32, origin_y: f32, card_border: [f32; 4]) -> Self {
        Self {
            viewport: [width as f32, height as f32],
            atlas_size: [ATLAS_SIZE as f32, ATLAS_SIZE as f32],
            origin: [0.0, origin_y],
            _pad: [0.0; 2],
            card_border,
        }
    }
}

#[inline]
fn pack_rgba(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        (c[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
    ]
}

#[inline]
fn pack_rgb(c: Rgb, a: u8) -> [u8; 4] {
    [c.r, c.g, c.b, a]
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Instance {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [u8; 4],
    kind: u32,
}

const _: () = assert!(std::mem::size_of::<Instance>() == 40);

impl Instance {
    #[inline]
    fn solid_rgba8(x: f32, y: f32, w: f32, h: f32, color: [u8; 4]) -> Self {
        Self {
            rect: [x, y, w, h],
            uv: [0.0; 4],
            color,
            kind: KIND_SOLID,
        }
    }

    #[inline]
    fn solid(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Self {
        Self::solid_rgba8(x, y, w, h, pack_rgba(color))
    }

    #[inline]
    fn rounded(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Self {
        Self {
            rect: [x, y, w, h],
            uv: [0.0; 4],
            color: pack_rgba(color),
            kind: KIND_ROUNDED_CARD,
        }
    }

    #[inline]
    fn undercurl_rgba8(x: f32, y: f32, w: f32, h: f32, color: [u8; 4]) -> Self {
        Self {
            rect: [x, y, w, h],
            uv: [0.0; 4],
            color,
            kind: KIND_UNDERCURL,
        }
    }

    #[inline]
    fn image(r: QuadRect, uv: [f32; 4]) -> Self {
        Self {
            rect: [r.x, r.y, r.w, r.h],
            uv,
            color: [255, 255, 255, 255],
            kind: KIND_IMAGE,
        }
    }

    #[inline]
    fn glyph_parts(x: f32, y: f32, entry: AtlasEntry, color: [u8; 4]) -> Self {
        Self {
            rect: [x, y, entry.width as f32, entry.height as f32],
            uv: [
                entry.x as f32,
                entry.y as f32,
                (entry.x + entry.width) as f32,
                (entry.y + entry.height) as f32,
            ],
            color,
            kind: if entry.is_color {
                KIND_GLYPH_COLOR
            } else {
                KIND_GLYPH_MASK
            },
        }
    }

    /// The part of a glyph between `x0` and `x1`.
    fn cut_to(mut self, x0: f32, x1: f32) -> Option<Self> {
        let [x, _, w, _] = self.rect;
        let (left, right) = (x.max(x0), (x + w).min(x1));
        // One texel of the atlas is one pixel.
        self.uv[0] += left - x;
        self.uv[2] -= x + w - right;
        self.rect[0] = left;
        self.rect[2] = right - left;
        (right > left).then_some(self)
    }

    #[inline]
    fn glyph(g: &PositionedGlyph) -> Self {
        Self::glyph_parts(g.x, g.y, g.entry, pack_rgba(g.color))
    }
}

/// Per-frame GPU render phase timings in milliseconds (for `ISKRA_DEBUG_RENDER=1`).
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderTimings {
    pub scene_ms: f64,
    pub acquire_ms: f64,
    pub submit_ms: f64,
    pub present_ms: f64,
    pub instances: usize,
}

/// A Kitty image uploaded as its own RGBA texture.
struct GpuImage {
    generation: u64,
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneCacheKey {
    frame_gen: u64,
    ox_bits: u32,
    oy_bits: u32,
    /// The pane's area (its background covers the padding too).
    area_bits: [u32; 4],
    cols: u16,
    rows: u16,
    focused: bool,
    clear_bg: Rgb,
    scrollbar: Option<(u64, u64, u64)>,
    scrollbar_colors: [[u8; 4]; 2],
    atlas_gen: u64,
}

struct CachedPane {
    key: PaneCacheKey,
    instances: Vec<Instance>,
}

/// Per-pane Kitty image inputs/outputs for `emit_pane_contents`.
struct PaneImages<'a> {
    placements: &'a [WirePlacement],
    textures: &'a HashMap<ImageKey, GpuImage>,
    /// `(instance index, image)` for every image quad pushed this frame.
    marks: &'a mut Vec<(u32, ImageKey)>,
}

struct TitlebarTitleCache {
    title: String,
    bold: bool,
    width_bits: u32,
    titlebar_h_bits: u32,
    avail_x0_bits: u32,
    avail_x1_bits: u32,
    atlas_gen: u64,
    glyphs: Vec<PositionedGlyph>,
}

/// The focused pane as drawn this frame, for the custom shader to read.
struct PaneCopy {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

/// The scene `render_scene` last left in the instance buffer, when a custom shader ran over
/// it: enough to draw it again without building it.
#[derive(Clone, Copy)]
struct DrawnScene {
    clear_bg: Rgb,
    /// Where the shader's target ends in the instance list, and its rectangle on the surface.
    shader: (u32, [u32; 4]),
}

/// GPU side of a loaded custom shader (ADR-0019).
struct CustomPass {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    globals_buf: wgpu::Buffer,
    sampler: wgpu::Sampler,
    pane: Option<PaneCopy>,
}

pub struct GpuRenderer {
    /// The driver gave up on `device` (a GPU reset). It does nothing any more.
    lost: Arc<AtomicBool>,
    surface: wgpu::Surface<'static>,
    /// What the surface's textures can be used for besides drawing into them.
    surface_usages: wgpu::TextureUsages,
    custom: Option<CustomPass>,
    last_scene: Option<DrawnScene>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    /// Title bar height the uniforms currently shift the scene by.
    scene_origin_y: f32,
    card_border: [f32; 4],
    titlebar_title_cache: Option<TitlebarTitleCache>,
    atlas_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    bind_group_layout: wgpu::BindGroupLayout,
    image_sampler: wgpu::Sampler,
    gpu_images: HashMap<ImageKey, GpuImage>,
    pane_cache: HashMap<PaneId, CachedPane>,
    image_marks: Vec<(u32, ImageKey)>,
    instance_buf: wgpu::Buffer,
    instance_cap: usize,
    instances: Vec<Instance>,
    backend_summary: String,
    last_timings: RenderTimings,
}

/// The color of the text under a block cursor: the background of its cell, or black or white where
/// that cannot be read on the cursor.
pub fn cursor_text(cursor: Rgb, bg: Rgb) -> Rgb {
    const READABLE: f32 = 4.5;
    if contrast(cursor, bg) >= READABLE {
        return bg;
    }
    let (black, white) = (Rgb::new(0, 0, 0), Rgb::new(255, 255, 255));
    if contrast(cursor, black) >= contrast(cursor, white) {
        black
    } else {
        white
    }
}

/// Contrast ratio of two colors, 1 to 21 (WCAG 2).
fn contrast(a: Rgb, b: Rgb) -> f32 {
    let luminance = |c: Rgb| {
        let linear = |v: u8| {
            let v = f32::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Where the dots or dashes of an underline `line` thick are in a cell `width` wide, as (offset,
/// length). They
/// go on evenly from one cell to the next.
fn line_pieces(width: f32, line: f32, dotted: bool) -> impl Iterator<Item = (f32, f32)> {
    let count = if dotted {
        (width / (3.5 * line)).round().max(2.0)
    } else {
        2.0
    };
    let step = width / count;
    let len = if dotted { 1.5 * line } else { step * 0.6 };
    (0..count as u8).map(move |i| (f32::from(i) * step + (step - len) * 0.5, len))
}

/// What one wgpu backend offers for the window.
struct BackendProbe {
    instance: wgpu::Instance,
    opened: Option<Opened>,
    /// Why the adapter found cannot be used.
    refused: Option<String>,
}

/// A surface, the adapter chosen to present to it, and its device.
struct Opened {
    surface: wgpu::Surface<'static>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// Every device an instance lists, and why the one chosen was refused.
fn found(probe: &BackendProbe) -> String {
    let devices = devices(&probe.instance);
    match &probe.refused {
        Some(why) => format!("{devices}, refused: {why}"),
        None => devices,
    }
}

/// Every device `instance` lists, for the message when none of them is a hardware GPU.
fn devices(instance: &wgpu::Instance) -> String {
    let names = instance
        .enumerate_adapters(wgpu::Backends::all())
        .iter()
        .map(|adapter| {
            let info = adapter.get_info();
            format!("{} ({:?})", info.name, info.device_type)
        })
        .collect::<Vec<_>>();
    if names.is_empty() {
        "no devices".to_string()
    } else {
        names.join(", ")
    }
}

/// Runs `f`, turning a panic into `None` without a panic report. `wgpu-hal` 25 unwraps a missing
/// EGL display instead of returning an error.
fn catch_quietly<T>(f: impl FnOnce() -> T) -> Option<T> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
    std::panic::set_hook(hook);
    out
}

impl GpuRenderer {
    /// # Safety
    /// The display and window (a `wl_surface`, an `NSView`) the handles name must remain valid
    /// until `GpuRenderer` is dropped. On macOS this must be called on the main thread.
    ///
    /// # Errors
    /// No driver can draw to the window. After a GPU reset that can be so for a while.
    pub unsafe fn new(
        raw_display_handle: RawDisplayHandle,
        raw_window_handle: RawWindowHandle,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        // One backend per `wgpu::Instance`, Vulkan first. An instance asked for both sets up EGL
        // even when Vulkan works, and `wgpu-hal` panics there when `libEGL` has no driver behind
        // it (a Nix build on another distro with only Vulkan drivers wired up). macOS has Metal
        // and nothing else.
        let open = |backends: wgpu::Backends| -> BackendProbe {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                backends,
                ..Default::default()
            });
            let mut refused = None;
            let opened = unsafe {
                instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle,
                    raw_window_handle,
                })
            }
            .ok()
            .and_then(|surface| {
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                }))
                .ok()
                .map(|adapter| (surface, adapter))
            })
            .and_then(|(surface, adapter)| {
                // What the renderer needs is less than the default limits, which a Raspberry Pi
                // or GL ES 3.0 does not have.
                let limits =
                    wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
                match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("iskra-device"),
                    required_limits: limits,
                    ..Default::default()
                })) {
                    Ok((device, queue)) => Some(Opened {
                        surface,
                        adapter,
                        device,
                        queue,
                    }),
                    Err(err) => {
                        refused = Some(err.to_string());
                        None
                    }
                }
            });
            BackendProbe {
                instance,
                opened,
                refused,
            }
        };
        let is_software =
            |opened: &Opened| opened.adapter.get_info().device_type == wgpu::DeviceType::Cpu;
        let Opened {
            surface,
            adapter,
            device,
            queue,
        } = if cfg!(target_os = "macos") {
            let metal = open(wgpu::Backends::METAL);
            let found = found(&metal);
            metal
                .opened
                .ok_or_else(|| format!("no Metal device can draw to the window ({found})"))?
        } else {
            let vulkan = open(wgpu::Backends::VULKAN);
            let vulkan_found = found(&vulkan);
            match vulkan.opened {
                Some(opened) if !is_software(&opened) => opened,
                // Software Vulkan (lavapipe) gives way to GL on real hardware, and to nothing else.
                software => {
                    let gl = catch_quietly(|| open(wgpu::Backends::GL));
                    let found = format!(
                        "Vulkan: {vulkan_found}; GL: {}",
                        gl.as_ref().map_or("no EGL driver".to_string(), found),
                    );
                    let opened = gl
                        .and_then(|gl| gl.opened)
                        .filter(|gl| software.is_none() || !is_software(gl))
                        .or(software)
                        .ok_or_else(|| format!("no GPU driver can draw to the window ({found})"))?;
                    if is_software(&opened) {
                        eprintln!(
                            "iskra-gui: no hardware GPU driver, rendering on the CPU ({found})"
                        );
                    }
                    opened
                }
            }
        };

        let lost = Arc::new(AtomicBool::new(false));
        device.set_device_lost_callback({
            let lost = Arc::clone(&lost);
            move |_, _| lost.store(true, Ordering::Relaxed)
        });
        device.on_uncaptured_error({
            let lost = Arc::clone(&lost);
            // Whatever is done with a lost device is an error. Any other error is a bug here.
            Box::new(move |err| {
                if !lost.load(Ordering::Relaxed) {
                    panic!("wgpu error: {err}");
                }
            })
        });

        let adapter_info = adapter.get_info();
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or("the GPU device cannot draw to the window")?;

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let backend_summary = format!(
            "adapter={:?} backend={:?} present_mode={:?} available={:?}",
            adapter_info.name, adapter_info.backend, present_mode, caps.present_modes
        );

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            alpha_mode: caps.alpha_modes.first().copied().unwrap_or_default(),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("iskra-uniforms"),
            contents: bytemuck::bytes_of(&Uniforms::new(
                config.width,
                config.height,
                0.0,
                [0.0; 4],
            )),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("iskra-glyph-atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("iskra-atlas-sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("iskra-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("iskra-bg"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&atlas_sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("iskra-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("iskra-pl"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let instance_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Instance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Unorm8x4,
                },
                wgpu::VertexAttribute {
                    offset: 36,
                    shader_location: 3,
                    format: wgpu::VertexFormat::Uint32,
                },
            ],
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("iskra-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[instance_layout],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let image_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("iskra-image-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let instance_cap = 8192;
        let instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("iskra-instances"),
            size: (instance_cap * std::mem::size_of::<Instance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            lost,
            surface,
            surface_usages: caps.usages,
            custom: None,
            last_scene: None,
            device,
            queue,
            config,
            pipeline,
            uniform_buf,
            scene_origin_y: 0.0,
            card_border: [0.0; 4],
            titlebar_title_cache: None,
            atlas_tex,
            bind_group,
            bind_group_layout,
            image_sampler,
            gpu_images: HashMap::new(),
            pane_cache: HashMap::new(),
            image_marks: Vec::new(),
            instance_buf,
            instance_cap,
            instances: Vec::with_capacity(instance_cap),
            backend_summary,
            last_timings: RenderTimings::default(),
        })
    }

    /// Whether the GPU was reset under this renderer. It presents nothing from then on: drop it,
    /// tell [`crate::app::AppCore::on_renderer_lost`] and make a new one.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    pub fn backend_summary(&self) -> &str {
        &self.backend_summary
    }

    /// Install a compiled custom shader (`custom_shader::compile`), or remove it with `None`.
    /// On an error there is no custom shader afterwards.
    pub fn set_custom_shader(&mut self, module: Option<wgpu::naga::Module>) -> Result<(), String> {
        let (custom, result) = match module.map(|m| self.build_custom_pass(m)) {
            None => (None, Ok(())),
            Some(Ok(pass)) => (Some(pass), Ok(())),
            Some(Err(err)) => (None, Err(err)),
        };
        self.custom = custom;
        self.last_scene = None;
        // Reading the pane back needs the surface texture as a copy source; without a shader
        // the surface stays exactly as it was.
        let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        if self.custom.is_some() {
            usage |= wgpu::TextureUsages::COPY_SRC;
        }
        if self.config.usage != usage {
            self.config.usage = usage;
            self.surface.configure(&self.device, &self.config);
        }
        result
    }

    pub fn has_custom_shader(&self) -> bool {
        self.custom.is_some()
    }

    fn build_custom_pass(&self, module: wgpu::naga::Module) -> Result<CustomPass, String> {
        if !self.surface_usages.contains(wgpu::TextureUsages::COPY_SRC) {
            return Err(
                "this GPU backend cannot read the window back (custom shaders need Vulkan)"
                    .to_string(),
            );
        }
        // A shader the driver rejects is the user's to fix, not a reason to die.
        self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let fragment = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iskra-custom-shader"),
                source: wgpu::ShaderSource::Naga(Cow::Owned(module)),
            });
        let vertex = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iskra-custom-shader-vs"),
                source: wgpu::ShaderSource::Wgsl(FULLSCREEN_VS.into()),
            });
        // Bindings as `custom_shader_prefix.glsl` declares them.
        let layout = self
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("iskra-custom-shader-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
        let pipeline_layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iskra-custom-shader-pl"),
                bind_group_layouts: &[&layout],
                push_constant_ranges: &[],
            });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("iskra-custom-shader-pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &vertex,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &fragment,
                    entry_point: Some("main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.config.format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            });
        if let Some(err) = pollster::block_on(self.device.pop_error_scope()) {
            let text = err.to_string();
            let line: Vec<&str> = text.split_whitespace().collect();
            return Err(line.join(" "));
        }
        let globals_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("iskra-custom-shader-globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("iskra-custom-shader-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Ok(CustomPass {
            pipeline,
            layout,
            globals_buf,
            sampler,
            pane: None,
        })
    }

    /// Get the custom shader ready to run this frame over `target`, a rectangle in surface
    /// pixels: a texture of that size to copy it into, and the uniforms. Returns the rectangle
    /// in whole pixels, or `None` when the pass cannot run this frame.
    fn prepare_custom_pass(&mut self, globals: &Globals, target: [f32; 4]) -> Option<[u32; 4]> {
        let custom = self.custom.as_mut()?;
        let [x0, y0, w, h] = target.map(f32::round);
        // The uniforms are made for a target of one size and with its corner on the surface. Its
        // far edges may be off it: a session has one size, and a larger window may have set it.
        let largest = self.device.limits().max_texture_dimension_2d as f32;
        if x0 < 0.0
            || y0 < 0.0
            || w < 1.0
            || h < 1.0
            || w > largest
            || h > largest
            || x0 >= self.config.width as f32
            || y0 >= self.config.height as f32
            || globals.resolution[..2] != [w, h]
        {
            return None;
        }
        let rect = [x0 as u32, y0 as u32, w as u32, h as u32];
        if custom
            .pane
            .as_ref()
            .is_none_or(|p| p.width != rect[2] || p.height != rect[3])
        {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("iskra-custom-shader-pane"),
                size: wgpu::Extent3d {
                    width: rect[2],
                    height: rect[3],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iskra-custom-shader-bg"),
                layout: &custom.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: custom.globals_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&custom.sampler),
                    },
                ],
            });
            custom.pane = Some(PaneCopy {
                texture,
                bind_group,
                width: rect[2],
                height: rect[3],
            });
        }
        Self::write_custom_globals(&self.queue, custom, globals, rect);
        Some(rect)
    }

    /// Upload the shader's uniforms for a target at `rect` on the surface.
    fn write_custom_globals(
        queue: &wgpu::Queue,
        custom: &CustomPass,
        globals: &Globals,
        rect: [u32; 4],
    ) {
        let mut globals = *globals;
        globals.origin = [rect[0] as f32, rect[1] as f32];
        queue.write_buffer(&custom.globals_buf, 0, bytemuck::bytes_of(&globals));
    }

    /// Whether the last scene drawn can be drawn again by [`Self::replay_scene`]: the custom
    /// shader ran over it and neither it nor the surface has changed since.
    pub fn can_replay(&self) -> bool {
        self.last_scene.is_some() && self.custom.is_some()
    }

    /// Draw the last scene again with new shader uniforms, for a frame in which nothing but
    /// the shader's clock moved. The scene is not rebuilt and nothing but the uniforms is
    /// uploaded: the instances, the atlas and the images are the ones already on the GPU.
    /// `false` if nothing was presented.
    pub fn replay_scene(&mut self, globals: &Globals) -> bool {
        let (Some(scene), Some(custom)) = (self.last_scene, self.custom.as_ref()) else {
            return false;
        };
        let t_start = Instant::now();
        Self::write_custom_globals(&self.queue, custom, globals, scene.shader.1);
        self.present_scene(scene.clear_bg, Some(scene.shader), t_start)
    }

    /// Acquire the surface, draw the instances already uploaded (with the custom shader over
    /// its target when `shader_pass` says where) and present. `false` if the surface was not
    /// ready. `t_start` is when work on this frame began, for the timings.
    fn present_scene(
        &mut self,
        clear_bg: Rgb,
        shader_pass: Option<(u32, [u32; 4])>,
        t_start: Instant,
    ) -> bool {
        let t_scene_done = Instant::now();
        let output = match self.surface.get_current_texture() {
            Ok(tex) => tex,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return false;
            }
            Err(
                wgpu::SurfaceError::Timeout
                | wgpu::SurfaceError::OutOfMemory
                | wgpu::SurfaceError::Other,
            ) => return false,
        };
        let t_acquired = Instant::now();

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("iskra-encoder"),
            });
        let clear = wgpu::LoadOp::Clear(wgpu::Color {
            r: clear_bg.r as f64 / 255.0,
            g: clear_bg.g as f64 / 255.0,
            b: clear_bg.b as f64 / 255.0,
            a: 1.0,
        });
        let total = self.instances.len() as u32;
        match shader_pass
            .zip(self.custom.as_ref())
            .and_then(|((split, rect), custom)| Some((split, rect, custom, custom.pane.as_ref()?)))
        {
            None => {
                let mut pass = begin_pass(&mut encoder, &view, clear);
                self.draw_instances(&mut pass, 0..total);
            }
            Some((split, [x, y, w, h], custom, pane)) => {
                // What of the target is on the surface.
                let w = w.min(self.config.width.saturating_sub(x));
                let h = h.min(self.config.height.saturating_sub(y));
                // The scene up to and including the shader's target.
                {
                    let mut pass = begin_pass(&mut encoder, &view, clear);
                    self.draw_instances(&mut pass, 0..split);
                }
                // The target as drawn becomes the shader's `iChannel0`.
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &output.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x, y, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &pane.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
                // The shader's output replaces its target. Over a pane, the borders and the
                // chrome then go on top; over the window there is nothing left to draw.
                let mut pass = begin_pass(&mut encoder, &view, wgpu::LoadOp::Load);
                pass.set_scissor_rect(x, y, w, h);
                pass.set_pipeline(&custom.pipeline);
                pass.set_bind_group(0, &pane.bind_group, &[]);
                pass.draw(0..3, 0..1);
                pass.set_scissor_rect(0, 0, self.config.width, self.config.height);
                self.draw_instances(&mut pass, split..total);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        let t_submitted = Instant::now();
        // `wgpu` panics when it presents or discards a frame of a lost device, whatever error
        // handler there is.
        if self.is_lost() {
            catch_quietly(|| drop(output));
            return false;
        }
        let present = std::panic::AssertUnwindSafe(|| output.present());
        if let Err(panic) = std::panic::catch_unwind(present) {
            if self.is_lost() {
                return false;
            }
            std::panic::resume_unwind(panic);
        }
        let t_presented = Instant::now();
        self.last_timings = RenderTimings {
            scene_ms: t_scene_done.duration_since(t_start).as_secs_f64() * 1000.0,
            acquire_ms: t_acquired.duration_since(t_scene_done).as_secs_f64() * 1000.0,
            submit_ms: t_submitted.duration_since(t_acquired).as_secs_f64() * 1000.0,
            present_ms: t_presented.duration_since(t_submitted).as_secs_f64() * 1000.0,
            instances: self.instances.len(),
        };
        true
    }

    /// Draw `range` of this frame's instances: one call, or one per Kitty image and per run
    /// between them, in instance (= layering) order.
    fn draw_instances(&self, pass: &mut wgpu::RenderPass<'_>, range: Range<u32>) {
        if range.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_vertex_buffer(0, self.instance_buf.slice(..));
        for (segment, image) in draw_segments(self.instances.len() as u32, &self.image_marks) {
            let segment = segment.start.max(range.start)..segment.end.min(range.end);
            if segment.is_empty() {
                continue;
            }
            let bind_group = match image {
                None => &self.bind_group,
                Some(key) => match self.gpu_images.get(&key) {
                    Some(img) => &img.bind_group,
                    None => continue,
                },
            };
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..4, segment);
        }
    }

    /// Apply queued Kitty texture uploads / drops in arrival order.
    pub fn apply_image_ops(&mut self, ops: Vec<ImageOp>, debug: bool) {
        let max_dim = self.device.limits().max_texture_dimension_2d;
        for op in ops {
            match op {
                ImageOp::Clear => self.gpu_images.clear(),
                ImageOp::Drop(key) => {
                    self.gpu_images.remove(&key);
                }
                ImageOp::Upload(img) => {
                    if img.width == 0
                        || img.height == 0
                        || img.width > max_dim
                        || img.height > max_dim
                    {
                        if debug {
                            eprintln!(
                                "[iskra:gui] kitty image {}x{} exceeds max texture size {max_dim}; skipped",
                                img.width, img.height
                            );
                        }
                        self.gpu_images.remove(&img.key);
                        continue;
                    }
                    if self
                        .gpu_images
                        .get(&img.key)
                        .is_some_and(|g| g.generation == img.generation)
                    {
                        continue;
                    }
                    let t0 = debug.then(Instant::now);
                    let size = wgpu::Extent3d {
                        width: img.width,
                        height: img.height,
                        depth_or_array_layers: 1,
                    };
                    // Reuse existing GPU texture + bind group when an animation retransmits the
                    // same `(pane, image_id)` at identical dimensions (avoids VkImage churn).
                    if let Some(existing) = self.gpu_images.get_mut(&img.key)
                        && existing.width == img.width
                        && existing.height == img.height
                    {
                        self.queue.write_texture(
                            wgpu::TexelCopyTextureInfo {
                                texture: &existing.texture,
                                mip_level: 0,
                                origin: wgpu::Origin3d::ZERO,
                                aspect: wgpu::TextureAspect::All,
                            },
                            &img.rgba,
                            wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(img.width * 4),
                                rows_per_image: Some(img.height),
                            },
                            size,
                        );
                        existing.generation = img.generation;
                        if let Some(t0) = t0 {
                            eprintln!(
                                "[iskra:gui] kitty update pane={} id={} {}x{} ({} KiB) {:.2}ms",
                                img.key.0.0,
                                img.key.1,
                                img.width,
                                img.height,
                                img.rgba.len() / 1024,
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                        continue;
                    }
                    let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("iskra-kitty-image"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    self.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &img.rgba,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(img.width * 4),
                            rows_per_image: Some(img.height),
                        },
                        size,
                    );
                    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                    let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("iskra-kitty-image-bg"),
                        layout: &self.bind_group_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: self.uniform_buf.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::Sampler(&self.image_sampler),
                            },
                        ],
                    });
                    if let Some(t0) = t0 {
                        eprintln!(
                            "[iskra:gui] kitty upload pane={} id={} {}x{} ({} KiB) {:.2}ms",
                            img.key.0.0,
                            img.key.1,
                            img.width,
                            img.height,
                            img.rgba.len() / 1024,
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                    }
                    self.gpu_images.insert(
                        img.key,
                        GpuImage {
                            generation: img.generation,
                            width: img.width,
                            height: img.height,
                            texture,
                            bind_group,
                        },
                    );
                }
            }
        }
    }

    /// Push image quads for one z-layer of a pane (stable-sorted by `z`), clipped to the pane.
    #[allow(clippy::too_many_arguments)]
    fn emit_image_layer(
        instances: &mut Vec<Instance>,
        images: &mut PaneImages<'_>,
        pane_id: PaneId,
        layer: WireImageLayer,
        origin: (f32, f32),
        cell: (f32, f32),
        pixel_scale: (f32, f32),
        clip: QuadRect,
    ) {
        if images.placements.is_empty() {
            return;
        }
        let mut layer_placements: Vec<&WirePlacement> = images
            .placements
            .iter()
            .filter(|p| p.layer == layer)
            .collect();
        layer_placements.sort_by_key(|p| p.z);
        for p in layer_placements {
            let key = (pane_id, p.image_id);
            let Some(tex) = images.textures.get(&key) else {
                continue;
            };
            let (tw, th) = (tex.width as f32, tex.height as f32);
            let dest = QuadRect {
                x: origin.0 + p.col as f32 * cell.0 + p.x_offset as f32 * pixel_scale.0,
                y: origin.1 + p.row as f32 * cell.1 + p.y_offset as f32 * pixel_scale.1,
                w: p.pixel_width as f32 * pixel_scale.0,
                h: p.pixel_height as f32 * pixel_scale.1,
            };
            let uv = [
                p.source_x as f32 / tw,
                p.source_y as f32 / th,
                (p.source_x + p.source_width) as f32 / tw,
                (p.source_y + p.source_height) as f32 / th,
            ];
            if let Some((r, uv)) = clip_image_quad(dest, uv, clip) {
                images.marks.push((instances.len() as u32, key));
                instances.push(Instance::image(r, uv));
            }
        }
    }

    pub fn last_timings(&self) -> RenderTimings {
        self.last_timings
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if self.config.width == width && self.config.height == height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.last_scene = None;
        self.surface.configure(&self.device, &self.config);
        self.write_uniforms();
    }

    fn write_uniforms(&self) {
        self.queue.write_buffer(
            &self.uniform_buf,
            0,
            bytemuck::bytes_of(&Uniforms::new(
                self.config.width,
                self.config.height,
                self.scene_origin_y,
                self.card_border,
            )),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_pane_contents(
        instances: &mut Vec<Instance>,
        pane_id: PaneId,
        frame: &Frame,
        max_cols: u16,
        max_rows: u16,
        text: &mut TextEngine,
        origin: (f32, f32),
        pixel_scale: (f32, f32),
        pane_focused: bool,
        selection: Option<Selection>,
        copy_mode: Option<&CopyMode>,
        yank_highlight: Option<YankHighlight>,
        scrollbar: Option<WireScrollbar>,
        hovered_link: Option<&HoveredLink>,
        colors: &ChromeColors,
        theme_remap: Option<ThemeRemap>,
        images: &mut PaneImages<'_>,
    ) {
        let (origin_x, origin_y) = origin;
        let m = text.metrics();
        let cols = frame.cols as usize;
        let vis_cols = (frame.cols.min(max_cols)) as usize;
        let vis_rows = (frame.rows.min(max_rows)) as usize;
        let pw = vis_cols as f32 * m.width;
        let ph = vis_rows as f32 * m.height;
        let pane_sel = selection.filter(|s| s.pane == pane_id);
        let pane_cm = copy_mode.filter(|cm| cm.pane == pane_id);
        let pane_yank = yank_highlight.filter(|yh| yh.pane == pane_id);
        let sb = scrollbar.unwrap_or(WireScrollbar {
            total: u64::from(frame.rows),
            offset: 0,
            len: u64::from(frame.rows),
        });
        let image_clip = QuadRect {
            x: origin_x,
            y: origin_y,
            w: pw,
            h: ph,
        };
        let cell = (m.width, m.height);
        // As thick as the light lines of box drawing, so that all lines grow with the text.
        let line = light_stroke(m.width);

        // Kitty z < i32::MIN/2: below explicit cell backgrounds (above the pane default bg).
        Self::emit_image_layer(
            instances,
            images,
            pane_id,
            WireImageLayer::BelowBg,
            origin,
            cell,
            pixel_scale,
            image_clip,
        );

        for r in 0..vis_rows {
            let y = origin_y + r as f32 * m.height;
            let row_slice = &frame.cells[r * cols..r * cols + vis_cols];
            let decor_flags = frame.row_decor_flags(r);
            if decor_flags == ROW_DECOR_BG {
                // Fast path for the 99% TUI case (explicit bg only, no underline/hyperlink/strike).
                let mut bg_run: Option<(usize, usize, Rgb)> = None;
                for (c, cell) in row_slice.iter().enumerate() {
                    if cell.has_explicit_bg() {
                        let cell_bg = theme_remap.map_or(cell.bg, |rm| rm.map_rgb(cell.bg));
                        match bg_run {
                            Some((start, end, col)) if col == cell_bg && end == c => {
                                bg_run = Some((start, c + 1, col));
                            }
                            Some((start, end, col)) => {
                                instances.push(Instance::solid_rgba8(
                                    origin_x + start as f32 * m.width,
                                    y,
                                    (end - start) as f32 * m.width,
                                    m.height,
                                    pack_rgb(col, 255),
                                ));
                                bg_run = Some((c, c + 1, cell_bg));
                            }
                            None => {
                                bg_run = Some((c, c + 1, cell_bg));
                            }
                        }
                    } else if let Some((start, end, col)) = bg_run.take() {
                        instances.push(Instance::solid_rgba8(
                            origin_x + start as f32 * m.width,
                            y,
                            (end - start) as f32 * m.width,
                            m.height,
                            pack_rgb(col, 255),
                        ));
                    }
                }
                if let Some((start, end, col)) = bg_run {
                    instances.push(Instance::solid_rgba8(
                        origin_x + start as f32 * m.width,
                        y,
                        (end - start) as f32 * m.width,
                        m.height,
                        pack_rgb(col, 255),
                    ));
                }
            } else if decor_flags != 0 {
                let map_rgb = |c: Rgb| theme_remap.map_or(c, |rm| rm.map_rgb(c));
                let has_bg = (decor_flags & ROW_DECOR_BG) != 0;
                let has_line = (decor_flags & ROW_DECOR_LINE) != 0;
                let mut bg_run: Option<(usize, usize, Rgb)> = None;
                for (c, cell) in row_slice.iter().enumerate() {
                    if has_bg {
                        if cell.has_explicit_bg() {
                            let cell_bg = map_rgb(cell.bg);
                            match bg_run {
                                Some((start, end, col)) if col == cell_bg && end == c => {
                                    bg_run = Some((start, c + 1, col));
                                }
                                Some((start, end, col)) => {
                                    instances.push(Instance::solid_rgba8(
                                        origin_x + start as f32 * m.width,
                                        y,
                                        (end - start) as f32 * m.width,
                                        m.height,
                                        pack_rgb(col, 255),
                                    ));
                                    bg_run = Some((c, c + 1, cell_bg));
                                }
                                None => {
                                    bg_run = Some((c, c + 1, cell_bg));
                                }
                            }
                        } else if let Some((start, end, col)) = bg_run.take() {
                            instances.push(Instance::solid_rgba8(
                                origin_x + start as f32 * m.width,
                                y,
                                (end - start) as f32 * m.width,
                                m.height,
                                pack_rgb(col, 255),
                            ));
                        }
                    }

                    if has_line {
                        let cell_fg = map_rgb(cell.fg);
                        let x = origin_x + c as f32 * m.width;
                        match cell.underline() {
                            UnderlineStyle::None => {
                                if cell.has_hyperlink() {
                                    instances.push(Instance::solid_rgba8(
                                        x,
                                        y + m.height - 1.0 - line,
                                        m.width,
                                        line,
                                        pack_rgb(cell_fg, 102),
                                    ));
                                }
                            }
                            UnderlineStyle::Curly => {
                                instances.push(Instance::undercurl_rgba8(
                                    x,
                                    y + m.height - 0.5 - 3.0 * line,
                                    m.width,
                                    3.0 * line,
                                    pack_rgb(map_rgb(cell.line_color()), 255),
                                ));
                            }
                            UnderlineStyle::Double => {
                                let col = pack_rgb(map_rgb(cell.line_color()), 255);
                                instances.push(Instance::solid_rgba8(
                                    x,
                                    y + m.height - 3.0 * line,
                                    m.width,
                                    line,
                                    col,
                                ));
                                instances.push(Instance::solid_rgba8(
                                    x,
                                    y + m.height - line,
                                    m.width,
                                    line,
                                    col,
                                ));
                            }
                            UnderlineStyle::Dotted | UnderlineStyle::Dashed => {
                                let dotted = cell.underline() == UnderlineStyle::Dotted;
                                for (dx, w) in line_pieces(m.width, line, dotted) {
                                    instances.push(Instance::solid_rgba8(
                                        x + dx,
                                        y + m.height - 1.0 - line,
                                        w,
                                        line,
                                        pack_rgb(map_rgb(cell.line_color()), 255),
                                    ));
                                }
                            }
                            UnderlineStyle::Single => {
                                instances.push(Instance::solid_rgba8(
                                    x,
                                    y + m.height - 1.0 - line,
                                    m.width,
                                    line,
                                    pack_rgb(map_rgb(cell.line_color()), 255),
                                ));
                            }
                        }
                        if cell.strikethrough() {
                            instances.push(Instance::solid_rgba8(
                                x,
                                y + m.height * 0.5,
                                m.width,
                                line,
                                pack_rgb(cell_fg, 230),
                            ));
                        }
                    }
                }
                if let Some((start, end, col)) = bg_run {
                    instances.push(Instance::solid_rgba8(
                        origin_x + start as f32 * m.width,
                        y,
                        (end - start) as f32 * m.width,
                        m.height,
                        pack_rgb(col, 255),
                    ));
                }
            }

            // Scrollback search match highlights on this row (clamped strictly to this pane).
            if let Some(cm) = pane_cm
                && !cm.search.matches.is_empty()
                && vis_cols > 0
            {
                let abs_row = sb.offset + r as u64;
                let max_c = (vis_cols - 1) as u16;
                for (idx, sm) in cm.search.matches.iter().enumerate() {
                    if sm.row == abs_row && sm.start_col <= max_c {
                        let c0 = sm.start_col;
                        let c1 = sm.end_col.min(max_c);
                        let is_cur = cm.search.current_idx == Some(idx);
                        let bg = if is_cur {
                            colors.search_current_bg
                        } else {
                            colors.search_match_bg
                        };
                        instances.push(Instance::solid(
                            origin_x + c0 as f32 * m.width,
                            y,
                            (c1 - c0 + 1) as f32 * m.width,
                            m.height,
                            bg,
                        ));
                    }
                }
            }

            // Mouse selection or Copy Mode visual selection highlight (clamped strictly to this pane).
            if vis_cols > 0 {
                let max_c = (vis_cols - 1) as u16;
                if let Some(cm) = pane_cm
                    && let Some((c0, c1)) = cm.visual_row_span(frame, sb, r as u16)
                    && c0 <= max_c
                {
                    let c1 = c1.min(max_c);
                    let sx = origin_x + c0 as f32 * m.width;
                    let sw = (c1 - c0 + 1) as f32 * m.width;
                    instances.push(Instance::solid(sx, y, sw, m.height, colors.selection_bg));
                } else if let Some(sel) = pane_sel
                    && let Some((c0, c1)) = sel.row_span(frame, r as u16)
                    && c0 <= max_c
                {
                    let c1 = c1.min(max_c);
                    let sx = origin_x + c0 as f32 * m.width;
                    let sw = (c1 - c0 + 1) as f32 * m.width;
                    instances.push(Instance::solid(sx, y, sw, m.height, colors.selection_bg));
                }
            }
        }

        // Brief yank highlight (e.g. YankLastOutput / Copy Mode `Y`), emitted as a single quad
        // covering the visible intersection of `[yh.start_row..=yh.end_row]`.
        if let Some(yh) = pane_yank
            && vis_cols > 0
            && let Some((r0, count)) = yh.visible_row_span(sb.offset, vis_rows)
        {
            instances.push(Instance::solid(
                origin_x,
                origin_y + r0 as f32 * m.height,
                pw,
                count as f32 * m.height,
                colors.selection_bg,
            ));
        }

        // Kitty i32::MIN/2 <= z < 0: above cell backgrounds, below text.
        Self::emit_image_layer(
            instances,
            images,
            pane_id,
            WireImageLayer::BelowText,
            origin,
            cell,
            pixel_scale,
            image_clip,
        );

        // Full-span underline of what a click would open.
        if let Some(link) = hovered_link
            && link.pane == pane_id
            && (link.row as usize) < vis_rows
            && vis_cols > 0
        {
            let max_c = (vis_cols - 1) as u16;
            if link.start_col <= max_c {
                let s = link.start_col;
                let e = link.end_col.min(max_c);
                instances.push(Instance::solid_rgba8(
                    origin_x + s as f32 * m.width,
                    origin_y + link.row as f32 * m.height + m.height - 2.0,
                    (e.saturating_sub(s) + 1) as f32 * m.width,
                    1.75,
                    pack_rgba(colors.link_fg),
                ));
            }
        }

        let mut block_cursor = None;
        // Render normal PTY cursor unless Copy Mode owns the cursor on this pane.
        if pane_cm.is_none()
            && let Some(cur) = frame.cursor
            && (cur.x as usize) < vis_cols
            && (cur.y as usize) < vis_rows
        {
            let row = cur.y as usize * cols;
            let on = cursor_cells(&frame.cells[row..row + vis_cols], cur.x as usize);
            let cx = origin_x + on.start as f32 * m.width;
            let cy = origin_y + cur.y as f32 * m.height;
            let width = on.len() as f32 * m.width;
            let cur_rgb = theme_remap.map_or(cur.color, |rm| rm.map_rgb(cur.color));
            let color = pack_rgb(
                cur_rgb,
                if pane_focused {
                    CURSOR_ALPHA_FOCUSED
                } else {
                    CURSOR_ALPHA_UNFOCUSED
                },
            );
            match cur.style {
                CursorStyle::Bar | CursorStyle::Underline => {
                    let [dx, dy, w, h] = cursor_rect(cur.style, cell, on.len());
                    instances.push(Instance::solid_rgba8(cx + dx, cy + dy, w, h, color));
                }
                // Drawn over the text, with its own.
                CursorStyle::Block if pane_focused => {
                    block_cursor = Some((cur.y as usize, on, cur_rgb));
                }
                CursorStyle::Block | CursorStyle::BlockHollow => {
                    let t = 1.5 * line;
                    instances.push(Instance::solid_rgba8(cx, cy, width, t, color));
                    instances.push(Instance::solid_rgba8(
                        cx,
                        cy + m.height - t,
                        width,
                        t,
                        color,
                    ));
                    instances.push(Instance::solid_rgba8(cx, cy, t, m.height, color));
                    instances.push(Instance::solid_rgba8(
                        cx + width - t,
                        cy,
                        t,
                        m.height,
                        color,
                    ));
                }
            }
        }

        // Pass 2: emit glyph instances directly into `instances` (no intermediate `self.glyphs`
        // buffer write/read pass).
        let glyph_inst_start = instances.len();
        for r in 0..vis_rows {
            let y = origin_y + r as f32 * m.height;
            let row_slice = &frame.cells[r * cols..r * cols + vis_cols];
            let row_hash = if vis_cols == cols {
                frame.row_hash(r)
            } else {
                iskra_vt::hash_row_cells(row_slice)
            };
            text.emit_row_with_hash(row_slice, row_hash, origin_x, y, |x, gy, entry, color| {
                instances.push(Instance::glyph_parts(x, gy, entry, pack_rgba(color)));
            });
        }
        let glyph_inst_end = instances.len();

        if let Some(rm) = theme_remap {
            for inst in &mut instances[glyph_inst_start..glyph_inst_end] {
                if inst.kind == KIND_GLYPH_MASK {
                    let mapped = rm.map_rgb(Rgb::new(inst.color[0], inst.color[1], inst.color[2]));
                    inst.color = [mapped.r, mapped.g, mapped.b, inst.color[3]];
                }
            }
        }

        if let Some((row, on, cur_rgb)) = block_cursor {
            let cx = origin_x + on.start as f32 * m.width;
            let under = &frame.cells[row * cols..row * cols + vis_cols][on];
            let cy = origin_y + row as f32 * m.height;
            let end = cx + under.len() as f32 * m.width;
            instances.push(Instance::solid_rgba8(
                cx,
                cy,
                end - cx,
                m.height,
                pack_rgb(cur_rgb, CURSOR_ALPHA_FOCUSED),
            ));
            let bg = if under[0].has_explicit_bg() {
                under[0].bg
            } else {
                frame.default_bg
            };
            let bg = theme_remap.map_or(bg, |rm| rm.map_rgb(bg));
            let fg = pack_rgb(cursor_text(cur_rgb, bg), 255);
            let hash = iskra_vt::hash_row_cells(under);
            text.emit_row_with_hash(under, hash, cx, cy, |x, gy, entry, _| {
                instances.extend(Instance::glyph_parts(x, gy, entry, fg).cut_to(cx, end));
            });
        }

        // Kitty z >= 0: above text (UI overlays below still draw on top).
        Self::emit_image_layer(
            instances,
            images,
            pane_id,
            WireImageLayer::AboveText,
            origin,
            cell,
            pixel_scale,
            image_clip,
        );

        // Copy Mode block cursor (drawn on top with contrasting glyph, clamped strictly to this pane).
        if let Some(cm) = pane_cm
            && cm.flash.is_none()
            && let Some((cr, cc)) = cm.visible_cursor(frame, sb)
            && (cr as usize) < vis_rows
            && (cc as usize) < vis_cols
        {
            let row = cr as usize * cols;
            let on = cursor_cells(&frame.cells[row..row + vis_cols], cc as usize);
            let cx = origin_x + on.start as f32 * m.width;
            let cy = origin_y + cr as f32 * m.height;
            instances.push(Instance::solid(
                cx,
                cy,
                on.len() as f32 * m.width,
                m.height,
                colors.copy_cursor_bg,
            ));
            if let Some(cell) = frame.cell(cr, on.start as u16)
                && !cell.text.is_empty()
                && cell.text != " "
            {
                let mut cur_glyphs = Vec::new();
                text.shape_label(
                    cell.text.as_str(),
                    (cx, cy),
                    true,
                    colors.copy_cursor_fg,
                    &mut cur_glyphs,
                );
                for g in &cur_glyphs {
                    if g.x >= origin_x - 2.0 && g.x + g.entry.width as f32 <= origin_x + pw + 2.0 {
                        instances.push(Instance::glyph(g));
                    }
                }
            }
        }

        // Flash / GPU Regex Hints overlay, on every pane the session labels (strictly scoped and
        // clipped to this pane's rect).
        if let Some(flash) = copy_mode.and_then(|cm| cm.flash.as_ref())
            && flash.panes.contains(&pane_id)
            && vis_cols > 0
            && vis_rows > 0
        {
            instances.push(Instance::solid(
                origin_x,
                origin_y,
                pw,
                ph,
                colors.flash_dim_veil,
            ));

            let max_c = (vis_cols - 1) as u16;
            let crisp_fg = pack_rgba(colors.tab_active_fg);
            for target in flash.targets.iter().filter(|t| t.pane == pane_id) {
                if !flash.is_lit(target) {
                    continue;
                }
                // One strip per row: a hint token that a soft wrap carried over runs to the
                // pane's edge and on from the start of the next row.
                for row in target.row..=target.end_row {
                    let Some((start_col, end_col)) = target.cols_on_row(row, frame.cols) else {
                        continue;
                    };
                    if (row as usize) >= vis_rows || start_col > max_c {
                        continue;
                    }
                    let end_col = end_col.min(max_c);
                    let ty = origin_y + row as f32 * m.height;
                    let tx = origin_x + start_col as f32 * m.width;
                    let tw = (end_col.saturating_sub(start_col) + 1) as f32 * m.width;
                    // Crisp match highlight + accent bottom underline.
                    instances.push(Instance::solid(tx, ty, tw, m.height, colors.flash_match_bg));
                    instances.push(Instance::solid(
                        tx,
                        ty + m.height - 2.0,
                        tw,
                        2.0,
                        colors.active_border,
                    ));
                    // Re-emit the pane's already cell-grid-snapped glyphs inside this match span
                    // above the dim veil so matched text stays razor-sharp and never drifts
                    // across a split border into an adjacent pane.
                    let span_x0 = tx - 1.0;
                    let span_x1 = (tx + tw).min(origin_x + pw) + 1.0;
                    let span_y0 = ty - 1.0;
                    let span_y1 = ty + m.height + 1.0;
                    for gi in glyph_inst_start..glyph_inst_end {
                        let mut crisp = instances[gi];
                        let gx = crisp.rect[0] + crisp.rect[2] * 0.5;
                        let gy = crisp.rect[1] + crisp.rect[3] * 0.5;
                        if gx >= span_x0 && gx <= span_x1 && gy >= span_y0 && gy <= span_y1 {
                            if crisp.kind == KIND_GLYPH_MASK {
                                crisp.color = crisp_fg;
                            }
                            instances.push(crisp);
                        }
                    }
                }
            }

            // Draw jump label badges on top of everything, clamped strictly within this pane.
            let mut badge_glyphs = Vec::new();
            let labeled = flash
                .targets
                .iter()
                .filter(|t| t.pane == pane_id && flash.picked.is_none());
            for target in labeled {
                if target.label.is_empty() || (target.row as usize) >= vis_rows {
                    continue;
                }
                if !flash.is_lit(target) {
                    continue;
                }
                let (shown_lbl, badge_bg) = if let Some(pfx) = flash.label_prefix {
                    (
                        target.label.strip_prefix(pfx).unwrap_or(&target.label),
                        colors.flash_label_alt_bg,
                    )
                } else {
                    (target.label.as_str(), colors.flash_label_bg)
                };
                if shown_lbl.is_empty() {
                    continue;
                }
                let label_col = target.label_col.min(max_c);
                let lx = origin_x + label_col as f32 * m.width;
                let ly = origin_y + target.row as f32 * m.height;
                let bw = (shown_lbl.chars().count() as f32 * m.width + 4.0)
                    .max(m.width + 3.0)
                    .min(pw);
                let max_x = (origin_x + pw - bw).max(origin_x);
                let bx = (lx - 1.5).clamp(origin_x, max_x);
                instances.push(Instance::rounded(bx, ly, bw, m.height, badge_bg));
                text.shape_label(
                    shown_lbl,
                    (bx + 2.0, ly),
                    true,
                    colors.flash_label_fg,
                    &mut badge_glyphs,
                );
            }
            // The picked hint's label gave way to the keys of the actions, next to its text.
            if let Some(picked) = flash.picked.as_ref().filter(|t| t.pane == pane_id) {
                let menu = HintMenu::beside(picked, vis_rows, vis_cols);
                let mx = origin_x + menu.col as f32 * m.width;
                let my = origin_y + menu.row as f32 * m.height;
                let mw = (menu.cols as f32 * m.width).min(pw);
                instances.push(Instance::solid(mx, my, mw, m.height, colors.overlay_bg));
                for (at, action) in &menu.entries {
                    let kx = mx + *at as f32 * m.width;
                    if kx + m.width > mx + mw {
                        break;
                    }
                    instances.push(Instance::rounded(
                        kx - 2.0,
                        my,
                        m.width + 4.0,
                        m.height,
                        colors.flash_label_bg,
                    ));
                    text.shape_label(
                        action.key().encode_utf8(&mut [0; 4]),
                        (kx, my),
                        true,
                        colors.flash_label_fg,
                        &mut badge_glyphs,
                    );
                    if menu.named {
                        text.shape_label(
                            action.label(),
                            (kx + 2.0 * m.width, my),
                            false,
                            colors.overlay_body_fg,
                            &mut badge_glyphs,
                        );
                    }
                }
                Self::emit_border(instances, mx, my, mw, m.height, 1.0, colors.active_border);
            }
            for g in &badge_glyphs {
                if g.x >= origin_x - 2.0 && g.x + g.entry.width as f32 <= origin_x + pw + 2.0 {
                    instances.push(Instance::glyph(g));
                }
            }
        }

        // Sleek GPU scrollbar on the right edge when scrolled into history or in Copy Mode.
        let scrolled_up = sb.total > sb.len && sb.offset + sb.len < sb.total;
        if sb.total > sb.len && (scrolled_up || pane_cm.is_some()) && pw > 6.0 && ph > 6.0 {
            let bar_w = 4.0f32;
            let bx = origin_x + pw - bar_w - 1.0;
            instances.push(Instance::solid(
                bx,
                origin_y,
                bar_w,
                ph,
                colors.scrollbar_track,
            ));
            let thumb_h = ((sb.len as f32 / sb.total as f32) * ph).clamp(18.0, ph);
            let max_off = sb.total.saturating_sub(sb.len).max(1) as f32;
            let frac = (sb.offset as f32 / max_off).clamp(0.0, 1.0);
            let thumb_y = origin_y + frac * (ph - thumb_h);
            instances.push(Instance::solid(
                bx,
                thumb_y,
                bar_w,
                thumb_h,
                colors.scrollbar_thumb,
            ));
        }
    }

    /// Which commands on screen failed, in the padding left of `p`, and when each ran, at its right
    /// edge (ADR-0035).
    fn emit_command_marks(
        instances: &mut Vec<Instance>,
        text: &mut TextEngine,
        chrome: &SceneChrome<'_>,
        p: &PanePlacement,
        frame: &Frame,
        origin: (f32, f32),
        pad_x: f32,
    ) {
        let Some(times) = chrome.command_times.get(&p.pane) else {
            return;
        };
        let cell = text.metrics();
        if chrome.config.window.failure_marks
            && let Some((left, width)) = failure_bar(pad_x, cell.width)
        {
            for mark in failure_marks(times, frame) {
                let end = mark.row.saturating_add(mark.rows).min(p.rows);
                let rows = f32::from(end.saturating_sub(mark.row));
                instances.push(Instance::solid(
                    origin.0 - left,
                    origin.1 + f32::from(mark.row) * cell.height,
                    width,
                    rows * cell.height,
                    chrome.chrome_colors.status_error,
                ));
            }
        }
        if !chrome.show_time_marks {
            return;
        }
        let mut glyphs = Vec::new();
        for mark in time_marks(times, frame, p.cols, chrome.local_now_ms) {
            if mark.row >= p.rows {
                continue;
            }
            let color = if mark.failed {
                chrome.chrome_colors.status_error
            } else {
                chrome.chrome_colors.overlay_muted_fg
            };
            // A label's font advance is not exactly a cell, so it is placed by its right edge.
            let end = origin.0 + f32::from(p.cols.min(frame.cols)) * cell.width;
            let pos = (
                end - text.measure_label(&mark.text, false),
                origin.1 + f32::from(mark.row) * cell.height,
            );
            text.shape_label(&mark.text, pos, false, color, &mut glyphs);
        }
        instances.extend(glyphs.iter().map(Instance::glyph));
    }

    /// The box a prompt filters its list with, `(x, y, width)` being its text line.
    fn emit_filter_box(
        instances: &mut Vec<Instance>,
        text: &mut TextEngine,
        colors: &ChromeColors,
        (box_x, y, box_w): (f32, f32, f32),
        (field, placeholder): (&TextField, Option<&str>),
        glyphs: &mut Vec<PositionedGlyph>,
    ) {
        let m = text.metrics();
        let box_h = m.height + 6.0;
        instances.push(Instance::solid(
            box_x,
            y - 2.0,
            box_w,
            box_h,
            colors.tab_bar_bg,
        ));
        let prompt_prefix = "> ";
        let prefix_w = text.measure_label(prompt_prefix, true);
        text.shape_label(
            prompt_prefix,
            (box_x + 8.0, y + 1.0),
            true,
            colors.active_border,
            glyphs,
        );
        let query_x = box_x + 8.0 + prefix_w;
        let query_cols = ((box_w - 16.0 - prefix_w) / m.width).floor().max(4.0) as usize;
        let shown = (field.value.as_str(), field.cursor);
        let at = (query_x, y + 1.0, box_x + box_w - 6.0);
        Self::emit_field_text(
            instances,
            text,
            colors,
            at,
            query_cols,
            shown,
            placeholder,
            glyphs,
        );
    }

    /// The text of a field with its caret, `(x, y, right edge)` being where: as much of it as fits
    /// in `cols` around the caret.
    #[allow(clippy::too_many_arguments)]
    fn emit_field_text(
        instances: &mut Vec<Instance>,
        text: &mut TextEngine,
        colors: &ChromeColors,
        (x, y, right): (f32, f32, f32),
        cols: usize,
        (value, cursor): (&str, usize),
        placeholder: Option<&str>,
        glyphs: &mut Vec<PositionedGlyph>,
    ) {
        let m = text.metrics();
        if value.is_empty() {
            if let Some(ph) = placeholder {
                text.shape_label(
                    &cut_to_cells(ph, cols),
                    (x, y),
                    false,
                    colors.overlay_muted_fg,
                    glyphs,
                );
            }
            instances.push(Instance::solid(x, y, 2.0, m.height, colors.active_border));
        } else {
            let chars: Vec<char> = value.chars().collect();
            let cursor = cursor.min(chars.len());
            // As much as fits before the cursor, and then behind it.
            let fits = |cells: usize| {
                let mut taken = 0;
                move |c: &&char| {
                    taken += iskra_vt::cell_width(**c);
                    taken <= cells
                }
            };
            let before = chars[..cursor].iter().rev();
            let before = before.take_while(fits(cols.saturating_sub(1))).count();
            let shown = &chars[cursor - before..];
            let before: String = shown[..before].iter().collect();
            let visible: String = shown.iter().take_while(fits(cols)).collect();
            let cursor_x = x + text.measure_label(&before, false);
            text.shape_label(&visible, (x, y), false, colors.overlay_body_fg, glyphs);
            instances.push(Instance::solid(
                cursor_x.min(right),
                y,
                2.0,
                m.height,
                colors.active_border,
            ));
        }
    }

    /// The search of the command history. The card grows downwards for the whole text of the
    /// selected entry, so the list stays where it is.
    fn emit_history_search(
        instances: &mut Vec<Instance>,
        hitboxes: &mut SceneHitboxes,
        text: &mut TextEngine,
        colors: &ChromeColors,
        (vw, vh): (f32, f32),
        search: &HistorySearch,
        glyphs: &mut Vec<PositionedGlyph>,
    ) {
        const MAX_ROWS: f32 = 14.0;
        const MAX_PREVIEW: usize = 5;
        let m = text.metrics();
        let row_h = (m.height + 4.0).round();
        let card_w = (vw * 0.75).clamp(400.0, 1100.0).min((vw - 24.0).max(240.0));
        let card_x = ((vw - card_w) * 0.5).round();
        let (left, right) = (card_x + 16.0, card_x + card_w - 16.0);
        let max_cols = ((right - left) / m.width).floor().max(10.0) as usize;

        // Age, duration and exit code, then the command.
        let columns = [5.0, 6.0, 4.0].map(|cols: f32| cols * m.width);
        let command_x = left + columns.iter().sum::<f32>() + m.width * 2.0;
        let command_cols = ((right - command_x) / m.width).floor().max(4.0) as usize;
        let preview = search.preview(command_cols, max_cols, MAX_PREVIEW);

        let head_h = 12.0 + (m.height + 6.0) * 2.0 + m.height + 12.0;
        let foot_h = 8.0 + (m.height + 4.0) * 3.0 + 6.0;
        let room = (vh - 32.0 - head_h - foot_h - row_h * MAX_PREVIEW as f32) / row_h;
        let visible = room.floor().clamp(3.0, MAX_ROWS) as usize;
        let list_h = visible as f32 * row_h;
        let card_h = head_h + list_h + foot_h + preview.len() as f32 * m.height;
        let full_h = head_h + list_h + foot_h + MAX_PREVIEW as f32 * m.height;
        let card_y = ((vh - full_h) * 0.3).round().max(8.0);
        hitboxes.modal_bounds = ModalBounds {
            card_x0: card_x,
            card_y0: card_y,
            card_x1: card_x + card_w,
            card_y1: card_y + card_h,
            active: true,
        };
        instances.push(Instance::rounded(
            card_x,
            card_y,
            card_w,
            card_h,
            colors.overlay_bg,
        ));
        Self::emit_border(
            instances,
            card_x,
            card_y,
            card_w,
            card_h,
            1.5,
            colors.active_border,
        );

        let mut y = card_y + 12.0;
        text.shape_label("History", (left, y), true, colors.overlay_title_fg, glyphs);
        let counts = cut_to_cells(&search.counts(), max_cols.saturating_sub(9));
        let counts_x = right - text.measure_label(&counts, false);
        text.shape_label(
            &counts,
            (counts_x, y),
            false,
            colors.overlay_muted_fg,
            glyphs,
        );
        y += m.height + 6.0;
        let mut x = left;
        let scopes = search.scope_labels();
        // Long names are cut as far as it takes to fit all of them.
        let fits = |cols: &usize| {
            let names: usize = scopes
                .iter()
                .map(|(label, _)| cells_of(label).min(*cols) + 3)
                .sum();
            names <= max_cols + 3
        };
        let cols = (6..=30).rev().find(fits).unwrap_or(6);
        let active_scope_color = if search.widened() {
            colors.leader_bg
        } else {
            colors.active_border
        };
        for (label, searched) in scopes {
            let color = if searched {
                active_scope_color
            } else {
                colors.overlay_muted_fg
            };
            let label = cut_to_cells(&label, cols);
            text.shape_label(&label, (x, y), searched, color, glyphs);
            x += text.measure_label(&label, searched) + m.width * 3.0;
        }
        y += m.height + 6.0;
        Self::emit_filter_box(
            instances,
            text,
            colors,
            (card_x + 14.0, y, card_w - 28.0),
            (&search.field, Some("Type to search…")),
            glyphs,
        );

        let list_y = card_y + head_h;
        if search.rows.is_empty() {
            text.shape_label(
                search.empty_message(),
                (left, list_y + 2.0),
                false,
                colors.overlay_muted_fg,
                glyphs,
            );
        }
        let now_ms = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let first = (search.selected + 1).saturating_sub(visible);
        for (index, row) in search.rows.iter().enumerate().skip(first).take(visible) {
            let y = list_y + (index - first) as f32 * row_h;
            let selected = index == search.selected;
            hitboxes.modal_rows.push(ModalHitbox {
                filtered_pos: index,
                x0: card_x + 10.0,
                x1: card_x + card_w - 10.0,
                y0: y,
                y1: y + row_h,
            });
            if selected {
                instances.push(Instance::solid(
                    card_x + 10.0,
                    y,
                    card_w - 20.0,
                    row_h,
                    colors.sidebar_item_selected_bg,
                ));
                instances.push(Instance::solid(
                    card_x + 10.0,
                    y + 2.0,
                    2.5,
                    row_h - 4.0,
                    colors.active_border,
                ));
            }
            let entry = &row.entry;
            let exit = entry.exit.filter(|&code| code != 0);
            let exit_color = if entry.failed() {
                colors.status_error
            } else {
                colors.overlay_muted_fg
            };
            let cells = [
                (entry.age(now_ms), colors.overlay_muted_fg),
                (entry.took(), colors.overlay_muted_fg),
                (exit.map(|code| code.to_string()), exit_color),
            ];
            let mut end = left;
            for ((cell, color), width) in cells.into_iter().zip(columns) {
                end += width;
                if let Some(cell) = cell {
                    let x = end - text.measure_label(&cell, false);
                    text.shape_label(&cell, (x, y + 2.0), false, color, glyphs);
                }
            }
            let note = search.note(row);
            if !note.is_empty() {
                let x = right - text.measure_label(&note, false);
                text.shape_label(&note, (x, y + 2.0), false, colors.overlay_muted_fg, glyphs);
            }
            text.shape_label(
                // It can be long, and this is for every frame.
                &cut_chars_to_cells(
                    iskra_proto::visible(&entry.text),
                    search.command_cells(row, command_cols),
                ),
                (command_x, y + 2.0),
                selected,
                colors.overlay_body_fg,
                glyphs,
            );
        }

        let mut y = list_y + list_h + 8.0;
        for line in &preview {
            text.shape_label(line, (left, y), false, colors.overlay_body_fg, glyphs);
            y += m.height;
        }
        let [entry_keys, list_keys] = search.hints();
        let about = match &search.notice {
            Some(notice) => (notice.clone(), colors.leader_bg),
            None => (search.detail(), colors.overlay_body_fg),
        };
        for (line, color) in [
            about,
            (entry_keys, colors.overlay_muted_fg),
            (list_keys, colors.overlay_muted_fg),
        ] {
            let line = cut_to_cells(&line, max_cols);
            text.shape_label(&line, (left, y), false, color, glyphs);
            y += m.height + 4.0;
        }
    }

    fn emit_border(
        instances: &mut Vec<Instance>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        thickness: f32,
        color: [f32; 4],
    ) {
        instances.push(Instance::solid(x, y, w, thickness, color));
        instances.push(Instance::solid(x, y + h - thickness, w, thickness, color));
        instances.push(Instance::solid(x, y, thickness, h, color));
        instances.push(Instance::solid(x + w - thickness, y, thickness, h, color));
    }

    fn format_agent_badge_text(st: &iskra_proto::WireAgentStatus) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(kind) = st.kind {
            parts.push(kind.as_str().to_string());
        }
        if let Some(pct) = st.progress {
            parts.push(format!("{pct}%"));
        }
        let body = match (st.title.as_deref(), st.message.as_str()) {
            (Some(t), m) if !t.is_empty() && !m.is_empty() => format!("{t}: {m}"),
            (Some(t), _) if !t.is_empty() => t.to_string(),
            (_, m) if !m.is_empty() => m.to_string(),
            _ => String::new(),
        };
        if !body.is_empty() {
            parts.push(body);
        } else if let Some(app) = st.app.as_deref() {
            parts.push(app.to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" "))
        }
    }

    /// Colour of a status glyph or underline: stalled agents get their own colour.
    fn agent_color(st: Option<&iskra_proto::WireAgentStatus>, colors: &ChromeColors) -> [f32; 4] {
        match st {
            Some(st) if st.is_stalled() => colors.status_stalled,
            Some(st) => Self::agent_status_color(st.state, colors),
            None => colors.status_idle,
        }
    }

    fn agent_status_color(state: WireAgentState, colors: &ChromeColors) -> [f32; 4] {
        match state {
            WireAgentState::Working => colors.status_working,
            WireAgentState::Waiting => colors.status_waiting,
            WireAgentState::Done => colors.status_done,
            WireAgentState::Error => colors.status_error,
            WireAgentState::Idle => colors.status_idle,
        }
    }

    /// Paint the client-side title bar into the strip above the scene (y in `[-h, 0)`).
    fn emit_titlebar(
        &mut self,
        tb: &TitlebarScene<'_>,
        text: &mut TextEngine,
        colors: &ChromeColors,
    ) {
        let d = &tb.decorations;
        let h = d.titlebar_h;
        let y0 = -h;
        let s = d.scale.max(1.0);
        let m = text.metrics();
        let fg = if tb.focused {
            colors.tab_active_fg
        } else {
            colors.tab_inactive_fg
        };

        self.instances
            .push(Instance::solid(0.0, y0, d.width, h, colors.tab_bar_bg));
        self.instances.push(Instance::solid(
            0.0,
            -s.round(),
            d.width,
            s.round(),
            colors.tab_bar_border,
        ));

        // Buttons: hover/press plate plus an icon drawn from axis-aligned quads.
        let t = s.round();
        let r = (5.0 * s).round();
        for b in d.buttons() {
            let pressed = tb.pressed == Some(b.button);
            let hovered = tb.hovered == Some(b.button);
            let mut icon_fg = fg;
            if pressed || hovered {
                let plate = match (b.button, pressed) {
                    (TitlebarButton::Close, _) => {
                        icon_fg = colors.tab_active_fg;
                        colors.status_error
                    }
                    (_, true) => colors.tab_active_bg,
                    (_, false) => colors.tab_inactive_bg,
                };
                let inset_y = (5.0 * s).round();
                let inset_x = (3.0 * s).round();
                self.instances.push(Instance::solid(
                    b.x0 + inset_x,
                    y0 + inset_y,
                    (b.x1 - b.x0 - inset_x * 2.0).max(0.0),
                    (h - inset_y * 2.0).max(0.0),
                    plate,
                ));
            }
            let cx = ((b.x0 + b.x1) * 0.5).floor();
            let cy = (y0 + h * 0.5).floor();
            match b.button {
                TitlebarButton::Minimize => {
                    self.instances
                        .push(Instance::solid(cx - r, cy + r - t, r * 2.0, t, icon_fg));
                }
                TitlebarButton::Maximize if tb.maximized => {
                    // Restore: a back square peeking out above/right of a front square.
                    let off = (2.0 * s).round();
                    let side = r * 2.0 - off;
                    let (bx, by) = (cx - r + off, cy - r);
                    self.instances
                        .push(Instance::solid(bx, by, side, t, icon_fg));
                    self.instances
                        .push(Instance::solid(bx + side - t, by, t, side, icon_fg));
                    self.push_outline(cx - r, cy - r + off, side, side, t, icon_fg);
                }
                TitlebarButton::Maximize => {
                    self.push_outline(cx - r, cy - r, r * 2.0, r * 2.0, t, icon_fg);
                }
                TitlebarButton::Close => {
                    // Two diagonals as 1px-stepped squares (no line primitive in the shader),
                    // bounded strictly within `[cx - r, cx + r] × [cy - r, cy + r]`.
                    let dot = t + 1.0;
                    let n = (r * 2.0 - dot).max(0.0) as i32 + 1;
                    for i in 0..n {
                        let fi = i as f32;
                        self.instances.push(Instance::solid(
                            cx - r + fi,
                            cy - r + fi,
                            dot,
                            dot,
                            icon_fg,
                        ));
                        self.instances.push(Instance::solid(
                            cx + r - fi - dot,
                            cy - r + fi,
                            dot,
                            dot,
                            icon_fg,
                        ));
                    }
                }
            }
        }

        // Title: centred on the window, clamped to the space left of the buttons.
        let margin = (12.0 * s).round();
        let avail_x0 = margin;
        let avail_x1 = (d.buttons_x0() - margin).max(avail_x0);
        let avail_w = avail_x1 - avail_x0;
        if avail_w < m.width || tb.title.is_empty() {
            return;
        }
        let atlas_gen = text.atlas_generation();
        let cache_hit = self.titlebar_title_cache.as_ref().is_some_and(|c| {
            c.atlas_gen == atlas_gen
                && c.bold == tb.focused
                && c.width_bits == d.width.to_bits()
                && c.titlebar_h_bits == h.to_bits()
                && c.avail_x0_bits == avail_x0.to_bits()
                && c.avail_x1_bits == avail_x1.to_bits()
                && c.title == tb.title
        });
        if !cache_hit {
            let max_chars = (avail_w / m.width).floor() as usize;
            let mut label = cut_to_cells(tb.title, max_chars);
            let mut label_w = text.measure_label(&label, tb.focused);
            if label_w > avail_w {
                let mut lo = 1usize;
                let mut hi = label.chars().count();
                while lo < hi {
                    let mid = (lo + hi).div_ceil(2);
                    let cand = cut_to_cells(tb.title, mid);
                    if text.measure_label(&cand, tb.focused) <= avail_w {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                label = cut_to_cells(tb.title, lo);
                label_w = text.measure_label(&label, tb.focused);
            }
            let x = ((d.width - label_w) * 0.5)
                .clamp(avail_x0, (avail_x1 - label_w).max(avail_x0))
                .round();
            let y = (y0 + (h - m.height) * 0.5).floor();
            let gen_before = text.atlas_generation();
            let mut glyphs = Vec::new();
            text.shape_label(&label, (x, y), tb.focused, fg, &mut glyphs);
            glyphs
                .retain(|g| g.x >= avail_x0 - 1.0 && g.x + g.entry.width as f32 <= avail_x1 + 1.0);
            if text.atlas_generation() == gen_before {
                self.titlebar_title_cache = Some(TitlebarTitleCache {
                    title: tb.title.to_owned(),
                    bold: tb.focused,
                    width_bits: d.width.to_bits(),
                    titlebar_h_bits: h.to_bits(),
                    avail_x0_bits: avail_x0.to_bits(),
                    avail_x1_bits: avail_x1.to_bits(),
                    atlas_gen: gen_before,
                    glyphs,
                });
            } else {
                // Atlas cleared mid-label; render fresh glyphs on the scene retry without caching
                // mixed-generation UVs.
                self.titlebar_title_cache = None;
                let fg_packed = pack_rgba(fg);
                for g in &glyphs {
                    let mut inst = Instance::glyph(g);
                    inst.color = fg_packed;
                    self.instances.push(inst);
                }
            }
        }
        if let Some(cached) = self.titlebar_title_cache.as_ref() {
            let fg_packed = pack_rgba(fg);
            for g in &cached.glyphs {
                let mut inst = Instance::glyph(g);
                inst.color = fg_packed;
                self.instances.push(inst);
            }
        }
    }

    fn push_outline(&mut self, x: f32, y: f32, w: f32, h: f32, t: f32, color: [f32; 4]) {
        self.instances.push(Instance::solid(x, y, w, t, color));
        self.instances
            .push(Instance::solid(x, y + h - t, w, t, color));
        self.instances.push(Instance::solid(x, y, t, h, color));
        self.instances
            .push(Instance::solid(x + w - t, y, t, h, color));
    }

    /// Render the entire multi-pane scene: optional collapsible GPU sidebar, tiled panes + borders,
    /// bottom tab strip, floating PTY popup (if open), session switcher, and diagnostic overlay.
    /// Returns clickable hitboxes for the bottom tab bar and sidebar.
    pub fn render_scene(
        &mut self,
        layout: Option<&LayoutSnapshot>,
        frames: &HashMap<PaneId, Frame>,
        fallback_frame: &Frame,
        text: &mut TextEngine,
        chrome: &SceneChrome<'_>,
    ) -> SceneHitboxes {
        let t_start = Instant::now();
        let padding = chrome.padding;
        let window_focused = chrome.window_focused;
        let show_overlay = chrome.show_overlay;
        let leader_active = chrome.leader_active;
        let kitty_flags = chrome.kitty_flags;
        let session_name = chrome.session_name;
        let colors = chrome.chrome_colors;

        if self.pane_cache.len() > frames.len() {
            self.pane_cache.retain(|pid, _| frames.contains_key(pid));
        }

        let m = text.metrics();
        let titlebar_h = chrome
            .titlebar
            .as_ref()
            .map_or(0.0, |t| t.decorations.titlebar_h);
        if (titlebar_h, colors.active_border) != (self.scene_origin_y, self.card_border) {
            self.scene_origin_y = titlebar_h;
            self.card_border = colors.active_border;
            self.write_uniforms();
        }
        let vw = self.config.width as f32;
        // Scene space: everything below the title bar, which is drawn at negative y.
        let vh = (self.config.height as f32 - titlebar_h).max(1.0);
        let bar_h = tab_bar_height(m.height);
        let bar_y = (vh - bar_h).max(0.0);
        let sidebar_w = chrome.sidebar.width_px(m.width, vw);
        let raw_clear_bg = resolve_window_clear_bg(layout, frames, fallback_frame.default_bg);
        let clear_bg = chrome
            .theme_remap
            .map_or(raw_clear_bg, |rm| rm.map_rgb(raw_clear_bg));

        let mut hitboxes = SceneHitboxes::default();
        // Where the custom shader's target ends in `self.instances`, and its rectangle on the
        // surface: the shader runs over what is drawn up to there, and the rest goes on top of
        // its output.
        let mut shader_split: Option<(u32, [f32; 4])> = None;
        let origin_y = self.scene_origin_y;
        let on_surface = move |a: Area| [a.x, a.y + origin_y, a.w, a.h];
        // If the 2048x2048 glyph atlas fills up and clears mid-frame, earlier instances in
        // `self.instances` would hold stale pre-clear UVs; detect that via `atlas_generation` and
        // re-emit the scene once against the freshly cleared atlas.
        for attempt in 0..2 {
            let atlas_gen_start = text.atlas_generation();
            self.instances.clear();
            self.image_marks.clear();
            hitboxes = SceneHitboxes::default();
            shader_split = None;

            if let Some(layout) = layout {
                let geom = PaneGeom::new(&layout.viewport, (m.width, m.height), sidebar_w);
                let tiled: Vec<&PanePlacement> =
                    layout.panes.iter().filter(|p| !p.floating).collect();
                let floating: Option<&PanePlacement> = layout.panes.iter().find(|p| p.floating);
                let multi_tiled = tiled.len() > 1;

                // 1. Render all tiled panes (offset to the right of the collapsible sidebar if open).
                for p in &tiled {
                    let area = geom.area(p);
                    let (ox, oy) = geom.grid_origin(p);

                    if let Some(frame) = frames.get(&p.pane) {
                        let pane_focused =
                            window_focused && p.focused && !chrome.sidebar.captures_keys();
                        let pane_placements: &[WirePlacement] = chrome
                            .pane_placements
                            .get(&p.pane)
                            .map_or(&[], Vec::as_slice);
                        let pane_sb = chrome.pane_scrollbars.get(&p.pane).copied();
                        let cacheable = multi_tiled
                            && pane_placements.is_empty()
                            && chrome.theme_remap.is_none()
                            && chrome.selection.is_none_or(|s| s.pane != p.pane)
                            // Copy Mode draws on its own pane, and a flash or hint session on
                            // every pane it labels. Neither is in the cache key, so such a pane
                            // is drawn afresh, and its cache entry dropped, while that lasts.
                            && chrome.copy_mode.is_none_or(|cm| {
                                cm.pane != p.pane
                                    && cm
                                        .flash
                                        .as_ref()
                                        .is_none_or(|flash| !flash.panes.contains(&p.pane))
                            })
                            && chrome.yank_highlight.is_none_or(|yh| yh.pane != p.pane)
                            && chrome.hovered_link.is_none_or(|l| l.pane != p.pane);
                        let cache_key = PaneCacheKey {
                            frame_gen: frame.generation,
                            ox_bits: ox.to_bits(),
                            oy_bits: oy.to_bits(),
                            area_bits: [area.x, area.y, area.w, area.h].map(f32::to_bits),
                            cols: p.cols,
                            rows: p.rows,
                            focused: pane_focused,
                            clear_bg,
                            scrollbar: pane_sb.map(|sb| (sb.total, sb.offset, sb.len)),
                            scrollbar_colors: [
                                pack_rgba(colors.scrollbar_track),
                                pack_rgba(colors.scrollbar_thumb),
                            ],
                            atlas_gen: text.atlas_generation(),
                        };
                        if cacheable
                            && let Some(cached) = self.pane_cache.get(&p.pane)
                            && cached.key == cache_key
                        {
                            self.instances.extend_from_slice(&cached.instances);
                        } else {
                            let pane_inst_start = self.instances.len();
                            let atlas_before = text.atlas_generation();
                            // Isolate per-pane OSC 11 / OSC 111 default_bg overrides in split layouts.
                            let pane_bg = chrome
                                .theme_remap
                                .map_or(frame.default_bg, |rm| rm.map_rgb(frame.default_bg));
                            if pane_bg != clear_bg {
                                self.instances.push(Instance::solid_rgba8(
                                    area.x,
                                    area.y,
                                    area.w,
                                    area.h,
                                    pack_rgb(pane_bg, 255),
                                ));
                            }
                            Self::emit_pane_contents(
                                &mut self.instances,
                                p.pane,
                                frame,
                                p.cols,
                                p.rows,
                                text,
                                (ox, oy),
                                geom.scale(),
                                pane_focused,
                                chrome.selection,
                                chrome.copy_mode,
                                chrome.yank_highlight,
                                pane_sb,
                                chrome.hovered_link,
                                colors,
                                chrome.theme_remap,
                                &mut PaneImages {
                                    placements: pane_placements,
                                    textures: &self.gpu_images,
                                    marks: &mut self.image_marks,
                                },
                            );
                            if cacheable && text.atlas_generation() == atlas_before {
                                let slice = &self.instances[pane_inst_start..];
                                match self.pane_cache.get_mut(&p.pane) {
                                    Some(entry) => {
                                        entry.key = cache_key;
                                        entry.instances.clear();
                                        entry.instances.extend_from_slice(slice);
                                    }
                                    None => {
                                        self.pane_cache.insert(
                                            p.pane,
                                            CachedPane {
                                                key: cache_key,
                                                instances: slice.to_vec(),
                                            },
                                        );
                                    }
                                }
                            } else {
                                self.pane_cache.remove(&p.pane);
                            }
                        }
                    }

                    // Outside the pane's cache: it is drawn from more than the pane's frame.
                    if let Some(frame) = frames.get(&p.pane) {
                        Self::emit_command_marks(
                            &mut self.instances,
                            text,
                            chrome,
                            p,
                            frame,
                            (ox, oy),
                            geom.pad_x(),
                        );
                    }

                    // Subtle dim veil on inactive tiled panes when split.
                    if multi_tiled && !p.focused && colors.inactive_dim[3] > 0.001 {
                        self.instances.push(Instance::solid(
                            area.x,
                            area.y,
                            area.w,
                            area.h,
                            colors.inactive_dim,
                        ));
                    }
                }

                if let Some((ShaderTarget::Pane(pane), _)) = chrome.custom_shader
                    && let Some(p) = tiled.iter().find(|p| p.pane == pane)
                {
                    shader_split = Some((self.instances.len() as u32, on_surface(geom.area(p))));
                }

                // 2. Crisp 1.5px split borders (inactive first, active pane on top).
                if multi_tiled {
                    let inactive_border = colors.inactive_border;
                    let active_border = if window_focused && !chrome.sidebar.captures_keys() {
                        colors.active_border
                    } else {
                        colors.unfocused_border
                    };
                    // Drawn on the pane's area edges: the padding keeps them off the text.
                    for p in tiled.iter().filter(|p| !p.focused) {
                        let a = geom.area(p);
                        Self::emit_border(
                            &mut self.instances,
                            a.x,
                            a.y,
                            a.w,
                            a.h,
                            1.0,
                            inactive_border,
                        );
                    }
                    for p in tiled.iter().filter(|p| p.focused) {
                        let a = geom.area(p);
                        Self::emit_border(
                            &mut self.instances,
                            a.x,
                            a.y,
                            a.w,
                            a.h,
                            2.0,
                            active_border,
                        );
                    }
                }

                // 2a. Pane swap / drag-docking picker: either show jump labels on every pane,
                // or—while actively dragging—show the dragged pane and live drop-zone preview.
                if let Some(pick) = chrome.pane_pick {
                    let mut pick_glyphs = Vec::new();
                    let draw_pill = |instances: &mut Vec<Instance>,
                                     pick_glyphs: &mut Vec<PositionedGlyph>,
                                     text: &mut TextEngine,
                                     rect: Area,
                                     label: &str,
                                     bg: [f32; 4],
                                     fg: [f32; 4]| {
                        let tw = label.chars().count() as f32 * m.width;
                        let bw = tw.min(rect.w);
                        let bh = (m.height * 3.0).min(rect.h);
                        let bx = rect.x + ((rect.w - bw) * 0.5).floor();
                        let by = rect.y + ((rect.h - bh) * 0.5).floor();
                        instances.push(Instance::rounded(bx, by, bw, bh, bg));
                        let start = pick_glyphs.len();
                        text.shape_label(
                            label,
                            (bx, by + ((bh - m.height) * 0.5).floor()),
                            true,
                            fg,
                            pick_glyphs,
                        );
                        for g in &pick_glyphs[start..] {
                            if g.x >= rect.x - 2.0
                                && g.x + g.entry.width as f32 <= rect.x + rect.w + 2.0
                            {
                                instances.push(Instance::glyph(g));
                            }
                        }
                    };

                    if let Some(drag) = pick.drag.filter(|d| d.active) {
                        let pane_areas: Vec<(PaneId, Area)> =
                            tiled.iter().map(|p| (p.pane, geom.area(p))).collect();
                        for &(pid, area) in &pane_areas {
                            self.instances.push(Instance::solid(
                                area.x,
                                area.y,
                                area.w,
                                area.h,
                                colors.flash_dim_veil,
                            ));
                            if pid == drag.pane {
                                Self::emit_border(
                                    &mut self.instances,
                                    area.x,
                                    area.y,
                                    area.w,
                                    area.h,
                                    2.0,
                                    colors.leader_bg,
                                );
                                draw_pill(
                                    &mut self.instances,
                                    &mut pick_glyphs,
                                    text,
                                    area,
                                    " MOVING ",
                                    colors.leader_bg,
                                    colors.leader_fg,
                                );
                            }
                        }
                        if let Some(drop) = drag.drop
                            && let Some(tab_area) = tab_bounds(&pane_areas)
                            && let Some(preview) = drop_preview_area(drop, &pane_areas, tab_area)
                        {
                            let (accent, fg) = match drop {
                                DropTarget::Swap(_) => {
                                    (colors.flash_label_bg, colors.flash_label_fg)
                                }
                                DropTarget::Beside { .. } | DropTarget::Edge(_) => {
                                    (colors.session_bg, colors.session_fg)
                                }
                            };
                            self.instances.push(Instance::solid(
                                preview.x,
                                preview.y,
                                preview.w,
                                preview.h,
                                [accent[0], accent[1], accent[2], 0.24],
                            ));
                            Self::emit_border(
                                &mut self.instances,
                                preview.x,
                                preview.y,
                                preview.w,
                                preview.h,
                                3.0,
                                accent,
                            );
                            draw_pill(
                                &mut self.instances,
                                &mut pick_glyphs,
                                text,
                                preview,
                                drop.badge_label(),
                                accent,
                                fg,
                            );
                        }
                    } else {
                        for p in &tiled {
                            let area = geom.area(p);
                            let (text_label, bg, fg) = if p.pane == pick.source {
                                (" SWAP ".to_string(), colors.leader_bg, colors.leader_fg)
                            } else if let Some(label) = pick.label_for(p.pane) {
                                self.instances.push(Instance::solid(
                                    area.x,
                                    area.y,
                                    area.w,
                                    area.h,
                                    colors.flash_dim_veil,
                                ));
                                (
                                    format!("  {label}  "),
                                    colors.flash_label_bg,
                                    colors.flash_label_fg,
                                )
                            } else {
                                continue;
                            };
                            draw_pill(
                                &mut self.instances,
                                &mut pick_glyphs,
                                text,
                                area,
                                &text_label,
                                bg,
                                fg,
                            );
                        }
                    }
                }

                // 2b. Native GPU collapsible left-docked Agent Sidebar (`PinnedDock`).
                if sidebar_w > 0.0 {
                    self.instances.push(Instance::solid(
                        0.0,
                        0.0,
                        sidebar_w,
                        bar_y,
                        colors.sidebar_bg,
                    ));
                    let border_color = if chrome.sidebar.dock_focused() {
                        colors.active_border
                    } else {
                        colors.sidebar_border
                    };
                    self.instances.push(Instance::solid(
                        (sidebar_w - 1.5).max(0.0),
                        0.0,
                        if chrome.sidebar.dock_focused() {
                            2.0
                        } else {
                            1.0
                        },
                        bar_y,
                        border_color,
                    ));

                    let max_cols = ((sidebar_w - 18.0) / m.width).floor().max(4.0) as usize;
                    let mut sb_glyphs = Vec::new();
                    let mut y = padding;

                    // Header line: WORKSPACES + live agent counts.
                    let (working, waiting, done, error) = chrome.sidebar.agent_summary_counts();
                    let mut header = if chrome.sidebar.dock_focused() {
                        "WORKSPACES *".to_string()
                    } else {
                        "WORKSPACES".to_string()
                    };
                    if waiting > 0 {
                        header.push_str(&format!(" ◆{waiting}"));
                    }
                    if working > 0 {
                        header.push_str(&format!(" ●{working}"));
                    }
                    if error > 0 {
                        header.push_str(&format!(" !{error}"));
                    }
                    if done > 0 {
                        header.push_str(&format!(" ✓{done}"));
                    }
                    text.shape_label(
                        &cut_to_cells(&header, max_cols),
                        (10.0, y),
                        true,
                        colors.sidebar_header_fg,
                        &mut sb_glyphs,
                    );
                    y += m.height + 6.0;
                    self.instances.push(Instance::solid(
                        8.0,
                        y - 3.0,
                        (sidebar_w - 16.0).max(0.0),
                        1.0,
                        colors.sidebar_border,
                    ));

                    if chrome.sidebar.filtering || !chrome.sidebar.filter.is_empty() {
                        let fline = if chrome.sidebar.filtering {
                            format!("/{}_", chrome.sidebar.filter)
                        } else {
                            format!("/{}", chrome.sidebar.filter)
                        };
                        text.shape_label(
                            &cut_to_cells(&fline, max_cols),
                            (10.0, y),
                            false,
                            colors.leader_bg,
                            &mut sb_glyphs,
                        );
                        y += m.height + 4.0;
                    }

                    let rows = chrome.sidebar.visible_rows(session_name);
                    let row_h = (m.height + 5.0).round();
                    let footer_h = m.height + 8.0;
                    // Tail of the selected waiting agent's screen, docked above the footer.
                    let preview = chrome
                        .sidebar
                        .preview
                        .as_ref()
                        .map(|(_, lines)| lines)
                        .filter(|_| chrome.sidebar.dock_focused());
                    let preview_h =
                        preview.map_or(0.0, |lines| (lines.len() as f32 + 1.0) * m.height + 14.0);
                    let preview_y = (bar_y - footer_h - preview_h).max(y);
                    let max_y = preview_y.max(y);
                    let visible_cap = ((max_y - y) / row_h).floor().max(0.0) as usize;
                    let first_row = if chrome.sidebar.dock_focused()
                        && visible_cap > 0
                        && rows.len() > visible_cap
                    {
                        let sel = chrome.sidebar.selected_idx.min(rows.len() - 1);
                        if sel >= visible_cap {
                            (sel + 1 - visible_cap).min(rows.len() - visible_cap)
                        } else {
                            0
                        }
                    } else {
                        0
                    };

                    for (idx, row) in rows.iter().enumerate().skip(first_row) {
                        if y + row_h > max_y {
                            break;
                        }
                        let is_selected =
                            chrome.sidebar.dock_focused() && idx == chrome.sidebar.selected_idx;
                        match row {
                            SidebarRow::Host { host, status, .. } => {
                                if is_selected {
                                    self.instances.push(Instance::solid(
                                        4.0,
                                        y,
                                        (sidebar_w - 10.0).max(0.0),
                                        row_h,
                                        colors.sidebar_item_selected_bg,
                                    ));
                                }
                                let label = format!("⇄ {host} · {status}");
                                text.shape_label(
                                    &cut_to_cells(&label, max_cols),
                                    (8.0, y + 2.0),
                                    false,
                                    colors.tab_inactive_fg,
                                    &mut sb_glyphs,
                                );
                            }
                            // The dock shows the switcher's rows while the switcher is open.
                            SidebarRow::NewSession { label, name, .. } => {
                                let line = format!("+ {name} on {label}");
                                text.shape_label(
                                    &cut_to_cells(&line, max_cols),
                                    (8.0, y + 2.0),
                                    false,
                                    colors.tab_inactive_fg,
                                    &mut sb_glyphs,
                                );
                            }
                            SidebarRow::Session {
                                host,
                                name,
                                active,
                                tab_count,
                                ..
                            } => {
                                if is_selected {
                                    self.instances.push(Instance::solid(
                                        4.0,
                                        y,
                                        (sidebar_w - 10.0).max(0.0),
                                        row_h,
                                        colors.sidebar_item_selected_bg,
                                    ));
                                } else if *active {
                                    self.instances.push(Instance::solid(
                                        4.0,
                                        y,
                                        (sidebar_w - 10.0).max(0.0),
                                        row_h,
                                        colors.sidebar_item_active_bg,
                                    ));
                                }
                                let name = SidebarRow::session_label(host.as_deref(), name);
                                let label = format!("▾ {name} ({tab_count})");
                                text.shape_label(
                                    &cut_to_cells(&label, max_cols),
                                    (8.0, y + 2.0),
                                    true,
                                    if *active {
                                        colors.tab_active_fg
                                    } else {
                                        colors.sidebar_header_fg
                                    },
                                    &mut sb_glyphs,
                                );
                            }
                            SidebarRow::Tab {
                                tab_index,
                                name,
                                is_current,
                                agent,
                                process,
                                ..
                            } => {
                                if is_selected {
                                    self.instances.push(Instance::solid(
                                        4.0,
                                        y,
                                        (sidebar_w - 10.0).max(0.0),
                                        row_h,
                                        colors.sidebar_item_selected_bg,
                                    ));
                                } else if *is_current {
                                    self.instances.push(Instance::solid(
                                        4.0,
                                        y,
                                        (sidebar_w - 10.0).max(0.0),
                                        row_h,
                                        colors.sidebar_item_active_bg,
                                    ));
                                }
                                if *is_current {
                                    self.instances.push(Instance::solid(
                                        4.0,
                                        y + 2.0,
                                        2.5,
                                        (row_h - 4.0).max(4.0),
                                        colors.active_border,
                                    ));
                                }
                                let glyph = agent.as_ref().map_or("·", agent_status_glyph);
                                let glyph_color = Self::agent_color(agent.as_ref(), colors);
                                text.shape_label(
                                    glyph,
                                    (14.0, y + 2.0),
                                    true,
                                    glyph_color,
                                    &mut sb_glyphs,
                                );

                                let suffix = if let Some(summary) =
                                    agent.as_ref().and_then(Self::format_agent_badge_text)
                                {
                                    format!(" · {summary}")
                                } else if let Some(proc) = process.as_deref() {
                                    format!(" · {proc}")
                                } else {
                                    String::new()
                                };
                                let elapsed = agent
                                    .as_ref()
                                    .filter(|a| a.state != WireAgentState::Idle)
                                    .map(|a| format!(" {}", agent_status_elapsed(chrome.now_ms, a)))
                                    .unwrap_or_default();
                                let label = if *name == tab_index.to_string() {
                                    format!("{tab_index}{elapsed}{suffix}")
                                } else {
                                    format!("{tab_index}:{name}{elapsed}{suffix}")
                                };
                                text.shape_label(
                                    &cut_to_cells(&label, max_cols.saturating_sub(2)),
                                    (14.0 + m.width * 1.8, y + 2.0),
                                    *is_current,
                                    if *is_current {
                                        colors.tab_active_fg
                                    } else {
                                        colors.tab_inactive_fg
                                    },
                                    &mut sb_glyphs,
                                );
                            }
                        }

                        hitboxes.sidebar.push(SidebarHitbox {
                            target: row.target(),
                            x0: 0.0,
                            x1: sidebar_w,
                            y0: y,
                            y1: y + row_h,
                        });
                        y += row_h + 2.0;
                    }

                    if let Some(lines) = preview {
                        let box_w = (sidebar_w - 10.0).max(0.0);
                        self.instances.push(Instance::solid(
                            4.0,
                            preview_y,
                            box_w,
                            preview_h - 4.0,
                            colors.sidebar_item_active_bg,
                        ));
                        self.instances.push(Instance::solid(
                            4.0,
                            preview_y,
                            2.5,
                            preview_h - 4.0,
                            colors.status_waiting,
                        ));
                        let header = if chrome.sidebar.replying.is_some() {
                            "REPLY: keys go to agent · Esc"
                        } else {
                            "1-9/y: answer · r: type"
                        };
                        let mut ly = preview_y + 5.0;
                        text.shape_label(
                            &cut_to_cells(header, max_cols),
                            (12.0, ly),
                            true,
                            colors.status_waiting,
                            &mut sb_glyphs,
                        );
                        for line in lines {
                            ly += m.height;
                            text.shape_label(
                                &cut_to_cells(line, max_cols.saturating_sub(1)),
                                (12.0, ly),
                                false,
                                colors.tab_active_fg,
                                &mut sb_glyphs,
                            );
                        }
                    }

                    // Subtle footer legend.
                    let hint = if chrome.sidebar.dock_focused() {
                        "j/k · Enter · M:merge · /:find · Tab:agent · Esc"
                    } else {
                        "b:toggle · B:focus · w:switch"
                    };
                    text.shape_label(
                        &cut_to_cells(hint, max_cols),
                        (8.0, (bar_y - m.height - 4.0).max(padding)),
                        false,
                        colors.status_fg,
                        &mut sb_glyphs,
                    );

                    for g in &sb_glyphs {
                        if g.x + g.entry.width as f32 <= sidebar_w {
                            self.instances.push(Instance::glyph(g));
                        }
                    }
                }

                // 3. Native GPU bottom tab bar.
                self.instances
                    .push(Instance::solid(0.0, bar_y, vw, bar_h, colors.tab_bar_bg));
                self.instances
                    .push(Instance::solid(0.0, bar_y, vw, 1.0, colors.tab_bar_border));

                // OSC 9;4 progress bar along the top edge of the tab bar.
                if let Some((prog_state, pct)) = chrome.progress
                    && prog_state != WireProgressState::Remove
                {
                    let (frac, color) = match prog_state {
                        WireProgressState::Set => (
                            (pct.unwrap_or(0) as f32 / 100.0).clamp(0.02, 1.0),
                            colors.progress_set,
                        ),
                        WireProgressState::Error => (
                            (pct.unwrap_or(100) as f32 / 100.0).clamp(0.05, 1.0),
                            colors.progress_error,
                        ),
                        WireProgressState::Pause => (
                            (pct.unwrap_or(100) as f32 / 100.0).clamp(0.05, 1.0),
                            colors.progress_pause,
                        ),
                        WireProgressState::Indeterminate => (0.35, colors.progress_indeterminate),
                        WireProgressState::Remove => (0.0, [0.0; 4]),
                    };
                    if frac > 0.0 {
                        self.instances
                            .push(Instance::solid(0.0, bar_y, vw * frac, 2.5, color));
                    }
                }

                let mut bar_glyphs = Vec::new();
                let text_y = bar_y + ((bar_h - m.height) * 0.5).floor();
                let mut cursor_x = 10.0f32;

                if let Some(rename_buf) = chrome.rename_prompt {
                    let badge = " RENAME TAB ";
                    let badge_w = badge.chars().count() as f32 * m.width;
                    self.instances.push(Instance::solid(
                        cursor_x,
                        bar_y + 3.0,
                        badge_w,
                        bar_h - 6.0,
                        colors.leader_bg,
                    ));
                    text.shape_label(
                        badge,
                        (cursor_x, text_y),
                        true,
                        colors.leader_fg,
                        &mut bar_glyphs,
                    );
                    cursor_x += badge_w + 10.0;

                    let prompt = format!("{rename_buf}_   [Enter save · Esc cancel]");
                    text.shape_label(
                        &prompt,
                        (cursor_x, text_y),
                        false,
                        colors.tab_active_fg,
                        &mut bar_glyphs,
                    );
                } else if let Some(pick) = chrome.pane_pick {
                    let side_word = |side: Direction| match side {
                        Direction::Left => "left of",
                        Direction::Right => "right of",
                        Direction::Up => "above",
                        Direction::Down => "below",
                    };
                    let (badge, badge_bg, badge_fg, prompt) =
                        if let Some(drag) = pick.drag.filter(|d| d.active) {
                            let (bg, fg, prompt) = match drag.drop {
                                Some(DropTarget::Swap(t)) => (
                                    colors.flash_label_bg,
                                    colors.flash_label_fg,
                                    format!(
                                        "swap pane {} with pane {}  [release: swap · Esc: cancel]",
                                        drag.pane.0, t.0
                                    ),
                                ),
                                Some(DropTarget::Beside { target, side }) => (
                                    colors.session_bg,
                                    colors.session_fg,
                                    format!(
                                        "split pane {} {} pane {}  [release: dock · Esc: cancel]",
                                        drag.pane.0,
                                        side_word(side),
                                        target.0
                                    ),
                                ),
                                Some(DropTarget::Edge(side)) => (
                                    colors.session_bg,
                                    colors.session_fg,
                                    format!(
                                        "dock pane {} to {} edge  [release: dock · Esc: cancel]",
                                        drag.pane.0,
                                        match side {
                                            Direction::Left => "left",
                                            Direction::Right => "right",
                                            Direction::Up => "top",
                                            Direction::Down => "bottom",
                                        }
                                    ),
                                ),
                                None => (
                                    colors.leader_bg,
                                    colors.leader_fg,
                                    format!(
                                        "drag pane {} onto another pane  [release / Esc: cancel]",
                                        drag.pane.0
                                    ),
                                ),
                            };
                            (" MOVE PANE ", bg, fg, prompt)
                        } else {
                            let hint = if pick.targets.len() == 1 {
                                "Enter / label / click: swap · drag: move/split · Esc: cancel"
                            } else {
                                "label / click: swap · drag: move/split · Esc: cancel"
                            };
                            (
                                " SWAP PANE ",
                                colors.flash_label_bg,
                                colors.flash_label_fg,
                                format!("pane {}  [{hint}]", pick.source.0),
                            )
                        };
                    let badge_w = badge.chars().count() as f32 * m.width;
                    self.instances.push(Instance::solid(
                        cursor_x,
                        bar_y + 3.0,
                        badge_w,
                        bar_h - 6.0,
                        badge_bg,
                    ));
                    text.shape_label(badge, (cursor_x, text_y), true, badge_fg, &mut bar_glyphs);
                    cursor_x += badge_w + 10.0;
                    text.shape_label(
                        &prompt,
                        (cursor_x, text_y),
                        false,
                        colors.tab_active_fg,
                        &mut bar_glyphs,
                    );
                } else if let Some(cm) = chrome.copy_mode {
                    let (badge, badge_bg, badge_fg, prompt) = if let Some(ref fl) = cm.flash {
                        match fl.mode {
                            FlashMode::Search => {
                                let match_info = if fl.query.is_empty() {
                                    "type text to jump".to_string()
                                } else {
                                    format!("{} match(es)", fl.targets.len())
                                };
                                (
                                    " FLASH ".to_string(),
                                    colors.flash_label_bg,
                                    colors.flash_label_fg,
                                    format!(
                                        "{}_   ({match_info})  [label: jump · Enter: first · Esc: cancel]",
                                        fl.query
                                    ),
                                )
                            }
                            FlashMode::Hints { action } => {
                                let prompt = if fl.picked.is_some() {
                                    let keys = HintAction::ALL
                                        .map(|a| format!("{}: {}", a.key(), a.label()));
                                    format!(
                                        "[{} · Backspace: labels · Esc: cancel]",
                                        keys.join(" · ")
                                    )
                                } else {
                                    let pfx_info = fl
                                        .label_prefix
                                        .map(|c| format!("prefix `{c}` · "))
                                        .unwrap_or_default();
                                    let pick = action.map_or("pick", HintAction::label);
                                    format!(
                                        "{pfx_info}{} target(s)  [label: {pick} · Esc: cancel]",
                                        fl.targets.len()
                                    )
                                };
                                (
                                    " HINTS ".to_string(),
                                    colors.flash_label_bg,
                                    colors.flash_label_fg,
                                    prompt,
                                )
                            }
                        }
                    } else if cm.search.editing {
                        let dir_ch = if cm.search.backward { '?' } else { '/' };
                        let count_str = if cm.search.query.is_empty() {
                            String::new()
                        } else if cm.search.matches.is_empty() {
                            "  (0 matches)".to_string()
                        } else {
                            let cur = cm.search.current_idx.map(|i| i + 1).unwrap_or(0);
                            let plus = if cm.search.truncated { "+" } else { "" };
                            format!("  ({cur}/{}{plus})", cm.search.matches.len())
                        };
                        (
                            format!(" SEARCH {dir_ch} "),
                            colors.leader_bg,
                            colors.leader_fg,
                            format!(
                                "{}_{count_str}  [Enter confirm · ↑/↓ next/prev · Ctrl+S flash · Esc cancel]",
                                cm.search.query
                            ),
                        )
                    } else {
                        let mode_tag = match cm.visual.map(|v| v.mode) {
                            Some(SelectionMode::Char | SelectionMode::Word) => " COPY · VISUAL ",
                            Some(SelectionMode::Line) => " COPY · V-LINE ",
                            Some(SelectionMode::Block) => " COPY · V-BLOCK ",
                            None => " COPY ",
                        };
                        let total = chrome
                            .pane_scrollbars
                            .get(&cm.pane)
                            .map(|s| s.total)
                            .unwrap_or(1)
                            .max(1);
                        let search_tag = if !cm.search.matches.is_empty() {
                            let cur = cm.search.current_idx.map(|i| i + 1).unwrap_or(0);
                            let plus = if cm.search.truncated { "+" } else { "" };
                            format!(
                                "  /{} ({cur}/{}{plus})",
                                cm.search.query,
                                cm.search.matches.len()
                            )
                        } else {
                            String::new()
                        };
                        let notes_tag = match chrome.copy_mode_notes {
                            0 => String::new(),
                            1 => "  · 1 note (C sends)".to_string(),
                            n => format!("  · {n} notes (C sends)"),
                        };
                        (
                            mode_tag.to_string(),
                            colors.copy_cursor_bg,
                            colors.copy_cursor_fg,
                            format!(
                                "L {}/{} C {}{search_tag}{notes_tag}   [s:flash · S:hints · /:search · v/V/^V:sel · y:yank · p:paste · o:open · Y/O:out · a:send · c:note · q:exit]",
                                cm.cursor.0 + 1,
                                total,
                                cm.cursor.1 + 1
                            ),
                        )
                    };

                    let (badge, badge_bg, badge_fg) = if leader_active {
                        (
                            format!(" PREFIX |{badge}"),
                            colors.leader_bg,
                            colors.leader_fg,
                        )
                    } else {
                        (badge, badge_bg, badge_fg)
                    };
                    let badge_w = badge.chars().count() as f32 * m.width;
                    self.instances.push(Instance::solid(
                        cursor_x,
                        bar_y + 3.0,
                        badge_w,
                        bar_h - 6.0,
                        badge_bg,
                    ));
                    text.shape_label(&badge, (cursor_x, text_y), true, badge_fg, &mut bar_glyphs);
                    cursor_x += badge_w + 10.0;
                    text.shape_label(
                        &prompt,
                        (cursor_x, text_y),
                        false,
                        colors.tab_active_fg,
                        &mut bar_glyphs,
                    );
                } else {
                    // Session badge (highlights when leader prefix is active)
                    let sess_label = if leader_active {
                        format!(" PREFIX | {} ", layout.session_name)
                    } else {
                        format!(" {} ", layout.session_name)
                    };
                    let sess_w = (sess_label.chars().count() as f32 * m.width).max(m.width * 3.0);
                    let (sess_bg, sess_fg) = if leader_active {
                        (colors.leader_bg, colors.leader_fg)
                    } else {
                        (colors.session_bg, colors.session_fg)
                    };
                    self.instances.push(Instance::solid(
                        cursor_x,
                        bar_y + 3.0,
                        sess_w,
                        bar_h - 6.0,
                        sess_bg,
                    ));
                    text.shape_label(
                        &sess_label,
                        (cursor_x, text_y),
                        true,
                        sess_fg,
                        &mut bar_glyphs,
                    );
                    cursor_x += sess_w + 10.0;

                    // Tab pills (with live agent status glyph when active/waiting/done/error)
                    for t in &layout.tabs {
                        let is_default_name = t.name == t.index.to_string();
                        let has_attention = !t.active && chrome.attention_tabs.contains(&t.id);
                        let agent_state = t
                            .agent
                            .as_ref()
                            .map(|a| a.state)
                            .filter(|&st| st != WireAgentState::Idle);
                        let agent_mark = t
                            .agent
                            .as_ref()
                            .filter(|a| a.state != WireAgentState::Idle)
                            .map(|a| {
                                format!(
                                    " {} {}",
                                    agent_status_glyph(a),
                                    agent_status_elapsed(chrome.now_ms, a)
                                )
                            })
                            .unwrap_or_default();
                        let attn_mark = if has_attention && agent_state.is_none() {
                            " •"
                        } else {
                            ""
                        };
                        let suffix = if t.zoomed { " [Z]" } else { "" };
                        let label = if is_default_name {
                            format!(" {}{suffix}{agent_mark}{attn_mark} ", t.index)
                        } else {
                            format!(" {}:{}{suffix}{agent_mark}{attn_mark} ", t.index, t.name)
                        };
                        let pill_w = (label.chars().count() as f32 * m.width).max(m.width * 3.0);
                        let (pill_bg, pill_fg) = if t.active {
                            (colors.tab_active_bg, colors.tab_active_fg)
                        } else if has_attention || agent_state == Some(WireAgentState::Waiting) {
                            (colors.tab_attention_bg, colors.tab_attention_fg)
                        } else {
                            (colors.tab_inactive_bg, colors.tab_inactive_fg)
                        };
                        self.instances.push(Instance::solid(
                            cursor_x,
                            bar_y + 3.0,
                            pill_w,
                            bar_h - 6.0,
                            pill_bg,
                        ));
                        if agent_state.is_some() {
                            self.instances.push(Instance::solid(
                                cursor_x,
                                bar_y + bar_h - 5.0,
                                pill_w,
                                2.0,
                                Self::agent_color(t.agent.as_ref(), colors),
                            ));
                        }
                        text.shape_label(
                            &label,
                            (cursor_x, text_y),
                            t.active,
                            pill_fg,
                            &mut bar_glyphs,
                        );
                        hitboxes.tabs.push(TabHitbox {
                            id: t.id,
                            index: t.index,
                            x0: cursor_x,
                            x1: cursor_x + pill_w,
                            y0: bar_y,
                            y1: vh,
                        });
                        cursor_x += pill_w + 6.0;
                    }

                    // Right-side status hints
                    let mut tags: Vec<String> = Vec::new();
                    if let Some(position) = chrome
                        .pane_scrollbars
                        .get(&layout.focused_pane)
                        .and_then(|sb| scroll_position_label(*sb))
                    {
                        tags.push(format!("[{position}]"));
                    }
                    if floating.is_some() {
                        tags.push("POPUP".to_string());
                    }
                    if layout.zoomed {
                        tags.push("ZOOM".to_string());
                    }
                    if chrome.inbox_badge_count > 0 {
                        tags.push(format!("INBOX {}", chrome.inbox_badge_count));
                    }
                    let prefix = if tags.is_empty() {
                        String::new()
                    } else {
                        format!("{}  ", tags.join(" "))
                    };
                    let status = if let Some(link) = chrome.hovered_link {
                        let label = link.label.as_str();
                        let max_chars = 64usize;
                        let truncated: String = if label.chars().count() > max_chars {
                            format!("{}…", label.chars().take(max_chars - 1).collect::<String>())
                        } else {
                            label.to_string()
                        };
                        let modifier = link.modifier.label();
                        format!("{modifier}+click: {truncated}")
                    } else {
                        format!(
                            "{prefix}pane:{}  kitty:0b{:05b}",
                            layout.focused_pane.0, kitty_flags
                        )
                    };
                    let status_fg = if chrome.hovered_link.is_some() {
                        colors.link_fg
                    } else {
                        colors.status_fg
                    };
                    let status_w = status.chars().count() as f32 * m.width;
                    if vw - status_w - 12.0 > cursor_x {
                        text.shape_label(
                            &status,
                            (vw - status_w - 12.0, text_y),
                            false,
                            status_fg,
                            &mut bar_glyphs,
                        );
                    }
                }
                for g in &bar_glyphs {
                    self.instances.push(Instance::glyph(g));
                }

                // 4. Floating PTY popup layer (above tiled panes and tab bar).
                if let Some(pop) = floating {
                    let (ox, oy) = geom.grid_origin(pop);
                    let pw = pop.cols as f32 * m.width;
                    let ph = pop.rows as f32 * m.height;
                    let frame_pad = 10.0;

                    // Dimmed backdrop
                    self.instances
                        .push(Instance::solid(0.0, 0.0, vw, vh, colors.popup_backdrop));
                    // Rounded GPU popup container (honoring popup pane's own OSC 11 default_bg).
                    let pop_bg = frames
                        .get(&pop.pane)
                        .map(|f| {
                            chrome
                                .theme_remap
                                .map_or(f.default_bg, |rm| rm.map_rgb(f.default_bg))
                        })
                        .unwrap_or(clear_bg);
                    self.instances.push(Instance::rounded(
                        (ox - frame_pad).max(0.0),
                        (oy - frame_pad).max(0.0),
                        pw + frame_pad * 2.0,
                        ph + frame_pad * 2.0,
                        [
                            pop_bg.r as f32 / 255.0,
                            pop_bg.g as f32 / 255.0,
                            pop_bg.b as f32 / 255.0,
                            0.98,
                        ],
                    ));
                    if let Some(frame) = frames.get(&pop.pane) {
                        Self::emit_pane_contents(
                            &mut self.instances,
                            pop.pane,
                            frame,
                            pop.cols,
                            pop.rows,
                            text,
                            (ox, oy),
                            geom.scale(),
                            window_focused,
                            chrome.selection,
                            chrome.copy_mode,
                            chrome.yank_highlight,
                            chrome.pane_scrollbars.get(&pop.pane).copied(),
                            chrome.hovered_link,
                            colors,
                            chrome.theme_remap,
                            &mut PaneImages {
                                placements: chrome
                                    .pane_placements
                                    .get(&pop.pane)
                                    .map_or(&[], Vec::as_slice),
                                textures: &self.gpu_images,
                                marks: &mut self.image_marks,
                            },
                        );
                        Self::emit_command_marks(
                            &mut self.instances,
                            text,
                            chrome,
                            pop,
                            frame,
                            (ox, oy),
                            // The popup's card ends there.
                            geom.pad_x().min(frame_pad),
                        );
                    }
                    if matches!(
                        chrome.custom_shader,
                        Some((ShaderTarget::Pane(pane), _)) if pane == pop.pane
                    ) {
                        shader_split =
                            Some((self.instances.len() as u32, on_surface(geom.area(pop))));
                    }
                }
            } else {
                Self::emit_pane_contents(
                    &mut self.instances,
                    PaneId(0),
                    fallback_frame,
                    fallback_frame.cols,
                    fallback_frame.rows,
                    text,
                    (padding, padding),
                    (1.0, 1.0),
                    window_focused,
                    chrome.selection,
                    chrome.copy_mode,
                    chrome.yank_highlight,
                    None,
                    chrome.hovered_link,
                    colors,
                    chrome.theme_remap,
                    &mut PaneImages {
                        placements: &[],
                        textures: &self.gpu_images,
                        marks: &mut self.image_marks,
                    },
                );
            }

            // 4a. The shown server is gone or empty: its last frames, dimmed, under one line
            // saying so. Its panes take no input meanwhile.
            if let Some(notice) = chrome.shown_notice {
                self.instances.push(Instance::solid(
                    sidebar_w,
                    0.0,
                    (vw - sidebar_w).max(0.0),
                    bar_y,
                    colors.overlay_backdrop,
                ));
                let line: String = notice.chars().take(72).collect();
                let box_w =
                    (text.measure_label(&line, true) + 32.0).min((vw - sidebar_w).max(64.0));
                let box_h = m.height * 1.6 + 12.0;
                let box_x = sidebar_w + ((vw - sidebar_w - box_w) / 2.0).max(0.0);
                let box_y = ((bar_y - box_h) / 2.0).max(0.0);
                self.instances.push(Instance::rounded(
                    box_x,
                    box_y,
                    box_w,
                    box_h,
                    colors.toast_bg,
                ));
                let mut notice_glyphs = Vec::new();
                text.shape_label(
                    &line,
                    (box_x + 16.0, box_y + 6.0 + m.height * 0.3),
                    true,
                    colors.toast_title_fg,
                    &mut notice_glyphs,
                );
                for g in &notice_glyphs {
                    self.instances.push(Instance::glyph(g));
                }
            }

            // 4b. Native GPU notification toast (OSC 9 / OSC 777 / font zoom / config reload), top-right.
            if let Some((title, body)) = chrome.toast {
                let title_trim: String = title.chars().take(48).collect();
                let body_trim: String = body.chars().take(64).collect();
                let has_title = !title_trim.is_empty();
                let text_cols = title_trim
                    .chars()
                    .count()
                    .max(body_trim.chars().count())
                    .max(12);
                let toast_w =
                    (text_cols as f32 * m.width + 28.0).clamp(200.0, (vw * 0.45).max(200.0));
                let toast_h = if has_title {
                    m.height * 2.7 + 12.0
                } else {
                    m.height * 1.6 + 12.0
                };
                let toast_x = (vw - toast_w - 16.0).max(8.0);
                let toast_y = 14.0;
                self.instances.push(Instance::rounded(
                    toast_x,
                    toast_y,
                    toast_w,
                    toast_h,
                    colors.toast_bg,
                ));
                self.instances.push(Instance::solid(
                    toast_x + 4.0,
                    toast_y + 8.0,
                    3.0,
                    (toast_h - 16.0).max(4.0),
                    colors.toast_accent,
                ));
                let mut toast_glyphs = Vec::new();
                let mut ty = toast_y + 8.0;
                if has_title {
                    text.shape_label(
                        &title_trim,
                        (toast_x + 14.0, ty),
                        true,
                        colors.toast_title_fg,
                        &mut toast_glyphs,
                    );
                    ty += m.height * 1.15;
                }
                if !body_trim.is_empty() {
                    text.shape_label(
                        &body_trim,
                        (toast_x + 14.0, ty),
                        false,
                        colors.toast_body_fg,
                        &mut toast_glyphs,
                    );
                }
                for g in &toast_glyphs {
                    if g.x >= toast_x + 4.0 && g.x + g.entry.width as f32 <= toast_x + toast_w - 6.0
                    {
                        self.instances.push(Instance::glyph(g));
                    }
                }
            }

            // 4c. Modal fuzzy Session / Workspace Switcher (`Ctrl+b w` / `Ctrl+Shift+S`).
            if chrome.sidebar.switcher_open() {
                self.instances
                    .push(Instance::solid(0.0, 0.0, vw, vh, colors.overlay_backdrop));

                let rows = chrome.sidebar.visible_rows(session_name);
                let layout = compute_switcher_layout(
                    rows.len(),
                    chrome.sidebar.selected_idx,
                    vw,
                    vh,
                    m.height,
                );
                let SwitcherLayout {
                    card_x,
                    card_y,
                    card_w,
                    card_h,
                    row_h,
                    first_row,
                    visible_count,
                } = layout;

                self.instances.push(Instance::rounded(
                    card_x,
                    card_y,
                    card_w,
                    card_h,
                    colors.overlay_bg,
                ));
                Self::emit_border(
                    &mut self.instances,
                    card_x,
                    card_y,
                    card_w,
                    card_h,
                    1.5,
                    colors.active_border,
                );

                let max_cols = ((card_w - 36.0) / m.width).floor().max(10.0) as usize;
                let mut sw_glyphs = Vec::new();
                let mut y = card_y + 12.0;

                text.shape_label(
                    "SWITCH WORKSPACE / SESSION",
                    (card_x + 16.0, y),
                    true,
                    colors.overlay_title_fg,
                    &mut sw_glyphs,
                );
                y += m.height + 6.0;

                let filter_prompt = format!("> {}_", chrome.sidebar.filter);
                self.instances.push(Instance::solid(
                    card_x + 14.0,
                    y - 2.0,
                    (card_w - 28.0).max(0.0),
                    m.height + 6.0,
                    colors.tab_bar_bg,
                ));
                text.shape_label(
                    &cut_to_cells(&filter_prompt, max_cols),
                    (card_x + 20.0, y + 1.0),
                    false,
                    colors.overlay_body_fg,
                    &mut sw_glyphs,
                );
                y = layout.rows_top(m.height);

                if rows.is_empty() {
                    text.shape_label(
                        &cut_to_cells("No matching workspaces", max_cols),
                        (card_x + 18.0, y + 2.0),
                        false,
                        colors.leader_bg,
                        &mut sw_glyphs,
                    );
                } else {
                    for (idx, row) in rows.iter().enumerate().skip(first_row).take(visible_count) {
                        let selected = idx == chrome.sidebar.selected_idx;
                        if selected {
                            self.instances.push(Instance::solid(
                                card_x + 12.0,
                                y,
                                (card_w - 24.0).max(0.0),
                                row_h,
                                colors.sidebar_item_selected_bg,
                            ));
                        }
                        match row {
                            SidebarRow::Host { host, status, .. } => {
                                let line = format!("⇄ {host} · {status}");
                                text.shape_label(
                                    &cut_to_cells(&line, max_cols),
                                    (card_x + 18.0, y + 3.0),
                                    false,
                                    colors.overlay_muted_fg,
                                    &mut sw_glyphs,
                                );
                            }
                            SidebarRow::NewSession { label, name, .. } => {
                                let line = format!("+ new session `{name}` on {label}");
                                text.shape_label(
                                    &cut_to_cells(&line, max_cols),
                                    (card_x + 18.0, y + 3.0),
                                    selected,
                                    colors.leader_bg,
                                    &mut sw_glyphs,
                                );
                            }
                            SidebarRow::Session {
                                host,
                                name,
                                active,
                                tab_count,
                                attached_clients,
                                ..
                            } => {
                                let tag = if *active { " (current)" } else { "" };
                                let name = SidebarRow::session_label(host.as_deref(), name);
                                let line = format!(
                                    "▾ {name}{tag}  [{tab_count} tab(s) · {attached_clients} client(s)]"
                                );
                                text.shape_label(
                                    &cut_to_cells(&line, max_cols),
                                    (card_x + 18.0, y + 3.0),
                                    true,
                                    colors.sidebar_header_fg,
                                    &mut sw_glyphs,
                                );
                            }
                            SidebarRow::Tab {
                                tab_index,
                                name,
                                is_current,
                                agent,
                                process,
                                ..
                            } => {
                                let glyph = agent.as_ref().map_or("·", agent_status_glyph);
                                text.shape_label(
                                    glyph,
                                    (card_x + 28.0, y + 3.0),
                                    true,
                                    Self::agent_color(agent.as_ref(), colors),
                                    &mut sw_glyphs,
                                );
                                let detail = if let Some(st) = agent.as_ref() {
                                    if let Some(summary) = Self::format_agent_badge_text(st) {
                                        format!("  [{}] {summary}", st.display_state())
                                    } else if st.state != WireAgentState::Idle {
                                        format!("  [{}]", st.display_state())
                                    } else if let Some(proc) = process.as_deref() {
                                        format!("  {proc}")
                                    } else {
                                        String::new()
                                    }
                                } else if let Some(proc) = process.as_deref() {
                                    format!("  {proc}")
                                } else {
                                    String::new()
                                };
                                let line = format!("{tab_index}:{name}{detail}");
                                text.shape_label(
                                    &cut_to_cells(&line, max_cols.saturating_sub(3)),
                                    (card_x + 28.0 + m.width * 2.0, y + 3.0),
                                    *is_current || selected,
                                    if *is_current || selected {
                                        colors.overlay_body_fg
                                    } else {
                                        colors.overlay_muted_fg
                                    },
                                    &mut sw_glyphs,
                                );
                            }
                        }
                        y += row_h + SWITCHER_ROW_GAP;
                    }
                }

                text.shape_label(
                    &cut_to_cells(
                        "Type to filter · ↑/↓ select · Enter switch/create · Esc close",
                        max_cols,
                    ),
                    (card_x + 16.0, layout.rows_bottom(m.height) + 4.0),
                    false,
                    colors.overlay_muted_fg,
                    &mut sw_glyphs,
                );
                for g in &sw_glyphs {
                    if g.x >= card_x + 4.0 && g.x + g.entry.width as f32 <= card_x + card_w - 6.0 {
                        self.instances.push(Instance::glyph(g));
                    }
                }
            }

            // 4d. Native GPU Inbox Modal (`Ctrl+b i`).
            if let Some(inbox) = chrome.inbox {
                self.instances
                    .push(Instance::solid(0.0, 0.0, vw, vh, colors.overlay_backdrop));

                let card_w = (vw * 0.72).clamp(480.0, 900.0).min((vw - 24.0).max(280.0));
                let card_h = (vh * 0.72).clamp(300.0, 640.0).min((vh - 36.0).max(220.0));
                let card_x = ((vw - card_w) * 0.5).round();
                let card_y = ((vh - card_h) * 0.22).round().max(14.0);

                hitboxes.inbox_bounds = ModalBounds {
                    card_x0: card_x,
                    card_y0: card_y,
                    card_x1: card_x + card_w,
                    card_y1: card_y + card_h,
                    active: true,
                };

                self.instances.push(Instance::rounded(
                    card_x,
                    card_y,
                    card_w,
                    card_h,
                    colors.overlay_bg,
                ));
                Self::emit_border(
                    &mut self.instances,
                    card_x,
                    card_y,
                    card_w,
                    card_h,
                    1.5,
                    colors.active_border,
                );

                let max_cols = ((card_w - 36.0) / m.width).floor().max(12.0) as usize;
                let mut inbox_glyphs = Vec::new();
                let mut y = card_y + 12.0;

                // Header + counts badge.
                let (waiting_n, q_n, mail_n, other_n) = inbox.counts();
                let mut summary_parts = Vec::new();
                if waiting_n > 0 {
                    summary_parts.push(format!("{waiting_n} waiting"));
                }
                if q_n > 0 {
                    summary_parts.push(format!("{q_n} question"));
                }
                if mail_n > 0 {
                    summary_parts.push(format!("{mail_n} mail"));
                }
                if other_n > 0 {
                    summary_parts.push(format!("{other_n} other"));
                }
                let badge = if inbox.loading {
                    "loading…".to_string()
                } else if summary_parts.is_empty() {
                    "all clear".to_string()
                } else {
                    summary_parts.join(" · ")
                };
                let badge_w = text.measure_label(&badge, false);
                text.shape_label(
                    "INBOX",
                    (card_x + 16.0, y),
                    true,
                    colors.overlay_title_fg,
                    &mut inbox_glyphs,
                );
                text.shape_label(
                    &badge,
                    ((card_x + card_w - 16.0 - badge_w).max(card_x + 90.0), y),
                    false,
                    colors.overlay_muted_fg,
                    &mut inbox_glyphs,
                );
                y += m.height + 8.0;

                let footer_h = m.height + 14.0;
                let detail_h = (card_h * 0.40).clamp(m.height * 5.0 + 18.0, m.height * 11.0 + 24.0);
                let detail_y = (card_y + card_h - footer_h - detail_h).max(y + m.height * 2.0);
                let list_bottom = (detail_y - 8.0).max(y + m.height);
                let row_h = (m.height + 6.0).round();

                // Item list.
                if inbox.items.is_empty() {
                    let msg = if inbox.loading {
                        "Loading inbox…"
                    } else {
                        "Nothing waiting for you across any session."
                    };
                    text.shape_label(
                        &cut_to_cells(msg, max_cols),
                        (card_x + 18.0, y + 6.0),
                        false,
                        colors.overlay_muted_fg,
                        &mut inbox_glyphs,
                    );
                } else {
                    let visible_rows =
                        (((list_bottom - y) / (row_h + 2.0)).floor().max(1.0)) as usize;
                    let start_idx = if inbox.selected >= visible_rows {
                        inbox.selected + 1 - visible_rows
                    } else {
                        0
                    };
                    for (idx, entry) in inbox
                        .items
                        .iter()
                        .enumerate()
                        .skip(start_idx)
                        .take(visible_rows)
                    {
                        let item = &entry.item;
                        if y + row_h > list_bottom {
                            break;
                        }
                        let selected = idx == inbox.selected;
                        let row_x = card_x + 12.0;
                        let row_w = (card_w - 24.0).max(0.0);
                        hitboxes.inbox_rows.push(InboxHitbox {
                            index: idx,
                            x0: row_x,
                            x1: row_x + row_w,
                            y0: y,
                            y1: y + row_h,
                        });
                        if selected {
                            self.instances.push(Instance::solid(
                                row_x,
                                y,
                                row_w,
                                row_h,
                                colors.sidebar_item_selected_bg,
                            ));
                            self.instances.push(Instance::solid(
                                row_x,
                                y + 2.0,
                                2.5,
                                (row_h - 4.0).max(2.0),
                                colors.active_border,
                            ));
                        }

                        let (tag, tag_color, title_line, age_str) = match item {
                            InboxItem::Attention(it) => {
                                let (t, c) = match (it.status.state, it.status.kind) {
                                    (
                                        WireAgentState::Waiting,
                                        Some(WireBlockedKind::Permission),
                                    ) => ("◆ PERM ", colors.status_waiting),
                                    (WireAgentState::Waiting, Some(WireBlockedKind::Question)) => {
                                        ("◆ ASK  ", colors.status_waiting)
                                    }
                                    (WireAgentState::Waiting, _) => {
                                        ("◆ WAIT ", colors.status_waiting)
                                    }
                                    (WireAgentState::Error, _) => ("! ERR  ", colors.status_error),
                                    (WireAgentState::Working, _) if it.status.is_stalled() => {
                                        ("◌ STALL", colors.status_waiting)
                                    }
                                    (WireAgentState::Done, _) => ("✓ DONE ", colors.status_done),
                                    _ => ("● WORK ", colors.status_working),
                                };
                                let app = it.status.app.as_deref().unwrap_or("agent");
                                let detail = if !it.status.message.is_empty() {
                                    format!(" — {}", it.status.message)
                                } else if let Some(ref title) = it.status.title {
                                    format!(" — {title}")
                                } else {
                                    String::new()
                                };
                                let loc =
                                    format!("{}:{} ({app}){detail}", it.session_name, it.tab_name);
                                (t, c, loc, agent_status_elapsed(chrome.now_ms, &it.status))
                            }
                            InboxItem::Question(q) => {
                                let who = q
                                    .app
                                    .as_deref()
                                    .or(q.session_name.as_deref())
                                    .unwrap_or("agent");
                                let head = q.title.as_deref().unwrap_or(&q.question);
                                let opts_tag = if q.options.is_empty() {
                                    String::new()
                                } else {
                                    format!(" [{} opts]", q.options.len())
                                };
                                (
                                    "? ASK  ",
                                    colors.leader_bg,
                                    format!("#{} {who}: {head}{opts_tag}", q.id.0),
                                    format_elapsed(chrome.now_ms, q.created_at_ms),
                                )
                            }
                            InboxItem::Mail(mail) => {
                                let c = if matches!(mail.delivery, WireMailDelivery::Pending) {
                                    colors.status_waiting
                                } else if mail.from_human {
                                    colors.status_done
                                } else if !mail.read {
                                    colors.active_border
                                } else {
                                    colors.overlay_muted_fg
                                };
                                let delivery_tag = match mail.delivery {
                                    WireMailDelivery::Pending => " [queued]",
                                    WireMailDelivery::Failed { .. } => " [failed]",
                                    _ => "",
                                };
                                let verified_tag = if mail.from_human { " ✓" } else { "" };
                                let subj = mail
                                    .subject
                                    .as_deref()
                                    .unwrap_or_else(|| mail.body.lines().next().unwrap_or(""));
                                let to_str = mail
                                    .to_pane
                                    .map(|p| format!(" → pane {}", p.0))
                                    .unwrap_or_default();
                                (
                                    mail_badge(mail),
                                    c,
                                    format!(
                                        "#{} {}{verified_tag}{to_str}: {subj}{delivery_tag}",
                                        mail.id.0, mail.from_label
                                    ),
                                    format_elapsed(chrome.now_ms, mail.created_at_ms),
                                )
                            }
                        };

                        let tag_x = row_x + 8.0;
                        text.shape_label(tag, (tag_x, y + 3.0), true, tag_color, &mut inbox_glyphs);
                        let tag_w = text.measure_label(tag, true) + m.width;
                        let age_w = text.measure_label(&age_str, false);
                        let age_x = (row_x + row_w - 8.0 - age_w).max(tag_x + tag_w);
                        text.shape_label(
                            &age_str,
                            (age_x, y + 3.0),
                            false,
                            colors.overlay_muted_fg,
                            &mut inbox_glyphs,
                        );
                        let avail_cols = (((age_x - (tag_x + tag_w) - 10.0) / m.width)
                            .floor()
                            .max(6.0)) as usize;
                        // An item of another host says which (ADR-0029).
                        let title_line = match entry.host.as_deref() {
                            Some(host) => format!("{host} · {title_line}"),
                            None => title_line,
                        };
                        text.shape_label(
                            &cut_to_cells(&title_line, avail_cols),
                            (tag_x + tag_w, y + 3.0),
                            selected,
                            if selected {
                                colors.overlay_body_fg
                            } else {
                                colors.overlay_muted_fg
                            },
                            &mut inbox_glyphs,
                        );

                        y += row_h + 2.0;
                    }
                }

                // Detail / Preview box for the selected item.
                let box_x = card_x + 12.0;
                let box_w = (card_w - 24.0).max(0.0);
                let box_h = (card_y + card_h - footer_h - detail_y).max(m.height * 2.0);
                self.instances.push(Instance::solid(
                    box_x,
                    detail_y,
                    box_w,
                    box_h,
                    colors.tab_bar_bg,
                ));
                Self::emit_border(
                    &mut self.instances,
                    box_x,
                    detail_y,
                    box_w,
                    box_h,
                    1.0,
                    colors.tab_bar_border,
                );
                let detail_cols = ((box_w - 20.0) / m.width).floor().max(10.0) as usize;
                let detail_x = box_x + 10.0;
                let mut dy = detail_y + 8.0;
                let mut detail_bottom = detail_y + box_h - 4.0;

                // Inline text input bar when typing a custom answer or mail reply.
                let typing = match &inbox.mode {
                    InboxInputMode::AnswerText { field, .. }
                    | InboxInputMode::ReplyMail { field, .. } => Some(field),
                    _ => None,
                };
                if let Some(field) = typing {
                    let input_y = (detail_y + box_h - m.height - 10.0).max(detail_y + 4.0);
                    Self::emit_filter_box(
                        &mut self.instances,
                        text,
                        colors,
                        (box_x + 6.0, input_y, (box_w - 12.0).max(0.0)),
                        (field, None),
                        &mut inbox_glyphs,
                    );
                    Self::emit_border(
                        &mut self.instances,
                        box_x + 6.0,
                        input_y - 2.0,
                        (box_w - 12.0).max(0.0),
                        m.height + 6.0,
                        1.0,
                        colors.leader_bg,
                    );
                    detail_bottom = input_y - 4.0;
                }

                if let Some(entry) = inbox.selected_entry() {
                    // What it is, its text, and the options to pick from.
                    let (header, header_color, lines, options) = match &entry.item {
                        InboxItem::Attention(it) => {
                            let session_label =
                                SidebarRow::session_label(entry.host.as_deref(), &it.session_name);
                            let header = format!(
                                "pane {} · {}:{} · {}",
                                it.pane.0,
                                session_label,
                                it.tab_name,
                                it.status.display_state()
                            );
                            let lines = if it.status.state != WireAgentState::Waiting {
                                wrap_to_cells(&it.status.message, detail_cols)
                            } else if let Some(((s, p), ref lines)) = inbox.preview
                                && s == entry.server
                                && p == it.pane
                            {
                                let cut = |line: &String| cut_to_cells(line, detail_cols);
                                lines.iter().map(cut).collect()
                            } else {
                                vec!["Loading live pane preview…".to_string()]
                            };
                            let color = Self::agent_color(Some(&it.status), colors);
                            (header, color, lines, Vec::new())
                        }
                        InboxItem::Question(q) => {
                            let title = q.title.as_deref().unwrap_or("Question").to_string();
                            let pill = |(i, opt): (usize, &WirePickOption)| {
                                cut_to_cells(&format!(" [{}] {} ", i + 1, opt.label), detail_cols)
                            };
                            let pills = match typing {
                                Some(_) => Vec::new(),
                                None => q.options.iter().enumerate().map(pill).collect(),
                            };
                            let lines = wrap_to_cells(&q.question, detail_cols);
                            (title, colors.leader_bg, lines, pills)
                        }
                        InboxItem::Mail(mail) => {
                            let verified = if mail.from_human { " · verified" } else { "" };
                            let delivery = match &mail.delivery {
                                WireMailDelivery::Pending => " · queued (target waiting)",
                                WireMailDelivery::Delivered => " · delivered",
                                WireMailDelivery::MailboxOnly => " · mailbox",
                                WireMailDelivery::Failed { reason } => {
                                    if reason == "pane_exited" {
                                        " · pane exited"
                                    } else {
                                        " · failed"
                                    }
                                }
                            };
                            let header = format!("From: {}{verified}{delivery}", mail.from_label);
                            let mut lines = match &mail.subject {
                                Some(subj) => {
                                    wrap_to_cells(&format!("Subject: {subj}"), detail_cols)
                                }
                                None => Vec::new(),
                            };
                            lines.extend(wrap_to_cells(&mail.body, detail_cols));
                            (header, colors.active_border, lines, Vec::new())
                        }
                    };

                    let option_h = m.height + 5.0;
                    let below_header = dy + m.height + 4.0;
                    let room = (detail_bottom - below_header).max(m.height);
                    let places = flow_in_rows(options.iter().map(|o| cells_of(o)), detail_cols);
                    let option_rows = places.last().map_or(0, |(row, _)| row + 1);
                    let selected_row = places.get(inbox.selected_option).map_or(0, |p| p.0);
                    // Rows of options are a little higher than those of text.
                    let row_h = if options.is_empty() {
                        m.height
                    } else {
                        option_h
                    };
                    let rows = (room / row_h).floor().max(1.0) as usize;
                    let layout =
                        lay_out_detail(rows, lines.len(), option_rows, selected_row, inbox.scroll);
                    hitboxes.inbox_detail = DetailRoom {
                        lines: layout.text.len(),
                        max_scroll: layout.max_scroll,
                    };

                    let more = if layout.max_scroll > 0 {
                        let (first, last) = (layout.text.start + 1, layout.text.end);
                        format!("{first}-{last}/{} · PgUp/PgDn", lines.len())
                    } else {
                        String::new()
                    };
                    let header_cols = detail_cols.saturating_sub(cells_of(&more) + 1).max(1);
                    text.shape_label(
                        &cut_to_cells(&header, header_cols),
                        (detail_x, dy),
                        true,
                        header_color,
                        &mut inbox_glyphs,
                    );
                    let more_w = text.measure_label(&more, false);
                    text.shape_label(
                        &more,
                        (box_x + box_w - 10.0 - more_w, dy),
                        false,
                        colors.overlay_muted_fg,
                        &mut inbox_glyphs,
                    );
                    dy = below_header;
                    for line in &lines[layout.text.clone()] {
                        text.shape_label(
                            line,
                            (detail_x, dy),
                            false,
                            colors.overlay_body_fg,
                            &mut inbox_glyphs,
                        );
                        dy += m.height;
                    }
                    dy += 4.0;
                    for (oi, (pill, &(row, col))) in options.iter().zip(&places).enumerate() {
                        if !layout.options.contains(&row) {
                            continue;
                        }
                        let is_sel = oi == inbox.selected_option;
                        let ox = detail_x + col as f32 * m.width;
                        let oy = dy + (row - layout.options.start) as f32 * option_h;
                        let (bg, fg) = if is_sel {
                            (colors.leader_bg, colors.leader_fg)
                        } else {
                            (colors.sidebar_item_active_bg, colors.overlay_body_fg)
                        };
                        let pw = cells_of(pill) as f32 * m.width;
                        self.instances
                            .push(Instance::solid(ox, oy - 1.0, pw, m.height + 4.0, bg));
                        text.shape_label(pill, (ox, oy + 1.0), is_sel, fg, &mut inbox_glyphs);
                    }
                }

                // Footer hint.
                let footer = inbox.footer_hint(chrome.config);
                let footer_color = match inbox.mode {
                    InboxInputMode::ReplyWaiting { .. } => colors.status_waiting,
                    InboxInputMode::AnswerText { .. } | InboxInputMode::ReplyMail { .. } => {
                        colors.leader_bg
                    }
                    InboxInputMode::Browse => colors.overlay_muted_fg,
                };
                text.shape_label(
                    &cut_to_cells(&footer, max_cols),
                    (card_x + 16.0, card_y + card_h - m.height - 8.0),
                    matches!(inbox.mode, InboxInputMode::ReplyWaiting { .. }),
                    footer_color,
                    &mut inbox_glyphs,
                );

                let clip_x0 = card_x + 4.0;
                let clip_x1 = card_x + card_w - 4.0;
                let clip_y0 = card_y + 4.0;
                let clip_y1 = card_y + card_h - 4.0;
                for g in &inbox_glyphs {
                    if g.x >= clip_x0
                        && g.x + g.entry.width as f32 <= clip_x1
                        && g.y >= clip_y0
                        && g.y + g.entry.height as f32 <= clip_y1
                    {
                        self.instances.push(Instance::glyph(g));
                    }
                }
            }

            // 4e. Unified native GPU Modal (Command Palette, `iskra input`, `iskra pick`). Over the
            // Inbox: a prompt that arrives while it is open gets the keys.
            if let Some(modal) = chrome.modal {
                self.instances
                    .push(Instance::solid(0.0, 0.0, vw, vh, colors.overlay_backdrop));

                let mut modal_glyphs = Vec::new();
                match &modal.kind {
                    ModalKind::Input(st) => {
                        let card_w = (vw * 0.50).clamp(360.0, 620.0).min((vw - 24.0).max(240.0));
                        let card_h = (m.height * 4.4 + 36.0).min((vh - 48.0).max(120.0));
                        let card_x = ((vw - card_w) * 0.5).round();
                        let card_y = ((vh - card_h) * 0.30).round().max(16.0);

                        hitboxes.modal_bounds = ModalBounds {
                            card_x0: card_x,
                            card_y0: card_y,
                            card_x1: card_x + card_w,
                            card_y1: card_y + card_h,
                            active: true,
                        };

                        self.instances.push(Instance::rounded(
                            card_x,
                            card_y,
                            card_w,
                            card_h,
                            colors.overlay_bg,
                        ));
                        Self::emit_border(
                            &mut self.instances,
                            card_x,
                            card_y,
                            card_w,
                            card_h,
                            1.5,
                            colors.active_border,
                        );

                        let max_cols = ((card_w - 36.0) / m.width).floor().max(10.0) as usize;
                        let mut y = card_y + 12.0;
                        text.shape_label(
                            &cut_to_cells(&st.title, max_cols),
                            (card_x + 16.0, y),
                            true,
                            colors.overlay_title_fg,
                            &mut modal_glyphs,
                        );
                        y += m.height + 10.0;

                        let box_x = card_x + 14.0;
                        let box_w = (card_w - 28.0).max(0.0);
                        let box_h = m.height + 8.0;
                        self.instances.push(Instance::solid(
                            box_x,
                            y - 2.0,
                            box_w,
                            box_h,
                            colors.tab_bar_bg,
                        ));
                        Self::emit_border(
                            &mut self.instances,
                            box_x,
                            y - 2.0,
                            box_w,
                            box_h,
                            1.0,
                            colors.tab_bar_border,
                        );

                        let input_cols = ((box_w - 16.0) / m.width).floor().max(4.0) as usize;
                        let text_x = box_x + 8.0;
                        let text_y = y + 2.0;
                        Self::emit_field_text(
                            &mut self.instances,
                            text,
                            colors,
                            (text_x, text_y, box_x + box_w - 6.0),
                            input_cols,
                            (&st.field.display_value(st.password), st.field.cursor),
                            st.placeholder.as_deref(),
                            &mut modal_glyphs,
                        );

                        text.shape_label(
                            &cut_to_cells(&st.footer(), max_cols),
                            (card_x + 16.0, card_y + card_h - m.height - 8.0),
                            false,
                            if st.refused {
                                colors.status_error
                            } else {
                                colors.overlay_muted_fg
                            },
                            &mut modal_glyphs,
                        );
                    }
                    ModalKind::History(search) => Self::emit_history_search(
                        &mut self.instances,
                        &mut hitboxes,
                        text,
                        colors,
                        (vw, vh),
                        search,
                        &mut modal_glyphs,
                    ),
                    ModalKind::Pick(st) => {
                        let row_h = (m.height + 6.0).round();
                        let chrome_overhead = m.height * 3.8 + 26.0;
                        let max_rows_by_vh = (((vh - 48.0).max(160.0) - chrome_overhead)
                            / (row_h + 2.0))
                            .floor()
                            .max(1.0) as usize;
                        let visible_count = st.filtered.len().clamp(1, 12.min(max_rows_by_vh));
                        let card_w = (vw * 0.58).clamp(400.0, 740.0).min((vw - 24.0).max(240.0));
                        let card_h = (chrome_overhead + visible_count as f32 * (row_h + 2.0))
                            .min((vh - 48.0).max(160.0));
                        let card_x = ((vw - card_w) * 0.5).round();
                        let card_y = ((vh - card_h) * 0.24).round().max(16.0);

                        hitboxes.modal_bounds = ModalBounds {
                            card_x0: card_x,
                            card_y0: card_y,
                            card_x1: card_x + card_w,
                            card_y1: card_y + card_h,
                            active: true,
                        };

                        self.instances.push(Instance::rounded(
                            card_x,
                            card_y,
                            card_w,
                            card_h,
                            colors.overlay_bg,
                        ));
                        Self::emit_border(
                            &mut self.instances,
                            card_x,
                            card_y,
                            card_w,
                            card_h,
                            1.5,
                            colors.active_border,
                        );

                        let max_cols = ((card_w - 36.0) / m.width).floor().max(10.0) as usize;
                        let mut y = card_y + 12.0;

                        // Header: title on left, match/multi count on right.
                        let count_badge = if st.multi && !st.checked.is_empty() {
                            format!(
                                "{} selected · {}/{}",
                                st.checked.len(),
                                st.filtered.len(),
                                st.options.len()
                            )
                        } else {
                            format!("{}/{}", st.filtered.len(), st.options.len())
                        };
                        let badge_w = text.measure_label(&count_badge, false);
                        let title_max_cols =
                            ((card_w - 40.0 - badge_w) / m.width).floor().max(6.0) as usize;
                        text.shape_label(
                            &cut_to_cells(&st.title, title_max_cols),
                            (card_x + 16.0, y),
                            true,
                            colors.overlay_title_fg,
                            &mut modal_glyphs,
                        );
                        text.shape_label(
                            &count_badge,
                            ((card_x + card_w - 16.0 - badge_w).max(card_x + 16.0), y),
                            false,
                            colors.overlay_muted_fg,
                            &mut modal_glyphs,
                        );
                        y += m.height + 8.0;

                        Self::emit_filter_box(
                            &mut self.instances,
                            text,
                            colors,
                            (card_x + 14.0, y, (card_w - 28.0).max(0.0)),
                            (&st.field, st.placeholder.as_deref()),
                            &mut modal_glyphs,
                        );
                        y += m.height + 12.0;

                        let list_bottom = card_y + card_h - m.height - 12.0;
                        if st.filtered.is_empty() {
                            let empty_msg =
                                st.empty_message.as_deref().unwrap_or("No matching items");
                            text.shape_label(
                                &cut_to_cells(empty_msg, max_cols),
                                (card_x + 18.0, y + 2.0),
                                false,
                                colors.overlay_muted_fg,
                                &mut modal_glyphs,
                            );
                        } else {
                            let start_idx = if st.selected_pos >= visible_count {
                                st.selected_pos + 1 - visible_count
                            } else {
                                0
                            };
                            for (filtered_pos, &(opt_idx, _)) in st
                                .filtered
                                .iter()
                                .enumerate()
                                .skip(start_idx)
                                .take(visible_count)
                            {
                                if y + row_h > list_bottom {
                                    break;
                                }
                                let selected = filtered_pos == st.selected_pos;
                                let row_x = card_x + 12.0;
                                let row_w = (card_w - 24.0).max(0.0);
                                hitboxes.modal_rows.push(ModalHitbox {
                                    filtered_pos,
                                    x0: row_x,
                                    x1: row_x + row_w,
                                    y0: y,
                                    y1: y + row_h,
                                });
                                if selected {
                                    self.instances.push(Instance::solid(
                                        row_x,
                                        y,
                                        row_w,
                                        row_h,
                                        colors.sidebar_item_selected_bg,
                                    ));
                                    self.instances.push(Instance::solid(
                                        row_x,
                                        y + 2.0,
                                        2.5,
                                        (row_h - 4.0).max(2.0),
                                        colors.active_border,
                                    ));
                                }

                                let opt = &st.options[opt_idx];
                                let mut label_x = row_x + 8.0;
                                if st.multi {
                                    let is_checked = st.checked.contains(&opt_idx);
                                    let mark = if is_checked { "[✓] " } else { "[ ] " };
                                    text.shape_label(
                                        mark,
                                        (label_x, y + 3.0),
                                        is_checked,
                                        if is_checked {
                                            colors.leader_bg
                                        } else {
                                            colors.overlay_muted_fg
                                        },
                                        &mut modal_glyphs,
                                    );
                                    label_x += text.measure_label(mark, is_checked);
                                }

                                let mut detail_reserve = 8.0f32;
                                if let Some(ref detail) = opt.detail
                                    && !detail.is_empty()
                                {
                                    let max_detail_cols = (max_cols / 3).max(8);
                                    let detail_trunc = cut_to_cells(detail, max_detail_cols);
                                    let detail_w = text.measure_label(&detail_trunc, false);
                                    if detail_w + m.width * 10.0 < (row_x + row_w - label_x) {
                                        let dx = row_x + row_w - 8.0 - detail_w;
                                        text.shape_label(
                                            &detail_trunc,
                                            (dx, y + 3.0),
                                            false,
                                            colors.overlay_muted_fg,
                                            &mut modal_glyphs,
                                        );
                                        detail_reserve = detail_w + 20.0;
                                    }
                                }

                                let avail_label_w =
                                    (row_x + row_w - label_x - detail_reserve).max(m.width * 4.0);
                                let label_cols =
                                    (avail_label_w / m.width).floor().max(4.0) as usize;
                                text.shape_label(
                                    &cut_to_cells(&opt.label, label_cols),
                                    (label_x, y + 3.0),
                                    selected,
                                    if selected {
                                        colors.overlay_body_fg
                                    } else {
                                        colors.overlay_muted_fg
                                    },
                                    &mut modal_glyphs,
                                );
                                y += row_h + 2.0;
                            }
                        }

                        let footer = if st.multi {
                            "Type to filter · ↑/↓ move · Tab toggle · Enter confirm · Esc cancel"
                        } else {
                            "Type to filter · ↑/↓ select · Enter confirm · Esc cancel"
                        };
                        text.shape_label(
                            &cut_to_cells(footer, max_cols),
                            (card_x + 16.0, card_y + card_h - m.height - 8.0),
                            false,
                            colors.overlay_muted_fg,
                            &mut modal_glyphs,
                        );
                    }
                }

                let clip_x0 = hitboxes.modal_bounds.card_x0 + 4.0;
                let clip_x1 = hitboxes.modal_bounds.card_x1 - 4.0;
                let clip_y0 = hitboxes.modal_bounds.card_y0 + 4.0;
                let clip_y1 = hitboxes.modal_bounds.card_y1 - 4.0;
                for g in &modal_glyphs {
                    if g.x >= clip_x0
                        && g.x + g.entry.width as f32 <= clip_x1
                        && g.y >= clip_y0
                        && g.y + g.entry.height as f32 <= clip_y1
                    {
                        self.instances.push(Instance::glyph(g));
                    }
                }
            }

            // 5. Optional help & diagnostic overlay card (`Ctrl+b ?` / `Ctrl+b o` / `Ctrl+Shift+O`).
            if show_overlay {
                self.instances
                    .push(Instance::solid(0.0, 0.0, vw, vh, colors.overlay_backdrop));

                let (cols, rows, tab_n, pane_n) = match layout {
                    Some(l) => {
                        let (cols, rows) = l.viewport.grid(l.viewport.bounds());
                        (cols, rows, l.tabs.len(), l.panes.len())
                    }
                    None => (fallback_frame.cols, fallback_frame.rows, 1, 1),
                };
                let content = HelpOverlayContent::build(
                    session_name,
                    (cols, rows, tab_n, pane_n),
                    kitty_flags,
                    chrome.theme_name,
                    chrome.font_info,
                    chrome.leader_label,
                );

                // Measure actual shaped widths (falling back to cell estimates via `.max`) so
                // wide/fallback glyphs or bold text never overflow the card horizontally.
                let title_w = text.measure_label(&content.title, true);
                let info1_w = text.measure_label(&content.info_line, false);
                let info2_w = text.measure_label(&content.config_line, false);
                let footer_w = text.measure_label(content.footer, false);
                let mut max_key_w = 0.0f32;
                let mut max_desc_w = 0.0f32;
                for (k, d) in &content.shortcuts {
                    max_key_w = max_key_w.max(text.measure_label(k, true));
                    max_desc_w = max_desc_w.max(text.measure_label(d, false));
                }

                let ov = compute_help_overlay_layout(
                    &content,
                    vw,
                    vh,
                    m.width,
                    m.height,
                    HelpMeasuredWidths {
                        header_max_w: title_w.max(info1_w).max(info2_w).max(footer_w),
                        key_col_w: max_key_w,
                        desc_col_w: max_desc_w,
                    },
                );

                self.instances.push(Instance::rounded(
                    ov.card_x,
                    ov.card_y,
                    ov.card_w,
                    ov.card_h,
                    colors.overlay_bg,
                ));

                let mut overlay_glyphs = Vec::new();
                let title_fg = colors.overlay_title_fg;
                let body_fg = colors.overlay_body_fg;
                let muted_fg = colors.overlay_muted_fg;

                for item in &ov.items {
                    match item {
                        HelpOverlayItem::Divider { x, y, w } => {
                            self.instances.push(Instance::solid(
                                *x,
                                *y,
                                *w,
                                1.0,
                                colors.tab_bar_border,
                            ));
                        }
                        HelpOverlayItem::Text {
                            x,
                            y,
                            text: label,
                            bold,
                            tone,
                        } => {
                            let fg = match tone {
                                HelpTextTone::Title => title_fg,
                                HelpTextTone::Body => body_fg,
                                HelpTextTone::Muted => muted_fg,
                            };
                            text.shape_label(label, (*x, *y), *bold, fg, &mut overlay_glyphs);
                        }
                    }
                }

                let clip_x0 = ov.card_x + 4.0;
                let clip_x1 = ov.card_x + ov.card_w - 4.0;
                let clip_y0 = ov.card_y + 4.0;
                let clip_y1 = ov.card_y + ov.card_h - 4.0;
                for g in &overlay_glyphs {
                    if g.x >= clip_x0
                        && g.x + g.entry.width as f32 <= clip_x1
                        && g.y >= clip_y0
                        && g.y + g.entry.height as f32 <= clip_y1
                    {
                        self.instances.push(Instance::glyph(g));
                    }
                }
            }

            if let Some(tb) = chrome
                .titlebar
                .as_ref()
                .filter(|t| t.decorations.titlebar_h > 0.0)
            {
                self.emit_titlebar(tb, text, colors);
            }

            if text.atlas_generation() == atlas_gen_start || attempt == 1 {
                break;
            }
        }

        // Upload only the newly rasterized horizontal band of the glyph atlas.
        if let Some(band) = text.take_dirty_atlas() {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: band.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                band.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ATLAS_SIZE * 4),
                    rows_per_image: Some(band.height),
                },
                wgpu::Extent3d {
                    width: ATLAS_SIZE,
                    height: band.height,
                    depth_or_array_layers: 1,
                },
            );
        }

        if self.instances.len() > self.instance_cap {
            self.instance_cap = self.instances.len().next_power_of_two();
            self.instance_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("iskra-instances"),
                size: (self.instance_cap * std::mem::size_of::<Instance>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if !self.instances.is_empty() {
            self.queue
                .write_buffer(&self.instance_buf, 0, bytemuck::cast_slice(&self.instances));
        }

        // Over the window the shader's target is everything, chrome included.
        if matches!(chrome.custom_shader, Some((ShaderTarget::Window, _))) {
            shader_split = Some((
                self.instances.len() as u32,
                [
                    0.0,
                    0.0,
                    self.config.width as f32,
                    self.config.height as f32,
                ],
            ));
        }
        let shader_pass = match (chrome.custom_shader, shader_split) {
            (Some((_, globals)), Some((split, target))) => self
                .prepare_custom_pass(globals, target)
                .map(|rect| (split, rect)),
            _ => None,
        };
        // What is on the GPU now can be drawn again while only the shader's clock moves.
        self.last_scene = shader_pass.map(|shader| DrawnScene { clear_bg, shader });

        hitboxes.presented = self.present_scene(clear_bg, shader_pass, t_start);
        hitboxes
    }
}

/// A render pass onto the window that starts by clearing it or by keeping what is there.
fn begin_pass<'e>(
    encoder: &'e mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) -> wgpu::RenderPass<'e> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("iskra-pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        occlusion_query_set: None,
        timestamp_writes: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelpTextTone {
    Title,
    Body,
    Muted,
}

#[derive(Debug, Clone, PartialEq)]
enum HelpOverlayItem {
    Divider {
        x: f32,
        y: f32,
        w: f32,
    },
    Text {
        x: f32,
        y: f32,
        text: String,
        bold: bool,
        tone: HelpTextTone,
    },
}

#[derive(Debug, Clone)]
struct HelpOverlayContent {
    title: String,
    info_line: String,
    config_line: String,
    shortcuts: Vec<(String, &'static str)>,
    footer: &'static str,
}

impl HelpOverlayContent {
    fn build(
        session_name: &str,
        dims: (u16, u16, usize, usize),
        kitty_flags: u8,
        theme_name: &str,
        font_info: &str,
        leader: &str,
    ) -> Self {
        let (cols, rows, tab_n, pane_n) = dims;
        Self {
            title: format!("iskra — session `{session_name}`"),
            info_line: format!(
                "Viewport: {cols}x{rows}  ·  Tabs: {tab_n}  ·  Panes: {pane_n}  ·  Kitty: 0b{kitty_flags:05b}"
            ),
            config_line: format!("Theme: {theme_name}  ·  Font: {font_info}  ·  Leader: {leader}"),
            shortcuts: vec![
                (
                    format!("{leader} % / \""),
                    "Split pane horizontal / vertical (also | -)",
                ),
                (
                    format!("Alt+Arrows / {leader} hjkl"),
                    "Focus pane left / down / up / right",
                ),
                (
                    format!("Ctrl+Arrows / {leader} HJKL"),
                    "Resize focused pane",
                ),
                (
                    format!("{leader} z x f / S ="),
                    "Zoom / close / popup · swap (pick) / equalize",
                ),
                (
                    format!("{leader} c / n p / , / &"),
                    "New / next·prev / rename / close tab",
                ),
                (
                    format!("Alt+1..0 / {leader} 1..0"),
                    "Jump to tab slot (Alt creates if missing)",
                ),
                (
                    format!("{leader} [ ←↓↑→ / {leader} s"),
                    "Copy mode / Flash jump (Ctrl+Shift+Space)",
                ),
                (
                    format!("{leader} / / {leader} u"),
                    "Search (Ctrl+Shift+F) / Hints (Ctrl+Shift+H)",
                ),
                (
                    format!("{leader} b B / {leader} w"),
                    "Sidebar (Ctrl+Shift+B) / Switcher (Ctrl+Shift+S)",
                ),
                (
                    format!("{leader} : / Ctrl+Shift+P"),
                    "Command Palette (actions, themes, layouts)",
                ),
                (
                    format!("{leader} F W / V / X / M"),
                    "Agent: fork (here / worktree) / review / hand off / merge",
                ),
                (
                    format!("{leader} d / {leader} r"),
                    "Detach session / reload config (Ctrl+Shift+R)",
                ),
                (
                    "Ctrl+= - 0 / Ctrl+Shift+↑↓".to_string(),
                    "Font zoom / jump shell prompts",
                ),
            ],
            footer: "Esc / q / ? / Enter / click to close",
        }
    }
}

/// Most rows the session switcher lists at once; the rest scroll with the selection.
const SWITCHER_MAX_ROWS: usize = 14;
/// Vertical gap between two switcher rows.
const SWITCHER_ROW_GAP: f32 = 2.0;

/// Where the session switcher card sits and which of its rows are on screen.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SwitcherLayout {
    card_x: f32,
    card_y: f32,
    card_w: f32,
    card_h: f32,
    row_h: f32,
    /// Index of the first listed row; rows before it are scrolled away.
    first_row: usize,
    /// How many rows are listed from `first_row`; all of them fit above the footer.
    visible_count: usize,
}

impl SwitcherLayout {
    /// Top of the row list: below the title line and the filter box.
    fn rows_top(&self, cell_h: f32) -> f32 {
        self.card_y + switcher_header_h(cell_h)
    }

    /// Bottom edge the row list must stay above: the footer hint with its padding.
    fn rows_bottom(&self, cell_h: f32) -> f32 {
        self.card_y + self.card_h - switcher_footer_h(cell_h)
    }
}

/// Height of the switcher's title line and filter box, down to the first row.
fn switcher_header_h(cell_h: f32) -> f32 {
    12.0 + (cell_h + 6.0) + (cell_h + 12.0)
}

/// Height the footer hint keeps free under the last row.
fn switcher_footer_h(cell_h: f32) -> f32 {
    cell_h + 10.0
}

/// Size the session switcher card for `row_count` rows and choose the rows to list so the one at
/// `selected_idx` is always among them. The card grows by exactly one row pitch per listed row, so
/// the last row never falls behind the footer.
fn compute_switcher_layout(
    row_count: usize,
    selected_idx: usize,
    vw: f32,
    vh: f32,
    cell_h: f32,
) -> SwitcherLayout {
    let row_h = (cell_h + 6.0).round();
    let pitch = row_h + SWITCHER_ROW_GAP;
    let chrome_h = switcher_header_h(cell_h) + switcher_footer_h(cell_h);
    let rows_fit = (((vh - 48.0).max(160.0) - chrome_h) / pitch)
        .floor()
        .max(1.0) as usize;
    let visible_count = row_count.clamp(1, SWITCHER_MAX_ROWS.min(rows_fit));
    let card_w = (vw * 0.56).clamp(380.0, 680.0).min((vw - 24.0).max(240.0));
    let card_h = chrome_h + visible_count as f32 * pitch;
    let selected_idx = selected_idx.min(row_count.saturating_sub(1));
    SwitcherLayout {
        card_x: ((vw - card_w) * 0.5).round(),
        card_y: ((vh - card_h) * 0.28).round().max(16.0),
        card_w,
        card_h,
        row_h,
        first_row: (selected_idx + 1).saturating_sub(visible_count),
        visible_count,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HelpMeasuredWidths {
    header_max_w: f32,
    key_col_w: f32,
    desc_col_w: f32,
}

#[derive(Debug, Clone)]
struct HelpOverlayLayout {
    card_x: f32,
    card_y: f32,
    card_w: f32,
    card_h: f32,
    items: Vec<HelpOverlayItem>,
}

fn compute_help_overlay_layout(
    content: &HelpOverlayContent,
    vw: f32,
    vh: f32,
    cell_w: f32,
    cell_h: f32,
    measured: HelpMeasuredWidths,
) -> HelpOverlayLayout {
    let cell_w = cell_w.max(1.0);
    let cell_h = cell_h.max(1.0);
    let pad_x = (cell_w * 2.5).round().max(16.0);
    let pad_y = (cell_h * 0.75).round().max(12.0);
    let row_step = (cell_h * 1.18).round().max(cell_h + 2.0);
    let title_step = (cell_h * 1.35).round().max(cell_h + 4.0);
    let divider_gap = (cell_h * 0.45).round().max(6.0);
    let col_gap_chars = 3usize;
    let col_gap_px = (cell_w * col_gap_chars as f32).round();

    let header_max_chars = content
        .title
        .chars()
        .count()
        .max(content.info_line.chars().count())
        .max(content.config_line.chars().count())
        .max(content.footer.chars().count());
    let key_col_chars = content
        .shortcuts
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let desc_col_chars = content
        .shortcuts
        .iter()
        .map(|(_, d)| d.chars().count())
        .max()
        .unwrap_or(0);

    let key_col_natural_w = (key_col_chars as f32 * cell_w)
        .max(measured.key_col_w)
        .ceil();
    let desc_col_natural_w = (desc_col_chars as f32 * cell_w)
        .max(measured.desc_col_w)
        .ceil();
    let table_natural_w = key_col_natural_w + col_gap_px + desc_col_natural_w;
    let header_natural_w = (header_max_chars as f32 * cell_w)
        .max(measured.header_max_w)
        .ceil();
    let desired_w = (header_natural_w.max(table_natural_w) + pad_x * 2.0).ceil();

    let header_h = title_step + row_step + row_step + divider_gap * 2.0 + 1.0;
    let shortcuts_h = content.shortcuts.len() as f32 * row_step;
    let footer_h = divider_gap * 2.0 + 1.0 + cell_h;
    let desired_h = (pad_y * 2.0 + header_h + shortcuts_h + footer_h).ceil();

    let margin_x = (vw * 0.04).clamp(8.0, 24.0).min((vw * 0.15).floor());
    let margin_y = (vh * 0.04).clamp(8.0, 24.0).min((vh * 0.15).floor());
    let max_card_w = (vw - margin_x * 2.0).max(1.0);
    let max_card_h = (vh - margin_y * 2.0).max(1.0);

    let card_w = desired_w.min(max_card_w).round();
    let card_h = desired_h.min(max_card_h).round();
    let card_x = ((vw - card_w) * 0.5)
        .round()
        .clamp(0.0, (vw - card_w).max(0.0));
    let card_y = ((vh - card_h) * 0.42)
        .round()
        .clamp(0.0, (vh - card_h).max(0.0));

    let inner_pad_x = pad_x.min((card_w * 0.12).max(6.0));
    let inner_pad_y = pad_y.min((card_h * 0.12).max(6.0));
    let inner_x = card_x + inner_pad_x;
    let inner_w = (card_w - inner_pad_x * 2.0).max(0.0);
    let max_cols = (inner_w / cell_w).floor().max(1.0) as usize;

    let footer_y = (card_y + card_h - inner_pad_y - cell_h).max(card_y + inner_pad_y);
    let footer_div_y = (footer_y - divider_gap - 1.0).round();
    let content_limit_y = footer_div_y - divider_gap * 0.5;

    let mut items = Vec::with_capacity(content.shortcuts.len() * 2 + 6);
    let mut y = card_y + inner_pad_y;

    if y + cell_h <= footer_div_y {
        items.push(HelpOverlayItem::Text {
            x: inner_x,
            y,
            text: cut_to_cells(&content.title, max_cols),
            bold: true,
            tone: HelpTextTone::Title,
        });
        y += title_step;
    }

    if y + cell_h <= content_limit_y {
        items.push(HelpOverlayItem::Text {
            x: inner_x,
            y,
            text: cut_to_cells(&content.info_line, max_cols),
            bold: false,
            tone: HelpTextTone::Body,
        });
        y += row_step;
    }

    if y + cell_h <= content_limit_y {
        items.push(HelpOverlayItem::Text {
            x: inner_x,
            y,
            text: cut_to_cells(&content.config_line, max_cols),
            bold: false,
            tone: HelpTextTone::Muted,
        });
        y += row_step;
    }

    if y + divider_gap * 2.0 + 1.0 <= content_limit_y && inner_w > 0.0 {
        items.push(HelpOverlayItem::Divider {
            x: inner_x,
            y: (y + divider_gap * 0.5).round(),
            w: inner_w,
        });
        y += divider_gap * 1.5 + 1.0;
    }

    for (k, d) in &content.shortcuts {
        if y + cell_h > content_limit_y {
            break;
        }
        if inner_w >= table_natural_w {
            let desc_x = inner_x + key_col_natural_w + col_gap_px;
            let key_cols = ((key_col_natural_w / cell_w).ceil() as usize).max(1);
            let desc_cols =
                (((inner_x + inner_w - desc_x).max(0.0) / cell_w).floor() as usize).max(1);
            items.push(HelpOverlayItem::Text {
                x: inner_x,
                y,
                text: cut_to_cells(k, key_cols),
                bold: true,
                tone: HelpTextTone::Title,
            });
            items.push(HelpOverlayItem::Text {
                x: desc_x,
                y,
                text: cut_to_cells(d, desc_cols),
                bold: false,
                tone: HelpTextTone::Body,
            });
        } else if max_cols >= 28 {
            let key_cols = key_col_chars.min((max_cols * 2) / 5).max(8);
            let gap = 2usize;
            let desc_cols = max_cols.saturating_sub(key_cols + gap);
            items.push(HelpOverlayItem::Text {
                x: inner_x,
                y,
                text: cut_to_cells(k, key_cols),
                bold: true,
                tone: HelpTextTone::Title,
            });
            if desc_cols > 0 {
                items.push(HelpOverlayItem::Text {
                    x: inner_x + (key_cols + gap) as f32 * cell_w,
                    y,
                    text: cut_to_cells(d, desc_cols),
                    bold: false,
                    tone: HelpTextTone::Body,
                });
            }
        } else {
            let combined = format!("{k} — {d}");
            items.push(HelpOverlayItem::Text {
                x: inner_x,
                y,
                text: cut_to_cells(&combined, max_cols),
                bold: false,
                tone: HelpTextTone::Body,
            });
        }
        y += row_step;
    }

    if footer_div_y > card_y + inner_pad_y + cell_h && inner_w > 0.0 {
        items.push(HelpOverlayItem::Divider {
            x: inner_x,
            y: footer_div_y,
            w: inner_w,
        });
    }
    if footer_y + cell_h <= card_y + card_h {
        items.push(HelpOverlayItem::Text {
            x: inner_x,
            y: footer_y,
            text: cut_to_cells(content.footer, max_cols),
            bold: false,
            tone: HelpTextTone::Muted,
        });
    }

    HelpOverlayLayout {
        card_x,
        card_y,
        card_w,
        card_h,
        items,
    }
}

/// Choose the GPU render-pass clear background color:
/// - Single tiled pane: match that pane's `default_bg` so outer padding seamlessly follows OSC 11.
/// - Split tiled panes: keep the configured theme background (`fallback_bg`) so each pane can
///   paint its own isolated `default_bg` backdrop rect without bleeding into sibling panes.
fn resolve_window_clear_bg(
    layout: Option<&LayoutSnapshot>,
    frames: &HashMap<PaneId, Frame>,
    fallback_bg: iskra_vt::Rgb,
) -> iskra_vt::Rgb {
    let Some(layout) = layout else {
        return fallback_bg;
    };
    let mut tiled = layout.panes.iter().filter(|p| !p.floating);
    match (tiled.next(), tiled.next()) {
        (Some(only), None) => frames
            .get(&only.pane)
            .map(|f| f.default_bg)
            .unwrap_or(fallback_bg),
        _ => fallback_bg,
    }
}

/// What the status bar says about a focused pane scrolled into its history: lines above the live
/// screen, out of all the history there is, e.g. `-1,234 / 98,766 L · 1%`. `None` at the bottom.
pub fn scroll_position_label(sb: WireScrollbar) -> Option<String> {
    let history = sb.total.saturating_sub(sb.len);
    let scrolled = sb.total.saturating_sub(sb.offset.saturating_add(sb.len));
    if history == 0 || scrolled == 0 {
        return None;
    }
    let scrolled = scrolled.min(history);
    // Whole percent, but 100% only at the very top and never 0% once scrolled.
    let percent = (scrolled * 100 / history).clamp(1, 100);
    Some(format!(
        "-{} / {} L · {percent}%",
        group_thousands(scrolled),
        group_thousands(history)
    ))
}

/// `1234567` as `1,234,567`.
fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The keys a picked hint's action is chosen with, as one row of cells in its pane.
struct HintMenu {
    row: usize,
    col: usize,
    cols: usize,
    /// Whether the actions are named, or only their keys fit.
    named: bool,
    /// Each action, and the cell of the menu its key is in.
    entries: Vec<(usize, HintAction)>,
}

impl HintMenu {
    /// Under `target`, or above it at the bottom of a pane of `rows` by `cols` cells, and never
    /// past the pane's right edge.
    fn beside(target: &FlashTarget, rows: usize, cols: usize) -> Self {
        let lay_out = |named: bool| {
            let mut at = 1;
            let entries = HintAction::ALL.map(|action| {
                let key = at;
                at += if named { action.label().len() + 4 } else { 2 };
                (key, action)
            });
            (entries, if named { at - 1 } else { at })
        };
        let (entries, width) = lay_out(true);
        let named = width <= cols;
        let (entries, width) = if named {
            (entries, width)
        } else {
            lay_out(false)
        };
        let (first, last) = (usize::from(target.row), usize::from(target.end_row));
        let row = if last + 1 < rows {
            last + 1
        } else {
            first.saturating_sub(1).min(rows.saturating_sub(1))
        };
        Self {
            row,
            col: usize::from(target.label_col).min(cols.saturating_sub(width)),
            cols: width,
            named,
            entries: entries.to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_of_a_picked_hint_stays_in_its_pane_and_off_its_text() {
        let target = |row, end_row, col| FlashTarget {
            pane: PaneId(1),
            row,
            start_col: col,
            end_row,
            end_col: col + 3,
            label_col: col,
            label: "a".to_string(),
            text: "text".to_string(),
            hint_kind: None,
        };
        let under = HintMenu::beside(&target(3, 4, 10), 24, 80);
        assert_eq!((under.row, under.col, under.named), (5, 10, true));
        let above = HintMenu::beside(&target(23, 23, 70), 24, 80);
        assert_eq!((above.row, above.col + above.cols), (22, 80));
        // A narrow pane has room for the keys alone.
        let narrow = HintMenu::beside(&target(0, 0, 10), 24, 20);
        assert!(!narrow.named && narrow.col + narrow.cols <= 20);
        for menu in [under, narrow] {
            assert_eq!(menu.entries.len(), HintAction::ALL.len());
            assert!(menu.entries.iter().all(|(at, _)| *at < menu.cols));
        }
    }

    #[test]
    fn text_under_the_cursor_can_be_read_in_every_theme() {
        for name in iskra_config::theme::BUILTIN_THEME_NAMES {
            let theme = iskra_config::ThemePalette::by_name(name).expect("a preset");
            let rgb = |c: iskra_proto::WireRgb| Rgb::new(c.r, c.g, c.b);
            let (cursor, bg) = (rgb(theme.cursor), rgb(theme.background));
            let ratio = contrast(cursor_text(cursor, bg), cursor);
            assert!(ratio >= 4.5, "{name}: {ratio}");
            // On a cell with the color of the cursor too.
            assert!(
                contrast(cursor_text(cursor, cursor), cursor) >= 4.5,
                "{name}"
            );
        }
    }

    #[test]
    fn a_glyph_wider_than_the_cursor_is_cut_to_it() {
        let entry = AtlasEntry {
            x: 100,
            y: 50,
            width: 12,
            height: 10,
            left: 0,
            top: 0,
            is_color: false,
        };
        let glyph = |x| Instance::glyph_parts(x, 0.0, entry, [0; 4]);
        let cut = glyph(18.0).cut_to(20.0, 28.0).expect("a part of it");
        assert_eq!((cut.rect[0], cut.rect[2]), (20.0, 8.0));
        assert_eq!((cut.uv[0], cut.uv[2]), (102.0, 110.0));
        assert!(glyph(30.0).cut_to(20.0, 28.0).is_none());
    }

    #[test]
    fn scroll_position_label_counts_lines_above_the_live_screen() {
        let sb = |offset| WireScrollbar {
            total: 100_040,
            offset,
            len: 40,
        };
        // At the bottom there is nothing to say.
        assert_eq!(scroll_position_label(sb(100_000)), None);
        assert_eq!(
            scroll_position_label(sb(99_990)).as_deref(),
            Some("-10 / 100,000 L · 1%")
        );
        assert_eq!(
            scroll_position_label(sb(87_660)).as_deref(),
            Some("-12,340 / 100,000 L · 12%")
        );
        // 100% is kept for the very top.
        assert_eq!(
            scroll_position_label(sb(1)).as_deref(),
            Some("-99,999 / 100,000 L · 99%")
        );
        assert_eq!(
            scroll_position_label(sb(0)).as_deref(),
            Some("-100,000 / 100,000 L · 100%")
        );
        // A screen with no history never shows one.
        let no_history = WireScrollbar {
            total: 40,
            offset: 0,
            len: 40,
        };
        assert_eq!(scroll_position_label(no_history), None);
    }

    #[test]
    fn a_cursor_covers_both_cells_of_a_wide_character() {
        let row = ["a", "あ", "", "b"];
        let mut row = row.map(|text| {
            let mut cell = Cell::blank(Rgb::default(), Rgb::default(), false);
            cell.text = iskra_vt::CellText::from_str_slice(text);
            cell
        });
        row[1].set_width(CellWidth::Wide);
        row[2].set_width(CellWidth::SpacerTail);
        assert_eq!(cursor_cells(&row, 0), 0..1);
        assert_eq!(cursor_cells(&row, 1), 1..3);
        assert_eq!(cursor_cells(&row, 2), 1..3, "from its second cell too");
        assert_eq!(cursor_cells(&row, 3), 3..4);
        assert_eq!(cursor_cells(&row[..2], 1), 1..2, "cut off by the pane");

        for (style, width) in [
            (CursorStyle::Underline, 18.0),
            (CursorStyle::BlockHollow, 18.0),
            (CursorStyle::Block, 18.0),
            (CursorStyle::Bar, 2.0),
        ] {
            assert_eq!(cursor_rect(style, (9.0, 20.0), 2)[2], width, "{style:?}");
        }
    }

    #[test]
    fn a_bar_cursor_is_as_wide_for_its_cell_at_any_scale() {
        let width = |cell| cursor_rect(CursorStyle::Bar, cell, 1)[2];
        assert_eq!(width((9.0, 20.0)), 2.0);
        assert_eq!(width((18.0, 40.0)), 4.0);
    }

    #[test]
    fn shader_wgsl_parses_and_validates() {
        use wgpu::naga;
        let module =
            naga::front::wgsl::parse_str(include_str!("shader.wgsl")).expect("WGSL parses");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("WGSL validates");
    }

    #[test]
    fn image_instance_uses_normalized_uv_kind() {
        let inst = Instance::image(
            QuadRect {
                x: 1.0,
                y: 2.0,
                w: 3.0,
                h: 4.0,
            },
            [0.0, 0.25, 1.0, 0.75],
        );
        assert_eq!(inst.kind, KIND_IMAGE);
        assert_eq!(inst.rect, [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(inst.uv, [0.0, 0.25, 1.0, 0.75]);
        assert_eq!(inst.color, [255; 4]);
    }

    /// Bottom edge of the last listed row, as the switcher draws it.
    fn switcher_last_row_bottom(l: &SwitcherLayout, cell_h: f32) -> f32 {
        l.rows_top(cell_h) + l.visible_count as f32 * (l.row_h + SWITCHER_ROW_GAP)
            - SWITCHER_ROW_GAP
    }

    #[test]
    fn switcher_lists_every_row_of_a_short_list_above_its_footer() {
        // 1x, 1.5x and 2x cell heights: the last row used to fall behind the footer below ~34px.
        for cell_h in [17.0, 20.0, 30.0, 40.0] {
            for row_count in 1..=SWITCHER_MAX_ROWS {
                let l = compute_switcher_layout(row_count, 0, 1600.0, 1400.0, cell_h);
                assert_eq!(
                    (l.first_row, l.visible_count),
                    (0, row_count),
                    "{row_count} rows at cell height {cell_h}"
                );
                assert!(
                    switcher_last_row_bottom(&l, cell_h) <= l.rows_bottom(cell_h),
                    "last of {row_count} rows overlaps the footer at cell height {cell_h}"
                );
                assert!(l.card_y >= 0.0 && l.card_y + l.card_h <= 1400.0);
            }
        }
    }

    #[test]
    fn switcher_scrolls_a_long_list_to_keep_the_selection_listed() {
        // Tall window: capped at SWITCHER_MAX_ROWS. Short window: capped by what fits.
        for vh in [1400.0, 420.0] {
            let rows = 40;
            for selected in 0..rows {
                let l = compute_switcher_layout(rows, selected, 1200.0, vh, 20.0);
                assert!(l.visible_count <= SWITCHER_MAX_ROWS);
                assert!(
                    (l.first_row..l.first_row + l.visible_count).contains(&selected),
                    "row {selected} is not listed in a {vh}px window: {l:?}"
                );
                assert!(l.first_row + l.visible_count <= rows);
                assert!(switcher_last_row_bottom(&l, 20.0) <= l.rows_bottom(20.0));
                assert!(l.card_y + l.card_h <= vh);
            }
        }
        let short = compute_switcher_layout(40, 0, 1200.0, 420.0, 20.0);
        assert!(short.visible_count < SWITCHER_MAX_ROWS);
    }

    fn sample_content() -> HelpOverlayContent {
        HelpOverlayContent::build(
            "main",
            (120, 40, 3, 2),
            0b00101,
            "kanagawa",
            "12.0pt JetBrains Mono",
            "Ctrl+b",
        )
    }

    #[test]
    fn help_overlay_fits_all_content_without_overflow_at_1x_and_2x_hidpi() {
        let content = sample_content();

        // Standard 1x viewport (1200x800, 10x20 cell).
        let ov1 = compute_help_overlay_layout(
            &content,
            1200.0,
            800.0,
            10.0,
            20.0,
            HelpMeasuredWidths::default(),
        );
        assert!(
            ov1.card_w > 740.0,
            "card_w should grow to fit content, got {}",
            ov1.card_w
        );
        assert!(ov1.card_x >= 0.0 && ov1.card_x + ov1.card_w <= 1200.0);
        assert!(ov1.card_y >= 0.0 && ov1.card_y + ov1.card_h <= 800.0);
        // No shortcut text should be truncated at 1200x800.
        assert!(
            ov1.items.iter().all(|item| match item {
                HelpOverlayItem::Text { text, .. } => !text.contains('…'),
                HelpOverlayItem::Divider { .. } => true,
            }),
            "no line should truncate on a roomy 1x viewport"
        );
        // Footer dismiss hint is rendered.
        assert!(ov1.items.iter().any(|item| matches!(
            item,
            HelpOverlayItem::Text { text, .. } if text.contains("Esc") && text.contains("close")
        )));

        // HiDPI 2x viewport (2400x1600 physical, 20x40 cell).
        let ov2 = compute_help_overlay_layout(
            &content,
            2400.0,
            1600.0,
            20.0,
            40.0,
            HelpMeasuredWidths::default(),
        );
        assert!(
            ov2.card_w > 1400.0,
            "HiDPI card_w must scale with cell metrics, got {}",
            ov2.card_w
        );
        assert!(ov2.card_x >= 0.0 && ov2.card_x + ov2.card_w <= 2400.0);
        assert!(ov2.card_y >= 0.0 && ov2.card_y + ov2.card_h <= 1600.0);
        assert!(
            ov2.items.iter().all(|item| match item {
                HelpOverlayItem::Text { text, .. } => !text.contains('…'),
                HelpOverlayItem::Divider { .. } => true,
            }),
            "no line should truncate on a roomy 2x HiDPI viewport"
        );
    }

    #[test]
    fn help_overlay_clamps_cleanly_on_tiny_viewport() {
        let content = sample_content();
        let vw = 420.0;
        let vh = 240.0;
        let cell_w = 10.0;
        let cell_h = 20.0;
        let ov = compute_help_overlay_layout(
            &content,
            vw,
            vh,
            cell_w,
            cell_h,
            HelpMeasuredWidths::default(),
        );
        assert!(ov.card_x >= 0.0);
        assert!(ov.card_y >= 0.0);
        assert!(ov.card_x + ov.card_w <= vw);
        assert!(ov.card_y + ov.card_h <= vh);

        // Every laid-out item stays strictly inside the card bounds.
        for item in &ov.items {
            match item {
                HelpOverlayItem::Divider { x, y, w } => {
                    assert!(*x >= ov.card_x);
                    assert!(*x + *w <= ov.card_x + ov.card_w);
                    assert!(*y >= ov.card_y && *y <= ov.card_y + ov.card_h);
                }
                HelpOverlayItem::Text { x, y, text, .. } => {
                    assert!(*x >= ov.card_x);
                    assert!(*y >= ov.card_y);
                    assert!(*y + cell_h <= ov.card_y + ov.card_h + 0.5);
                    let est_right = *x + text.chars().count() as f32 * cell_w;
                    assert!(
                        est_right <= ov.card_x + ov.card_w,
                        "text `{text}` exceeds card right edge ({est_right} > {})",
                        ov.card_x + ov.card_w
                    );
                }
            }
        }
        // Footer dismiss hint stays visible even on tiny viewports.
        assert!(ov.items.iter().any(|item| matches!(
            item,
            HelpOverlayItem::Text { text, .. } if text.contains("Esc")
        )));
    }

    #[test]
    fn window_clear_bg_tracks_single_pane_osc11_and_isolates_splits() {
        let theme_bg = iskra_vt::Rgb::new(0x1f, 0x1f, 0x28);
        let osc11_bg = iskra_vt::Rgb::new(0x00, 0x2b, 0x36);
        let fg = iskra_vt::Rgb::new(0xdc, 0xd7, 0xba);

        let mut frames = HashMap::new();
        frames.insert(PaneId(1), Frame::blank(80, 24, fg, osc11_bg));
        frames.insert(PaneId(2), Frame::blank(80, 24, fg, theme_bg));

        let single_layout = LayoutSnapshot {
            session: iskra_proto::SessionId(1),
            session_name: "main".to_string(),
            session_cwd: None,
            viewport: iskra_proto::WireViewport::for_grid(80, 24, 10, 20),
            tabs: Vec::new(),
            active_tab: TabId(1),
            focused_pane: PaneId(1),
            zoomed: false,
            panes: vec![PanePlacement {
                pane: PaneId(1),
                area: iskra_proto::PxRect {
                    x: 0,
                    y: 0,
                    w: 800,
                    h: 480,
                },
                cols: 80,
                rows: 24,
                focused: true,
                floating: false,
                title: String::new(),
                cwd: None,
                process: None,
                agent: None,
            }],
        };
        // Single tiled pane: outer window clear_bg follows the pane's OSC 11 background.
        assert_eq!(
            resolve_window_clear_bg(Some(&single_layout), &frames, theme_bg),
            osc11_bg
        );

        // Split layout: window clear_bg stays at the theme background so OSC 11 stays isolated per pane.
        let mut split_layout = single_layout;
        split_layout.panes.push(PanePlacement {
            pane: PaneId(2),
            area: iskra_proto::PxRect {
                x: 400,
                y: 0,
                w: 400,
                h: 480,
            },
            cols: 40,
            rows: 24,
            focused: false,
            floating: false,
            title: String::new(),
            cwd: None,
            process: None,
            agent: None,
        });
        assert_eq!(
            resolve_window_clear_bg(Some(&split_layout), &frames, theme_bg),
            theme_bg
        );
    }

    #[test]
    fn yank_highlight_visible_row_span_clamps_to_viewport() {
        let yh = YankHighlight {
            pane: PaneId(1),
            start_row: 10,
            end_row: 25,
        };
        assert_eq!(yh.visible_row_span(0, 0), None);
        assert_eq!(yh.visible_row_span(0, 10), None);
        assert_eq!(yh.visible_row_span(26, 20), None);
        assert_eq!(yh.visible_row_span(5, 30), Some((5, 16)));
        assert_eq!(yh.visible_row_span(15, 20), Some((0, 11)));
        assert_eq!(yh.visible_row_span(15, 5), Some((0, 5)));
    }
}
