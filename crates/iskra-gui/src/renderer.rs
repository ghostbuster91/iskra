//! `wgpu` GPU renderer targeting a raw Wayland `wl_surface` on Linux.

use std::ptr::NonNull;

use bytemuck::{Pod, Zeroable};
use iskra_vt::{CursorStyle, Frame, Rgb, UnderlineStyle};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wgpu::util::DeviceExt;

use crate::text::{ATLAS_SIZE, PositionedGlyph, TextEngine};

const KIND_SOLID: u32 = 0;
const KIND_GLYPH_MASK: u32 = 1;
const KIND_GLYPH_COLOR: u32 = 2;
const KIND_ROUNDED_CARD: u32 = 3;
const KIND_UNDERCURL: u32 = 4;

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

        let caps = surface.get_capabilities(&adapter);
        // Prefer non-sRGB swapchain so RGB terminal theme hex colors match Alacritty/Ghostty directly.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

        // Mailbox gives tear-free lowest-latency presentation on NVIDIA Vulkan; fall back to Fifo.
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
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

        let instance_cap = 4096;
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
            glyphs: Vec::with_capacity(2048),
        }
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
    pub fn render(
        &mut self,
        frame: &Frame,
        text: &mut TextEngine,
        padding: f32,
        focused: bool,
        show_overlay: bool,
        kitty_flags: u8,
        session_name: &str,
    ) {
        self.instances.clear();
        self.glyphs.clear();

        let m = text.metrics();
        let cols = frame.cols as usize;
        let rows = frame.rows as usize;

        // 1. Cell backgrounds and text decorations (underlines, undercurls, strikethrough)
        for r in 0..rows {
            let y = padding + r as f32 * m.height;
            let row_slice = &frame.cells[r * cols..(r + 1) * cols];
            for (c, cell) in row_slice.iter().enumerate() {
                let x = padding + c as f32 * m.width;
                if cell.has_explicit_bg {
                    self.instances.push(Instance::solid(
                        x,
                        y,
                        m.width,
                        m.height,
                        cell.bg.to_f32_rgba(1.0),
                    ));
                }
                match cell.underline {
                    UnderlineStyle::None => {}
                    UnderlineStyle::Curly => {
                        self.instances.push(Instance::undercurl(
                            x,
                            y + m.height - 3.5,
                            m.width,
                            3.0,
                            cell.fg.to_f32_rgba(1.0),
                        ));
                    }
                    UnderlineStyle::Double => {
                        let col = cell.fg.to_f32_rgba(1.0);
                        self.instances.push(Instance::solid(
                            x,
                            y + m.height - 3.0,
                            m.width,
                            1.0,
                            col,
                        ));
                        self.instances.push(Instance::solid(
                            x,
                            y + m.height - 1.0,
                            m.width,
                            1.0,
                            col,
                        ));
                    }
                    _ => {
                        self.instances.push(Instance::solid(
                            x,
                            y + m.height - 2.0,
                            m.width,
                            1.25,
                            cell.fg.to_f32_rgba(1.0),
                        ));
                    }
                }
                if cell.strikethrough {
                    self.instances.push(Instance::solid(
                        x,
                        y + m.height * 0.5,
                        m.width,
                        1.25,
                        cell.fg.to_f32_rgba(0.9),
                    ));
                }
            }

            // Shape this row's text runs (cached per row so unchanged rows cost ~0).
            text.shape_row_cached(r, row_slice, padding, y, &mut self.glyphs);
        }

        // 2. Cursor
        if let Some(cur) = frame.cursor {
            let cx = padding + cur.x as f32 * m.width;
            let cy = padding + cur.y as f32 * m.height;
            let color = cur.color.to_f32_rgba(if focused { 0.85 } else { 0.45 });
            match cur.style {
                CursorStyle::Bar => {
                    self.instances
                        .push(Instance::solid(cx, cy, 2.0, m.height, color));
                }
                CursorStyle::Underline => {
                    self.instances.push(Instance::solid(
                        cx,
                        cy + m.height - 2.5,
                        m.width,
                        2.5,
                        color,
                    ));
                }
                CursorStyle::BlockHollow => {
                    let t = 1.5;
                    self.instances
                        .push(Instance::solid(cx, cy, m.width, t, color));
                    self.instances
                        .push(Instance::solid(cx, cy + m.height - t, m.width, t, color));
                    self.instances
                        .push(Instance::solid(cx, cy, t, m.height, color));
                    self.instances
                        .push(Instance::solid(cx + m.width - t, cy, t, m.height, color));
                }
                CursorStyle::Block => {
                    if focused {
                        self.instances
                            .push(Instance::solid(cx, cy, m.width, m.height, color));
                    } else {
                        let t = 1.5;
                        self.instances
                            .push(Instance::solid(cx, cy, m.width, t, color));
                        self.instances.push(Instance::solid(
                            cx,
                            cy + m.height - t,
                            m.width,
                            t,
                            color,
                        ));
                        self.instances
                            .push(Instance::solid(cx, cy, t, m.height, color));
                        self.instances.push(Instance::solid(
                            cx + m.width - t,
                            cy,
                            t,
                            m.height,
                            color,
                        ));
                    }
                }
            }
        }

        // 3. Terminal glyphs
        for g in &self.glyphs {
            self.instances.push(Instance::glyph(g));
        }

        // 4. Optional native GPU floating overlay card (Ctrl+Shift+O)
        if show_overlay {
            let vw = self.config.width as f32;
            let vh = self.config.height as f32;
            // Dimmed backdrop
            self.instances
                .push(Instance::solid(0.0, 0.0, vw, vh, [0.04, 0.04, 0.06, 0.45]));

            let card_w = (vw * 0.55).clamp(320.0, 560.0);
            let card_h = (m.height * 6.0).max(120.0);
            let card_x = ((vw - card_w) * 0.5).round();
            let card_y = ((vh - card_h) * 0.35).round();

            self.instances.push(Instance::rounded(
                card_x,
                card_y,
                card_w,
                card_h,
                [0.09, 0.09, 0.13, 0.96],
            ));

            let mut overlay_glyphs = Vec::new();
            let title_fg = Rgb::new(0x7e, 0x9c, 0xd8).to_f32_rgba(1.0);
            let body_fg = Rgb::new(0xdc, 0xd7, 0xba).to_f32_rgba(1.0);
            let muted_fg = Rgb::new(0x93, 0x8a, 0xa9).to_f32_rgba(1.0);
            let title_text = format!("iskra — session `{session_name}` (iskra-server)");
            text.shape_label(
                &title_text,
                (card_x + 20.0, card_y + m.height * 0.7),
                true,
                title_fg,
                &mut overlay_glyphs,
            );
            let info = format!(
                "Grid: {}x{}  Cell: {}x{}px  Kitty flags: 0b{:05b}",
                frame.cols, frame.rows, m.width as u32, m.height as u32, kitty_flags
            );
            text.shape_label(
                &info,
                (card_x + 20.0, card_y + m.height * 2.2),
                false,
                body_fg,
                &mut overlay_glyphs,
            );
            text.shape_label(
                "Ctrl+Shift+D detach  |  Ctrl+Shift+V paste  |  Ctrl+Shift+O overlay",
                (card_x + 20.0, card_y + m.height * 3.4),
                false,
                body_fg,
                &mut overlay_glyphs,
            );
            text.shape_label(
                "Single-parse IPC active — closing GUI keeps session alive",
                (card_x + 20.0, card_y + m.height * 4.7),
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

        // Grow instance buffer if needed.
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

        let output = match self.surface.get_current_texture() {
            Ok(tex) => tex,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            Err(wgpu::SurfaceError::Timeout | wgpu::SurfaceError::OutOfMemory) => return,
            Err(wgpu::SurfaceError::Other) => return,
        };

        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let bg = frame.default_bg;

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
                            r: bg.r as f64 / 255.0,
                            g: bg.g as f64 / 255.0,
                            b: bg.b as f64 / 255.0,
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
        output.present();
    }
}
