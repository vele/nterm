//! nterm's GPU renderer: wgpu, one instanced pipeline, a glyph atlas.

mod atlas;
mod intro;
pub mod palette;
mod view;

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use bytemuck::{Pod, Zeroable};
use nterm_config::Config;
use winit::window::Window;

pub use atlas::{ATLAS_SIZE, CellMetrics};
pub use palette::{Palette, Rgba};
pub use intro::INTRO_SECONDS;
pub use view::{AgentSessionView, AgentsView, CLAUDE_COLOR, ClaudeMark, CommandItem, CommandsView, ContextMenuView, CursorView, Hit, HeaderView, HintView, HistoryRow, Layout, MenuView, PaneView, Rect, ScrollbarView, SearchView, Segment, StatusView, SideHit, SideItem, SidePanelView, TabView, ThemeBuilderRects, ThemeBuilderView, ThemeCard, TitleBarRects, TooltipView, Ui, cells, fit_cells, shorten};

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct Instance {
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub uv: [f32; 4],
    pub color: [f32; 4],
    pub mode: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Globals {
    screen: [f32; 2],
    atlas: [f32; 2],
}

/// The window's next frame, from [`Renderer::next_frame`].
pub struct Frame(wgpu::SurfaceTexture);

/// What to draw in it.
pub struct Drawn(wgpu::CommandBuffer);

pub struct Renderer {
    /// The window's surface; `None` for offscreen rendering (screenshots, tests).
    surface: Option<(wgpu::Surface<'static>, wgpu::SurfaceConfiguration)>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    globals: wgpu::Buffer,
    atlas: wgpu::Texture,
    instances: wgpu::Buffer,
    instance_capacity: usize,
    glyphs: atlas::GlyphCache,
    palette: Palette,
    scale: f32,
    font_size: f32,
    /// `font.size` from the config, which `font_size` is zoomed from.
    configured_font_size: f32,
    line_height: f32,
    padding: f32,
    status_bar: bool,
    /// Width of the docked side panel in cells; 0 when it's closed.
    side_cols: usize,
    scratch: Vec<Instance>,
}

impl Renderer {
    pub async fn new(window: Arc<Window>, config: &Config) -> Result<Self> {
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        let desc = wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone()));
        let instance = wgpu::Instance::new(prefer_dx12(desc));
        let surface = instance.create_surface(window.clone()).context("creating surface")?;
        Self::init(instance, Some(surface), size.width.max(1), size.height.max(1), scale, config).await
    }

    /// A renderer with no window, drawing into a texture that [`Renderer::render_to_rgba`] reads back.
    pub async fn headless(width: u32, height: u32, scale: f32, config: &Config) -> Result<Self> {
        let instance = wgpu::Instance::new(prefer_dx12(wgpu::InstanceDescriptor::new_without_display_handle_from_env()));
        Self::init(instance, None, width, height, scale, config).await
    }

    async fn init(
        instance: wgpu::Instance,
        surface: Option<wgpu::Surface<'static>>,
        width: u32,
        height: u32,
        scale: f32,
        config: &Config,
    ) -> Result<Self> {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: false,
                compatible_surface: surface.as_ref(),
                apply_limit_buckets: false,
            })
            .await
            .context("no GPU adapter")?;
        log::info!("GPU: {:?}", adapter.get_info());

        let (device, queue) = adapter
            .request_device(&device_descriptor(adapter.limits()))
            .await
            .context("creating GPU device")?;
        device.set_device_lost_callback(|reason, msg| log::error!("GPU device lost ({reason:?}): {msg}"));
        device.on_uncaptured_error(std::sync::Arc::new(|e| log::error!("GPU error: {e}")));

        // Terminal colors are sRGB values; blend them as-is like other terminals do.
        let (surface, format) = match surface {
            Some(surface) => {
                let mut surface_config = surface
                    .get_default_config(&adapter, width, height)
                    .ok_or_else(|| anyhow!("surface not supported by adapter"))?;
                let caps = surface.get_capabilities(&adapter);
                if let Some(fmt) = caps.formats.iter().find(|f| !f.has_srgb_suffix()) {
                    surface_config.format = *fmt;
                }
                surface_config.present_mode = wgpu::PresentMode::AutoVsync;
                // Opaque: when the window loses focus Windows composites it instead of
                // showing it directly, and then a non-opaque swapchain can come out black.
                if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
                    surface_config.alpha_mode = wgpu::CompositeAlphaMode::Opaque;
                }
                surface_config.desired_maximum_frame_latency = 2;
                log::info!("surface: {:?} {:?} {:?}", surface_config.format, surface_config.present_mode, surface_config.alpha_mode);
                surface.configure(&device, &surface_config);
                let format = surface_config.format;
                (Some((surface, surface_config)), format)
            }
            None => (None, wgpu::TextureFormat::Rgba8Unorm),
        };

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nterm shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph atlas"),
            size: wgpu::Extent3d { width: ATLAS_SIZE, height: ATLAS_SIZE, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let atlas_view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("atlas sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nterm bind layout"),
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
            label: Some("nterm bind group"),
            layout: &bind_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: globals.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&atlas_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&sampler) },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nterm pipeline layout"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });

        const ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x4, 3 => Float32x4, 4 => Float32
        ];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nterm pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &ATTRS,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let instance_capacity = 16 * 1024;
        let instances = Self::make_instance_buffer(&device, instance_capacity);

        let font_size = config.font.size;
        let line_height = config.font.line_height;
        let glyphs = atlas::GlyphCache::new(&config.font.family, font_px(font_size, scale), line_height);

        Ok(Self {
            surface,
            device,
            queue,
            format,
            width,
            height,
            pipeline,
            bind_group,
            globals,
            atlas,
            instances,
            instance_capacity,
            glyphs,
            palette: Palette::from_theme(&config.theme.resolve()),
            scale,
            font_size,
            configured_font_size: font_size,
            line_height,
            padding: config.window.padding,
            status_bar: config.status_bar.enabled,
            side_cols: 0,
            scratch: Vec::new(),
        })
    }

    fn make_instance_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instances"),
            size: (capacity * std::mem::size_of::<Instance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.width = width;
        self.height = height;
        if let Some((surface, config)) = &mut self.surface {
            config.width = width;
            config.height = height;
            surface.configure(&self.device, config);
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
        self.glyphs.set_size(font_px(self.font_size, scale), self.line_height);
    }

    /// Change the font size by `delta` points (0 resets to the configured size).
    pub fn zoom(&mut self, delta: f32, configured: f32) {
        self.font_size = if delta == 0.0 { configured } else { (self.font_size + delta).clamp(6.0, 48.0) };
        self.glyphs.set_size(font_px(self.font_size, self.scale), self.line_height);
    }

    /// Draw with these colors (a theme preview) until the next config change.
    /// Open the side panel `cols` cells wide, or close it with 0.
    pub fn set_side_panel(&mut self, cols: usize) {
        self.side_cols = cols;
    }

    pub fn set_theme(&mut self, theme: &nterm_config::Theme) {
        self.palette = Palette::from_theme(theme);
    }

    pub fn apply_config(&mut self, config: &Config) {
        self.palette = Palette::from_theme(&config.theme.resolve());
        self.padding = config.window.padding;
        self.status_bar = config.status_bar.enabled;
        // Keep a Ctrl+= zoom across config reloads unless the size itself changed.
        if self.configured_font_size != config.font.size {
            self.font_size = config.font.size;
            self.configured_font_size = config.font.size;
        }
        self.line_height = config.font.line_height;
        self.glyphs.set_families(&config.font.family);
        self.glyphs.set_size(font_px(self.font_size, self.scale), self.line_height);
    }

    pub fn palette(&self) -> &Palette {
        &self.palette
    }

    pub fn layout(&self) -> Layout {
        Layout::new(
            self.width as f32,
            self.height as f32,
            &self.glyphs.metrics,
            (self.padding * self.scale).round(),
            self.status_bar,
            self.scale,
            self.side_cols,
        )
    }

    /// Rebuild the swapchain, e.g. when the window gains or loses focus.
    pub fn reconfigure(&mut self) {
        if let Some((surface, config)) = &self.surface {
            surface.configure(&self.device, config);
        }
    }

    /// Wait until the window takes another frame, which can be a second while the display
    /// is off. Don't hold a terminal's lock meanwhile: the thread that reads its output
    /// doesn't sleep until it gets that, it keeps trying as fast as it can.
    /// None: no frame now (the window is hidden or the swapchain was rebuilt); draw again
    /// shortly.
    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        let Some((surface, config)) = &self.surface else {
            return Err(anyhow!("headless renderer: use render_to_rgba"));
        };
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) => f,
            wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                surface.configure(&self.device, config);
                f
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                log::debug!("frame skipped: window occluded or GPU busy");
                return Ok(None);
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                log::info!("swapchain outdated or lost; rebuilding it");
                surface.configure(&self.device, config);
                return Ok(None);
            }
            wgpu::CurrentSurfaceTexture::Validation => return Err(anyhow!("surface validation error")),
        };
        Ok(Some(Frame(frame)))
    }

    /// Record how `ui` is drawn. This is all that needs the terminals; [`Self::present`]
    /// shows it.
    pub fn draw_frame<T: alacritty_terminal::event::EventListener>(&mut self, ui: &Ui<'_, T>, frame: &Frame) -> Drawn {
        let view = frame.0.texture.create_view(&wgpu::TextureViewDescriptor::default());
        Drawn(self.draw(ui, &view).finish())
    }

    pub fn present(&self, frame: Frame, drawn: Drawn) {
        self.queue.submit([drawn.0]);
        self.queue.present(frame.0);
    }

    /// Draw `ui` offscreen and return the pixels as tightly packed RGBA rows.
    pub fn render_to_rgba<T: alacritty_terminal::event::EventListener>(&mut self, ui: &Ui<'_, T>) -> Result<Vec<u8>> {
        let (w, h) = (self.width, self.height);
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.draw(ui, &view);
        let row = (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: (row * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        self.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.map_async(wgpu::MapMode::Read, .., move |r| {
            let _ = tx.send(r);
        });
        self.device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| anyhow!("GPU poll: {e}"))?;
        rx.recv()?.map_err(|e| anyhow!("mapping readback buffer: {e}"))?;
        let data = buffer.get_mapped_range(..).map_err(|e| anyhow!("reading back: {e:?}"))?;
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h as usize {
            out.extend_from_slice(&data[y * row as usize..y * row as usize + w as usize * 4]);
        }
        Ok(out)
    }

    /// Build the scene for `ui`, upload it, and record a pass that draws it into `view`.
    fn draw<T: alacritty_terminal::event::EventListener>(&mut self, ui: &Ui<'_, T>, view: &wgpu::TextureView) -> wgpu::CommandEncoder {
        let layout = self.layout();

        // Build the scene; if the atlas overflowed mid-build, its UVs are stale, so build again.
        let mut layers = view::Layers::default();
        for _ in 0..2 {
            layers = view::Layers::default();
            self.glyphs.overflowed = false;
            view::paint(&mut layers, &mut self.glyphs, &self.palette, &layout, ui);
            if !self.glyphs.overflowed {
                break;
            }
        }
        self.scratch.clear();
        layers.flatten_into(&mut self.scratch);

        // Upload new glyphs.
        for (x, y, w, h, data) in self.glyphs.pending.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.atlas,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                &data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        }

        if self.scratch.len() > self.instance_capacity {
            self.instance_capacity = self.scratch.len().next_power_of_two();
            self.instances = Self::make_instance_buffer(&self.device, self.instance_capacity);
        }
        self.queue.write_buffer(&self.instances, 0, bytemuck::cast_slice(&self.scratch));
        self.queue.write_buffer(
            &self.globals,
            0,
            bytemuck::bytes_of(&Globals {
                screen: [layout.width, layout.height],
                atlas: [ATLAS_SIZE as f32, ATLAS_SIZE as f32],
            }),
        );

        let bg = ui.background(&self.palette);
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("frame") });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("main pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: bg[0] as f64,
                            g: bg[1] as f64,
                            b: bg[2] as f64,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.set_vertex_buffer(0, self.instances.slice(..));
            pass.draw(0..4, 0..self.scratch.len() as u32);
        }
        encoder
    }
}

/// DX12 is native on Windows and lighter than the Vulkan drivers; WGPU_BACKEND overrides.
fn prefer_dx12(#[allow(unused_mut)] mut desc: wgpu::InstanceDescriptor) -> wgpu::InstanceDescriptor {
    #[cfg(windows)]
    if std::env::var_os("WGPU_BACKEND").is_none() {
        desc.backends = wgpu::Backends::DX12;
    }
    desc
}

/// What nterm asks of a GPU with the given limits.
fn device_descriptor(limits: wgpu::Limits) -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        label: Some("nterm"),
        required_limits: wgpu::Limits::downlevel_webgl2_defaults().using_resolution(limits),
        // Blocks as large as nterm's few textures and buffers need. The default sets aside
        // 192 MB of graphics memory on DX12, for games.
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }
}

/// Points to pixels at the given DPI scale (1pt = 1/72", 96 px per inch at 100%).
fn font_px(points: f32, scale: f32) -> f32 {
    (points * 96.0 / 72.0 * scale).round().max(4.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gpu_reserves_little_memory_up_front() {
        assert!(matches!(super::device_descriptor(wgpu::Limits::default()).memory_hints, wgpu::MemoryHints::MemoryUsage));
    }
}
