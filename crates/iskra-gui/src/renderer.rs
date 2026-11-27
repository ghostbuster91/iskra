//! `wgpu` multi-pane GPU renderer targeting a raw Wayland `wl_surface` on Linux.
//!
//! Renders tiled split trees with crisp 1.5–2px borders, a native bottom tab strip,
//! floating PTY popup frames, and optional diagnostic overlays in a single instanced pass.

use std::collections::{HashMap, HashSet};
use std::ptr::NonNull;
use std::time::Instant;

use bytemuck::{Pod, Zeroable};
use iskra_config::ChromeColors;
use iskra_proto::{LayoutSnapshot, PaneId, PanePlacement, TabId, WireProgressState};
use iskra_vt::{CursorStyle, Frame, UnderlineStyle};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wgpu::util::DeviceExt;

use crate::selection::Selection;
use crate::text::{ATLAS_SIZE, PositionedGlyph, TextEngine};

const KIND_SOLID: u32 = 0;
const KIND_GLYPH_MASK: u32 = 1;
const KIND_GLYPH_COLOR: u32 = 2;
const KIND_ROUNDED_CARD: u32 = 3;
const KIND_UNDERCURL: u32 = 4;

/// Height in physical pixels reserved for the native bottom tab strip.
pub fn tab_bar_height(cell_height: f32) -> f32 {
    (cell_height + 10.0).round()
}

/// Clickable tab pill hitbox in physical surface pixels.
#[derive(Debug, Clone, Copy)]
pub struct TabHitbox {
    pub index: usize,
    pub x0: f32,
    pub x1: f32,
    pub y0: f32,
    pub y1: f32,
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
    pub selection: Option<Selection>,
    pub rename_prompt: Option<&'a str>,
    pub attention_tabs: &'a HashSet<TabId>,
    pub progress: Option<(WireProgressState, Option<u8>)>,
    pub hovered_link: Option<(PaneId, u16, u16, &'a str)>,
    pub toast: Option<(&'a str, &'a str)>,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    viewport: [f32; 2],
    atlas_size: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Instance {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
    kind: u32,
    _pad: [u32; 3],
}

impl Instance {
    fn solid(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Self {
        Self {
            rect: [x, y, w, h],
            uv: [0.0; 4],
            color,
            kind: KIND_SOLID,
            _pad: [0; 3],
        }
    }

    fn rounded(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Self {
        Self {
            rect: [x, y, w, h],
            uv: [0.0; 4],
            color,
            kind: KIND_ROUNDED_CARD,
            _pad: [0; 3],
        }
    }

    fn undercurl(x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) -> Self {
        Self {
            rect: [x, y, w, h],
            uv: [0.0; 4],
            color,
            kind: KIND_UNDERCURL,
            _pad: [0; 3],
        }
    }

    fn glyph(g: &PositionedGlyph) -> Self {
        Self {
            rect: [g.x, g.y, g.entry.width as f32, g.entry.height as f32],
            uv: [
                g.entry.x as f32,
                g.entry.y as f32,
                (g.entry.x + g.entry.width) as f32,
                (g.entry.y + g.entry.height) as f32,
            ],
            color: g.color,
            kind: if g.entry.is_color {
                KIND_GLYPH_COLOR
            } else {
                KIND_GLYPH_MASK
            },
            _pad: [0; 3],
        }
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

pub struct GpuRenderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    uniform_buf: wgpu::Buffer,
    atlas_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    instance_buf: wgpu::Buffer,
    instance_cap: usize,
    instances: Vec<Instance>,
    glyphs: Vec<PositionedGlyph>,
    backend_summary: String,
    last_timings: RenderTimings,
}

impl GpuRenderer {
    /// # Safety
    /// `display_ptr` and `surface_ptr` must remain valid until `GpuRenderer` is dropped.
    pub unsafe fn new(
        display_ptr: *mut std::ffi::c_void,
        surface_ptr: *mut std::ffi::c_void,
        width: u32,
        height: u32,
    ) -> Self {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN | wgpu::Backends::GL,
            ..Default::default()
        });

        let raw_display_handle = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
            NonNull::new(display_ptr).expect("non-null wl_display"),
        ));
        let raw_window_handle = RawWindowHandle::Wayland(WaylandWindowHandle::new(
            NonNull::new(surface_ptr).expect("non-null wl_surface"),
        ));

        let surface = unsafe {
            instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                    raw_display_handle,
                    raw_window_handle,
                })
                .expect("create wgpu surface")
        };

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .expect("find compatible GPU adapter");

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("iskra-device"),
            ..Default::default()
        }))
        .expect("create wgpu device");

        let adapter_info = adapter.get_info();
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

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
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("iskra-uniforms"),
            contents: bytemuck::bytes_of(&Uniforms {
                viewport: [config.width as f32, config.height as f32],
                atlas_size: [ATLAS_SIZE as f32, ATLAS_SIZE as f32],
            }),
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
                    visibility: wgpu::ShaderStages::VERTEX,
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
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 48,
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
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let instance_cap = 8192;
        let instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("iskra-instances"),
            size: (instance_cap * std::mem::size_of::<Instance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            uniform_buf,
            atlas_tex,
            bind_group,
            instance_buf,
            instance_cap,
            instances: Vec::with_capacity(instance_cap),
            glyphs: Vec::with_capacity(4096),
            backend_summary,
            last_timings: RenderTimings::default(),
        }
    }

    pub fn backend_summary(&self) -> &str {
        &self.backend_summary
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
        self.surface.configure(&self.device, &self.config);
        self.queue.write_buffer(
            &self.uniform_buf,
            0,
            bytemuck::bytes_of(&Uniforms {
                viewport: [width as f32, height as f32],
                atlas_size: [ATLAS_SIZE as f32, ATLAS_SIZE as f32],
            }),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_pane_contents(
        instances: &mut Vec<Instance>,
        glyphs: &mut Vec<PositionedGlyph>,
        pane_id: PaneId,
        frame: &Frame,
        text: &mut TextEngine,
        origin: (f32, f32),
        pane_focused: bool,
        selection: Option<Selection>,
        hovered_link: Option<(PaneId, u16, u16, &str)>,
        colors: &ChromeColors,
    ) {
        let (origin_x, origin_y) = origin;
        let m = text.metrics();
        let cols = frame.cols as usize;
        let rows = frame.rows as usize;
        let glyph_start = glyphs.len();
        let pane_sel = selection.filter(|s| s.pane == pane_id);
        let link_row_hover = hovered_link
            .filter(|(pid, _, _, _)| *pid == pane_id)
            .map(|(_, r, c, _)| (r as usize, c as usize));

        for r in 0..rows {
            let y = origin_y + r as f32 * m.height;
            let row_slice = &frame.cells[r * cols..(r + 1) * cols];
            if frame.row_has_decor(r) {
                // Merge adjacent cells sharing the same explicit background into one solid quad
                // so full-screen TUIs emit ~10x fewer background instances.
                let mut bg_run: Option<(usize, usize, iskra_vt::Rgb)> = None;
                for (c, cell) in row_slice.iter().enumerate() {
                    if cell.has_explicit_bg {
                        match bg_run {
                            Some((start, end, col)) if col == cell.bg && end == c => {
                                bg_run = Some((start, c + 1, col));
                            }
                            Some((start, end, col)) => {
                                instances.push(Instance::solid(
                                    origin_x + start as f32 * m.width,
                                    y,
                                    (end - start) as f32 * m.width,
                                    m.height,
                                    col.to_f32_rgba(1.0),
                                ));
                                bg_run = Some((c, c + 1, cell.bg));
                            }
                            None => {
                                bg_run = Some((c, c + 1, cell.bg));
                            }
                        }
                    } else if let Some((start, end, col)) = bg_run.take() {
                        instances.push(Instance::solid(
                            origin_x + start as f32 * m.width,
                            y,
                            (end - start) as f32 * m.width,
                            m.height,
                            col.to_f32_rgba(1.0),
                        ));
                    }

                    let x = origin_x + c as f32 * m.width;
                    match cell.underline {
                        UnderlineStyle::None => {
                            if cell.has_hyperlink {
                                let is_hovered = link_row_hover == Some((r, c));
                                let (thick, col) = if is_hovered {
                                    (1.75, colors.link_fg)
                                } else {
                                    (1.0, cell.fg.to_f32_rgba(0.4))
                                };
                                instances.push(Instance::solid(
                                    x,
                                    y + m.height - 2.0,
                                    m.width,
                                    thick,
                                    col,
                                ));
                            }
                        }
                        UnderlineStyle::Curly => {
                            instances.push(Instance::undercurl(
                                x,
                                y + m.height - 3.5,
                                m.width,
                                3.0,
                                cell.fg.to_f32_rgba(1.0),
                            ));
                        }
                        UnderlineStyle::Double => {
                            let col = cell.fg.to_f32_rgba(1.0);
                            instances.push(Instance::solid(
                                x,
                                y + m.height - 3.0,
                                m.width,
                                1.0,
                                col,
                            ));
                            instances.push(Instance::solid(
                                x,
                                y + m.height - 1.0,
                                m.width,
                                1.0,
                                col,
                            ));
                        }
                        _ => {
                            instances.push(Instance::solid(
                                x,
                                y + m.height - 2.0,
                                m.width,
                                1.25,
                                cell.fg.to_f32_rgba(1.0),
                            ));
                        }
                    }
                    if cell.strikethrough {
                        instances.push(Instance::solid(
                            x,
                            y + m.height * 0.5,
                            m.width,
                            1.25,
                            cell.fg.to_f32_rgba(0.9),
                        ));
                    }
                }
                if let Some((start, end, col)) = bg_run {
                    instances.push(Instance::solid(
                        origin_x + start as f32 * m.width,
                        y,
                        (end - start) as f32 * m.width,
                        m.height,
                        col.to_f32_rgba(1.0),
                    ));
                }
            }

            if let Some(sel) = pane_sel
                && let Some((c0, c1)) = sel.row_span(frame, r as u16)
            {
                let sx = origin_x + c0 as f32 * m.width;
                let sw = (c1 - c0 + 1) as f32 * m.width;
                instances.push(Instance::solid(sx, y, sw, m.height, colors.selection_bg));
            }

            text.shape_row_with_hash(
                pane_id.0,
                r,
                row_slice,
                frame.row_hash(r),
                origin_x,
                y,
                glyphs,
            );
        }

        if let Some(cur) = frame.cursor {
            let cx = origin_x + cur.x as f32 * m.width;
            let cy = origin_y + cur.y as f32 * m.height;
            let color = cur.color.to_f32_rgba(if pane_focused { 0.85 } else { 0.4 });
            match cur.style {
                CursorStyle::Bar => {
                    instances.push(Instance::solid(cx, cy, 2.0, m.height, color));
                }
                CursorStyle::Underline => {
                    instances.push(Instance::solid(
                        cx,
                        cy + m.height - 2.5,
                        m.width,
                        2.5,
                        color,
                    ));
                }
                CursorStyle::Block if pane_focused => {
                    instances.push(Instance::solid(cx, cy, m.width, m.height, color));
                }
                CursorStyle::Block | CursorStyle::BlockHollow => {
                    let t = 1.5;
                    instances.push(Instance::solid(cx, cy, m.width, t, color));
                    instances.push(Instance::solid(cx, cy + m.height - t, m.width, t, color));
                    instances.push(Instance::solid(cx, cy, t, m.height, color));
                    instances.push(Instance::solid(cx + m.width - t, cy, t, m.height, color));
                }
            }
        }

        for g in &glyphs[glyph_start..] {
            instances.push(Instance::glyph(g));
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

    /// Render the entire multi-pane scene: tiled panes + borders, bottom tab strip,
    /// floating PTY popup (if open), and optional diagnostic overlay.
    /// Returns clickable tab hitboxes for the bottom tab bar.
    pub fn render_scene(
        &mut self,
        layout: Option<&LayoutSnapshot>,
        frames: &HashMap<PaneId, Frame>,
        fallback_frame: &Frame,
        text: &mut TextEngine,
        chrome: &SceneChrome<'_>,
    ) -> Vec<TabHitbox> {
        let t_start = Instant::now();
        let padding = chrome.padding;
        let window_focused = chrome.window_focused;
        let show_overlay = chrome.show_overlay;
        let leader_active = chrome.leader_active;
        let kitty_flags = chrome.kitty_flags;
        let session_name = chrome.session_name;
        let colors = chrome.chrome_colors;

        self.instances.clear();
        self.glyphs.clear();
        let mut tab_hitboxes = Vec::new();

        let m = text.metrics();
        let vw = self.config.width as f32;
        let vh = self.config.height as f32;
        let bar_h = tab_bar_height(m.height);
        let clear_bg = layout
            .and_then(|l| frames.get(&l.focused_pane))
            .map(|f| f.default_bg)
            .unwrap_or(fallback_frame.default_bg);

        if let Some(layout) = layout {
            let tiled: Vec<&PanePlacement> = layout.panes.iter().filter(|p| !p.floating).collect();
            let floating: Option<&PanePlacement> = layout.panes.iter().find(|p| p.floating);
            let multi_tiled = tiled.len() > 1;

            // 1. Render all tiled panes.
            for p in &tiled {
                let ox = padding + p.rect.x as f32 * m.width;
                let oy = padding + p.rect.y as f32 * m.height;
                let pw = p.rect.cols as f32 * m.width;
                let ph = p.rect.rows as f32 * m.height;

                if let Some(frame) = frames.get(&p.pane) {
                    Self::emit_pane_contents(
                        &mut self.instances,
                        &mut self.glyphs,
                        p.pane,
                        frame,
                        text,
                        (ox, oy),
                        window_focused && p.focused,
                        chrome.selection,
                        chrome.hovered_link,
                        colors,
                    );
                }

                // Subtle dim veil on inactive tiled panes when split.
                if multi_tiled && !p.focused && colors.inactive_dim[3] > 0.001 {
                    self.instances
                        .push(Instance::solid(ox, oy, pw, ph, colors.inactive_dim));
                }
            }

            // 2. Crisp 1.5px split borders (inactive first, active pane on top).
            if multi_tiled {
                let inactive_border = colors.inactive_border;
                let active_border = if window_focused {
                    colors.active_border
                } else {
                    colors.unfocused_border
                };
                for p in tiled.iter().filter(|p| !p.focused) {
                    let ox = padding + p.rect.x as f32 * m.width;
                    let oy = padding + p.rect.y as f32 * m.height;
                    let pw = p.rect.cols as f32 * m.width;
                    let ph = p.rect.rows as f32 * m.height;
                    Self::emit_border(&mut self.instances, ox, oy, pw, ph, 1.0, inactive_border);
                }
                for p in tiled.iter().filter(|p| p.focused) {
                    let ox = padding + p.rect.x as f32 * m.width;
                    let oy = padding + p.rect.y as f32 * m.height;
                    let pw = p.rect.cols as f32 * m.width;
                    let ph = p.rect.rows as f32 * m.height;
                    Self::emit_border(&mut self.instances, ox, oy, pw, ph, 2.0, active_border);
                }
            }

            // 3. Native GPU bottom tab bar.
            let bar_y = (vh - bar_h).max(0.0);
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

                // Tab pills
                for t in &layout.tabs {
                    let is_default_name = t.name == t.index.to_string();
                    let has_attention = !t.active && chrome.attention_tabs.contains(&t.id);
                    let attn_mark = if has_attention { " •" } else { "" };
                    let suffix = match (t.pane_count > 1, t.zoomed) {
                        (true, true) => format!(" [{}Z]", t.pane_count),
                        (true, false) => format!(" [{}]", t.pane_count),
                        (false, _) => String::new(),
                    };
                    let label = if is_default_name {
                        format!(" {}{suffix}{attn_mark} ", t.index)
                    } else {
                        format!(" {}:{}{suffix}{attn_mark} ", t.index, t.name)
                    };
                    let pill_w = (label.chars().count() as f32 * m.width).max(m.width * 3.0);
                    let (pill_bg, pill_fg) = if t.active {
                        (colors.tab_active_bg, colors.tab_active_fg)
                    } else if has_attention {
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
                    text.shape_label(
                        &label,
                        (cursor_x, text_y),
                        t.active,
                        pill_fg,
                        &mut bar_glyphs,
                    );
                    tab_hitboxes.push(TabHitbox {
                        index: t.index,
                        x0: cursor_x,
                        x1: cursor_x + pill_w,
                        y0: bar_y,
                        y1: vh,
                    });
                    cursor_x += pill_w + 6.0;
                }

                // Right-side status hints
                let mut tags = Vec::new();
                if floating.is_some() {
                    tags.push("POPUP");
                }
                if layout.zoomed {
                    tags.push("ZOOM");
                }
                let prefix = if tags.is_empty() {
                    String::new()
                } else {
                    format!("{}  ", tags.join(" "))
                };
                let status = if let Some((_, _, _, uri)) = chrome.hovered_link {
                    let max_chars = 64usize;
                    let truncated: String = if uri.chars().count() > max_chars {
                        format!("{}…", uri.chars().take(max_chars - 1).collect::<String>())
                    } else {
                        uri.to_string()
                    };
                    format!("Ctrl+click: {truncated}")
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
                let ox = padding + pop.rect.x as f32 * m.width;
                let oy = padding + pop.rect.y as f32 * m.height;
                let pw = pop.rect.cols as f32 * m.width;
                let ph = pop.rect.rows as f32 * m.height;
                let frame_pad = 10.0;

                // Dimmed backdrop
                self.instances
                    .push(Instance::solid(0.0, 0.0, vw, vh, colors.popup_backdrop));
                // Rounded GPU popup container
                self.instances.push(Instance::rounded(
                    (ox - frame_pad).max(0.0),
                    (oy - frame_pad).max(0.0),
                    pw + frame_pad * 2.0,
                    ph + frame_pad * 2.0,
                    [
                        clear_bg.r as f32 / 255.0,
                        clear_bg.g as f32 / 255.0,
                        clear_bg.b as f32 / 255.0,
                        0.98,
                    ],
                ));
                if let Some(frame) = frames.get(&pop.pane) {
                    Self::emit_pane_contents(
                        &mut self.instances,
                        &mut self.glyphs,
                        pop.pane,
                        frame,
                        text,
                        (ox, oy),
                        window_focused,
                        chrome.selection,
                        chrome.hovered_link,
                        colors,
                    );
                }
            }
        } else {
            Self::emit_pane_contents(
                &mut self.instances,
                &mut self.glyphs,
                PaneId(0),
                fallback_frame,
                text,
                (padding, padding),
                window_focused,
                chrome.selection,
                chrome.hovered_link,
                colors,
            );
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
            let toast_w = (text_cols as f32 * m.width + 28.0).clamp(200.0, (vw * 0.45).max(200.0));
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
                self.instances.push(Instance::glyph(g));
            }
        }

        // 5. Optional diagnostic overlay card (`Ctrl+Shift+O`).
        if show_overlay {
            self.instances
                .push(Instance::solid(0.0, 0.0, vw, vh, colors.overlay_backdrop));

            let card_w = (vw * 0.65).clamp(420.0, 680.0);
            let card_h = (m.height * 8.4).max(175.0);
            let card_x = ((vw - card_w) * 0.5).round();
            let card_y = ((vh - card_h) * 0.35).round();

            self.instances.push(Instance::rounded(
                card_x,
                card_y,
                card_w,
                card_h,
                colors.overlay_bg,
            ));

            let mut overlay_glyphs = Vec::new();
            let title_fg = colors.overlay_title_fg;
            let body_fg = colors.overlay_body_fg;
            let muted_fg = colors.overlay_muted_fg;

            let (cols, rows, tab_n, pane_n) = match layout {
                Some(l) => (l.total_cols, l.total_rows, l.tabs.len(), l.panes.len()),
                None => (fallback_frame.cols, fallback_frame.rows, 1, 1),
            };
            let title_text = format!("iskra — session `{session_name}` (multi-pane GPU)");
            text.shape_label(
                &title_text,
                (card_x + 20.0, card_y + m.height * 0.6),
                true,
                title_fg,
                &mut overlay_glyphs,
            );
            let info = format!(
                "Viewport: {cols}x{rows}  Tabs: {tab_n}  Panes: {pane_n}  Kitty: 0b{kitty_flags:05b}"
            );
            text.shape_label(
                &info,
                (card_x + 20.0, card_y + m.height * 1.9),
                false,
                body_fg,
                &mut overlay_glyphs,
            );
            let cfg_info = format!(
                "Theme: {}  |  Font: {}  |  Leader: {}",
                chrome.theme_name, chrome.font_info, chrome.leader_label
            );
            text.shape_label(
                &cfg_info,
                (card_x + 20.0, card_y + m.height * 3.1),
                false,
                body_fg,
                &mut overlay_glyphs,
            );
            let line1 = format!(
                "{} % / \" : split  |  z : zoom  |  , : rename  |  r : reload  |  Alt+1..0",
                chrome.leader_label
            );
            text.shape_label(
                &line1,
                (card_x + 20.0, card_y + m.height * 4.3),
                false,
                body_fg,
                &mut overlay_glyphs,
            );
            let line2 = format!(
                "Alt+Arrows ({} hjkl) : focus  |  {} Ctrl+Arrows/HJKL : resize",
                chrome.leader_label, chrome.leader_label
            );
            text.shape_label(
                &line2,
                (card_x + 20.0, card_y + m.height * 5.5),
                false,
                body_fg,
                &mut overlay_glyphs,
            );
            text.shape_label(
                "Ctrl+=/-/0 : font zoom  |  Ctrl+Shift+R : reload  |  Ctrl+Shift+C/V : copy/paste",
                (card_x + 20.0, card_y + m.height * 6.7),
                false,
                muted_fg,
                &mut overlay_glyphs,
            );
            for g in &overlay_glyphs {
                self.instances.push(Instance::glyph(g));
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

        let t_scene_done = Instant::now();
        let output = match self.surface.get_current_texture() {
            Ok(tex) => tex,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return tab_hitboxes;
            }
            Err(
                wgpu::SurfaceError::Timeout
                | wgpu::SurfaceError::OutOfMemory
                | wgpu::SurfaceError::Other,
            ) => return tab_hitboxes,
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
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("iskra-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: clear_bg.r as f64 / 255.0,
                            g: clear_bg.g as f64 / 255.0,
                            b: clear_bg.b as f64 / 255.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            if !self.instances.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instance_buf.slice(..));
                pass.draw(0..6, 0..self.instances.len() as u32);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        let t_submitted = Instant::now();
        output.present();
        let t_presented = Instant::now();
        self.last_timings = RenderTimings {
            scene_ms: t_scene_done.duration_since(t_start).as_secs_f64() * 1000.0,
            acquire_ms: t_acquired.duration_since(t_scene_done).as_secs_f64() * 1000.0,
            submit_ms: t_submitted.duration_since(t_acquired).as_secs_f64() * 1000.0,
            present_ms: t_presented.duration_since(t_submitted).as_secs_f64() * 1000.0,
            instances: self.instances.len(),
        };
        tab_hitboxes
    }
}
