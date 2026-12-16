//! `wgpu` NV12 video tile for Iced's `shader` widget.
//!
//! The viewer decode thread publishes frames into a [`VideoFrameSlot`]. This widget reads the
//! slot on every redraw, so pixels never travel through Elm messages. While it is on screen it
//! requests a redraw every frame (paced by vsync); the Y and UV textures are re-uploaded only
//! when the slot's generation changes, and recreated only when the frame size changes. The shader
//! averages every source pixel when it shrinks a frame, so text stays readable in small tiles.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use entmoot_client_core::{DecodedVideoFrame, VideoFrameSlot};
use iced::widget::shader::{self, Action, Viewport};
use iced::{Event, Rectangle, mouse, wgpu, window};

/// Size in bytes of the per-tile uniform (`Params` in `video_tile.wgsl`).
const PARAMS_SIZE: u64 = 32;

/// How long an un-prepared tile's GPU textures survive [`shader::Pipeline::trim`] before eviction.
///
/// `iced_wgpu` shares one [`VideoPipeline`] across all windows and calls `trim()` after every
/// window's frame. A short TTL keeps textures in a popout window alive while the main window
/// repaints, while still freeing closed tiles promptly.
const TILE_IDLE_TTL: Duration = Duration::from_secs(2);

/// [`shader::Program`] that draws the newest decoded frame of one watched video track.
pub struct VideoTile {
    track_id: u32,
    slot: VideoFrameSlot,
    corner_radius: f32,
}

impl VideoTile {
    /// Creates a tile for `track_id` that reads frames from `slot`, with square corners.
    pub fn new(track_id: u32, slot: VideoFrameSlot) -> Self {
        Self {
            track_id,
            slot,
            corner_radius: 0.0,
        }
    }

    /// Rounds the frame's corners by `radius` logical pixels.
    pub fn rounded(mut self, radius: f32) -> Self {
        self.corner_radius = radius;
        self
    }
}

impl<Message> shader::Program<Message> for VideoTile {
    type State = ();
    type Primitive = VideoPrimitive;

    fn update(
        &self,
        _state: &mut Self::State,
        event: &Event,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        // Keep redrawing while the tile is visible so each new frame in the slot is shown.
        matches!(event, Event::Window(window::Event::RedrawRequested(_)))
            .then(Action::request_redraw)
    }

    fn draw(
        &self,
        _state: &Self::State,
        _cursor: mouse::Cursor,
        _bounds: Rectangle,
    ) -> Self::Primitive {
        VideoPrimitive {
            track_id: self.track_id,
            frame: self.slot.latest(),
            corner_radius: self.corner_radius,
        }
    }
}

/// One frame's draw request for a [`VideoTile`].
pub struct VideoPrimitive {
    track_id: u32,
    frame: Option<Arc<DecodedVideoFrame>>,
    /// In logical pixels.
    corner_radius: f32,
}

impl fmt::Debug for VideoPrimitive {
    // Hand-written so debug output never dumps the pixel planes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoPrimitive")
            .field("track_id", &self.track_id)
            .field("generation", &self.frame.as_ref().map(|fr| fr.generation))
            .finish()
    }
}

impl shader::Primitive for VideoPrimitive {
    type Pipeline = VideoPipeline;

    fn prepare(
        &self,
        pipeline: &mut VideoPipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        // Keep the last uploaded frame alive even if this one can't be shown.
        let now = Instant::now();
        if let Some(tile) = pipeline.tiles.get_mut(&self.track_id) {
            tile.last_used = now;
        }
        let Some(frame) = self.frame.as_deref() else {
            return;
        };
        let max_dim = device.limits().max_texture_dimension_2d;
        let Some(layout) = Nv12Layout::of(frame, max_dim) else {
            return;
        };
        let params = TileParams::new(
            layout.width,
            layout.height,
            bounds,
            viewport.scale_factor(),
            self.corner_radius,
        );
        pipeline.upload(device, queue, self.track_id, frame, layout, params, now);
    }

    fn draw(&self, pipeline: &VideoPipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        if let Some(tile) = pipeline.tiles.get(&self.track_id)
            && tile.generation != 0
        {
            render_pass.set_pipeline(&pipeline.pipeline);
            render_pass.set_bind_group(0, &tile.bind_group, &[]);
            render_pass.draw(0..4, 0..1);
        }
        true
    }
}

/// Validated plane geometry of a tightly or loosely packed NV12 frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Nv12Layout {
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
}

impl Nv12Layout {
    /// Returns the layout if `frame` has two planes large enough for its size and its size fits
    /// in a texture, or `None` if it can't be uploaded safely.
    fn of(frame: &DecodedVideoFrame, max_dim: u32) -> Option<Self> {
        let (width, height) = (frame.width, frame.height);
        if width < 2 || height < 2 || width > max_dim || height > max_dim {
            return None;
        }
        let [y_plane, uv_plane, ..] = frame.frame.planes.as_slice() else {
            return None;
        };
        let [y_stride, uv_stride, ..] = frame.frame.strides.as_slice() else {
            return None;
        };
        let (w, h) = (width as usize, height as usize);
        let (uv_row, uv_h) = ((w / 2) * 2, h / 2);
        let fits = *y_stride >= w
            && *uv_stride >= uv_row
            && y_plane.len() >= y_stride * (h - 1) + w
            && uv_plane.len() >= uv_stride * (uv_h - 1) + uv_row;
        if !fits {
            return None;
        }
        Some(Self {
            width,
            height,
            y_stride: u32::try_from(*y_stride).ok()?,
            uv_stride: u32::try_from(*uv_stride).ok()?,
        })
    }
}

/// GPU state shared by every [`VideoTile`]: the render pipeline plus textures per track.
pub struct VideoPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    tiles: HashMap<u32, TileTextures>,
}

/// Textures, uniform and bind group for one watched track.
struct TileTextures {
    width: u32,
    height: u32,
    /// Generation of the uploaded frame; `0` until the first upload.
    generation: u64,
    /// What the uniform holds; `None` until it is first written.
    params_written: Option<TileParams>,
    y: wgpu::Texture,
    uv: wgpu::Texture,
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    /// Last time this tile was prepared; tiles idle longer than [`TILE_IDLE_TTL`] are dropped.
    last_used: Instant,
}

impl shader::Pipeline for VideoPipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("entmoot video tile"),
            source: wgpu::ShaderSource::Wgsl(include_str!("video_tile.wgsl").into()),
        });

        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("entmoot video tile"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PARAMS_SIZE),
                    },
                    count: None,
                },
                texture_entry(1),
                texture_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("entmoot video tile"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        // sRGB targets encode on write, so they need linear output; others take it as-is.
        let fragment_entry = if format.is_srgb() {
            "fs_srgb_target"
        } else {
            "fs_gamma"
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("entmoot video tile"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..wgpu::PrimitiveState::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(fragment_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    // The rounded corners fade out; Iced's own pipelines blend premultiplied too.
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("entmoot video tile"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });

        Self {
            pipeline,
            bind_group_layout,
            sampler,
            tiles: HashMap::new(),
        }
    }

    fn trim(&mut self) {
        // Called after every window's rendered frame: free textures that have been idle across
        // all windows longer than `TILE_IDLE_TTL`.
        self.trim_stale(Instant::now());
    }
}

impl VideoPipeline {
    /// Drops cached tile textures that have not been prepared within [`TILE_IDLE_TTL`] of `now`.
    fn trim_stale(&mut self, now: Instant) {
        self.tiles
            .retain(|_, tile| now.saturating_duration_since(tile.last_used) < TILE_IDLE_TTL);
    }

    /// Uploads `frame` into the tile for `track_id` (if it is new) and updates its `params`.
    #[allow(clippy::too_many_arguments)]
    fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        track_id: u32,
        frame: &DecodedVideoFrame,
        layout: Nv12Layout,
        params: TileParams,
        now: Instant,
    ) {
        let (width, height) = (layout.width, layout.height);
        let tile = self.tiles.entry(track_id).or_insert_with(|| {
            TileTextures::new(
                device,
                &self.bind_group_layout,
                &self.sampler,
                width,
                height,
                now,
            )
        });
        if tile.width != width || tile.height != height {
            *tile = TileTextures::new(
                device,
                &self.bind_group_layout,
                &self.sampler,
                width,
                height,
                now,
            );
        }
        tile.last_used = now;

        if tile.generation != frame.generation {
            write_plane(
                queue,
                &tile.y,
                &frame.frame.planes[0],
                layout.y_stride,
                width,
                height,
            );
            write_plane(
                queue,
                &tile.uv,
                &frame.frame.planes[1],
                layout.uv_stride,
                width / 2,
                height / 2,
            );
            tile.generation = frame.generation;
        }

        if tile.params_written != Some(params) {
            queue.write_buffer(&tile.params, 0, &params.to_bytes());
            tile.params_written = Some(params);
        }
    }
}

/// A tile's uniform values (`Params` in `video_tile.wgsl`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct TileParams {
    /// Clip-space half-extents of the frame quad.
    scale: [f32; 2],
    /// The quad's size in physical pixels.
    size: [f32; 2],
    /// Corner radius in physical pixels.
    radius: f32,
}

impl TileParams {
    /// A `width` × `height` frame letterboxed in logical `bounds`, with corners rounded by
    /// `corner_radius` logical pixels.
    fn new(
        width: u32,
        height: u32,
        bounds: &Rectangle,
        scale_factor: f32,
        corner_radius: f32,
    ) -> Self {
        let scale = letterbox_scale(width, height, bounds);
        let size = [
            bounds.width * scale_factor * scale[0],
            bounds.height * scale_factor * scale[1],
        ];
        // Past half the shorter side, the corners would eat into each other.
        let radius = (corner_radius * scale_factor).clamp(0.0, size[0].min(size[1]) / 2.0);
        Self {
            scale,
            size,
            radius,
        }
    }

    /// The uniform's bytes: `scale`, `size`, then `corner` with the radius in `x`.
    fn to_bytes(self) -> [u8; PARAMS_SIZE as usize] {
        let mut bytes = [0u8; PARAMS_SIZE as usize];
        let values = [
            self.scale[0],
            self.scale[1],
            self.size[0],
            self.size[1],
            self.radius,
        ];
        for (chunk, value) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(values) {
            *chunk = value.to_ne_bytes();
        }
        bytes
    }
}

impl TileTextures {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Self {
        let texture = |label, format, w, h| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = texture(
            "entmoot video Y",
            wgpu::TextureFormat::R8Unorm,
            width,
            height,
        );
        let uv = texture(
            "entmoot video UV",
            wgpu::TextureFormat::Rg8Unorm,
            width / 2,
            height / 2,
        );
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("entmoot video params"),
            size: PARAMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let y_view = y.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = uv.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("entmoot video tile"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        Self {
            width,
            height,
            generation: 0,
            params_written: None,
            y,
            uv,
            params,
            bind_group,
            last_used: now,
        }
    }
}

/// Copies one plane (`width` × `height` texels, rows `stride` bytes apart) into `texture`.
fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    stride: u32,
    width: u32,
    height: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// Clip-space half-extents that fit a `width` × `height` frame inside `bounds` at its own
/// aspect ratio (letterbox or pillarbox).
fn letterbox_scale(width: u32, height: u32, bounds: &Rectangle) -> [f32; 2] {
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return [1.0, 1.0];
    }
    let bounds_aspect = bounds.width / bounds.height;
    let frame_aspect = width as f32 / height as f32;
    if frame_aspect > bounds_aspect {
        [1.0, bounds_aspect / frame_aspect]
    } else {
        [frame_aspect / bounds_aspect, 1.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use entmoot_video::VideoFrame;

    fn nv12(width: u32, height: u32) -> DecodedVideoFrame {
        DecodedVideoFrame {
            generation: 1,
            width,
            height,
            pts_us: 0,
            frame: VideoFrame::new_nv12(width, height, 0),
        }
    }

    fn assert_close(actual: [f32; 2], expected: [f32; 2]) {
        assert!(
            (actual[0] - expected[0]).abs() < 1e-6 && (actual[1] - expected[1]).abs() < 1e-6,
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn shader_parses_and_validates_with_all_entry_points() {
        let module = naga::front::wgsl::parse_str(include_str!("video_tile.wgsl"))
            .unwrap_or_else(|e| panic!("{}", e.emit_to_string(include_str!("video_tile.wgsl"))));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("video_tile.wgsl must validate");
        let entry_points: Vec<_> = module
            .entry_points
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        for name in ["vs_main", "fs_gamma", "fs_srgb_target"] {
            assert!(entry_points.contains(&name), "missing entry point {name}");
        }
    }

    #[test]
    fn nv12_layout_accepts_tightly_packed_frames() {
        assert_eq!(
            Nv12Layout::of(&nv12(1920, 1080), 8192),
            Some(Nv12Layout {
                width: 1920,
                height: 1080,
                y_stride: 1920,
                uv_stride: 1920,
            })
        );
    }

    #[test]
    fn nv12_layout_rejects_short_planes_and_oversized_frames() {
        let mut short_y = nv12(64, 32);
        short_y.frame.planes[0].pop();
        assert_eq!(Nv12Layout::of(&short_y, 8192), None);

        let mut short_uv = nv12(64, 32);
        short_uv.frame.planes[1].pop();
        assert_eq!(Nv12Layout::of(&short_uv, 8192), None);

        let mut one_plane = nv12(64, 32);
        one_plane.frame.planes.truncate(1);
        assert_eq!(Nv12Layout::of(&one_plane, 8192), None);

        assert_eq!(Nv12Layout::of(&nv12(64, 32), 32), None);
        assert_eq!(Nv12Layout::of(&nv12(1, 32), 8192), None);
    }

    #[test]
    fn letterbox_scale_fits_frame_inside_bounds() {
        let wide = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(400.0, 100.0));
        assert_close(letterbox_scale(1920, 1080, &wide), [4.0 / 9.0, 1.0]);
        let tall = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(100.0, 400.0));
        assert_close(
            letterbox_scale(1920, 1080, &tall),
            [1.0, 0.25 * 1080.0 / 1920.0],
        );
        let empty = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(0.0, 0.0));
        assert_close(letterbox_scale(1920, 1080, &empty), [1.0, 1.0]);
    }

    /// Requests a GPU device, or `None` when the machine has no usable adapter.
    async fn test_gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::from_env_or_default());
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .await
            .ok()?;
        adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
            .ok()
    }

    /// Size of the target that [`render`] draws into.
    const W: u32 = 16;
    const H: u32 = 8;

    /// Renders a uniform NV12 frame of `(y, cb, cr)` and returns the top row's pixels.
    fn render_uniform(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        (y, cb, cr): (u8, u8, u8),
        corner_radius: f32,
    ) -> Vec<[u8; 4]> {
        let mut frame = nv12(W, H);
        frame.frame.planes[0].fill(y);
        for (i, byte) in frame.frame.planes[1].iter_mut().enumerate() {
            *byte = if i % 2 == 0 { cb } else { cr };
        }
        let mut pixels = render(device, queue, format, frame, corner_radius);
        pixels.truncate(W as usize);
        pixels
    }

    /// Renders `frame` through the real pipeline into a [`W`]×[`H`] `format` target, its corners
    /// rounded by `corner_radius` pixels, and returns the RGBA bytes of every pixel.
    fn render(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        frame: DecodedVideoFrame,
        corner_radius: f32,
    ) -> Vec<[u8; 4]> {
        const ROW: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

        let mut pipeline = <VideoPipeline as shader::Pipeline>::new(device, queue, format);
        let primitive = VideoPrimitive {
            track_id: 7,
            frame: Some(Arc::new(frame)),
            corner_radius,
        };
        let bounds = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(W as f32, H as f32));
        let viewport = Viewport::with_physical_size(iced::Size::new(W, H), 1.0);
        shader::Primitive::prepare(&primitive, &mut pipeline, device, queue, &bounds, &viewport);

        let size = wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(ROW * H),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            assert!(shader::Primitive::draw(&primitive, &pipeline, &mut pass));
        }
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ROW),
                    rows_per_image: Some(H),
                },
            },
            size,
        );
        queue.submit([encoder.finish()]);
        readback.map_async(wgpu::MapMode::Read, .., |r| r.expect("map readback buffer"));
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("GPU poll");
        let data = readback.get_mapped_range(..);
        data.chunks(ROW as usize)
            .flat_map(|row| row[..(W * 4) as usize].as_chunks::<4>().0)
            .copied()
            .collect()
    }

    /// Mean of `texel` over the part of a `width` × `height` plane that target pixel `(x, y)`
    /// covers, at least one texel wide; positions outside the plane repeat its edge.
    fn area_mean(
        (width, height): (u32, u32),
        (x, y): (u32, u32),
        texel: impl Fn(u32, u32) -> u8,
    ) -> f32 {
        // The covered texels along one axis, with how much of each is covered.
        let axis = |texels: u32, pixels: u32, pixel: u32| {
            let scale = texels as f32 / pixels as f32;
            let half = scale.max(1.0) / 2.0;
            let center = (pixel as f32 + 0.5) * scale;
            let (lo, hi) = (center - half, center + half);
            (lo.floor() as i32..hi.ceil() as i32)
                .map(|t| {
                    let covered = hi.min(t as f32 + 1.0) - lo.max(t as f32);
                    let texel = t.clamp(0, texels as i32 - 1) as u32;
                    (texel, covered / (2.0 * half))
                })
                .collect::<Vec<_>>()
        };
        let columns = axis(width, W, x);
        axis(height, H, y)
            .into_iter()
            .flat_map(|(ty, wy)| columns.iter().map(move |&(tx, wx)| (tx, ty, wx * wy)))
            .map(|(tx, ty, weight)| f32::from(texel(tx, ty)) * weight)
            .sum()
    }

    #[tokio::test]
    async fn resizing_averages_every_covered_pixel_on_gpu() {
        let Some((device, queue)) = test_gpu().await else {
            return;
        };
        // Enlarged 2x, 1:1, then shrunk 1.25x, 2.5x, 6x and 20x.
        for (width, height) in [(8, 4), (16, 8), (20, 10), (40, 20), (96, 48), (320, 160)] {
            // Noise: any texel that is skipped or weighted wrongly changes the result.
            let mut frame = nv12(width, height);
            let mut seed = 1u32;
            for byte in frame.frame.planes.iter_mut().flatten() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *byte = 16 + ((seed >> 16) % 220) as u8;
            }
            let [luma, chroma] = [0, 1].map(|plane| frame.frame.planes[plane].clone());
            let pixels = render(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, frame, 0.0);

            for (i, px) in pixels.iter().enumerate() {
                let at = (i as u32 % W, i as u32 / W);
                let y = area_mean((width, height), at, |x, y| luma[(y * width + x) as usize]);
                let [cb, cr] = [0, 1].map(|channel| {
                    area_mean((width / 2, height / 2), at, |x, y| {
                        chroma[(y * width + x * 2 + channel) as usize]
                    })
                });
                let (y, cb, cr) = (
                    (y - 16.0) / 219.0,
                    (cb - 128.0) / 224.0,
                    (cr - 128.0) / 224.0,
                );
                let expected = [
                    y + 1.5748 * cr,
                    y - 0.1873 * cb - 0.4681 * cr,
                    y + 1.8556 * cb,
                ]
                .map(|c| c.clamp(0.0, 1.0) * 255.0);
                let close = px[..3]
                    .iter()
                    .zip(expected)
                    .all(|(&got, want)| (f32::from(got) - want).abs() <= 4.0);
                assert!(
                    close,
                    "{width}x{height} at {at:?}: got {px:?}, want {expected:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn renders_bt709_limited_range_colors_on_gpu() {
        // Without a GPU (or a software adapter such as lavapipe) there is nothing to render on.
        let Some((device, queue)) = test_gpu().await else {
            return;
        };
        // (Y, Cb, Cr) in BT.709 limited range and the gamma-encoded RGB they stand for.
        let cases = [
            ((235, 128, 128), [255, 255, 255]),
            ((16, 128, 128), [0, 0, 0]),
            ((126, 128, 128), [128, 128, 128]),
            ((63, 102, 240), [255, 0, 0]),
            ((173, 42, 26), [0, 255, 0]),
            ((32, 240, 118), [0, 0, 255]),
        ];
        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            for (yuv, expected) in cases {
                let px = render_uniform(&device, &queue, format, yuv, 0.0)[0];
                let close = px[..3]
                    .iter()
                    .zip(expected)
                    .all(|(&got, want)| got.abs_diff(want) <= 3);
                assert!(
                    close && px[3] == 255,
                    "{format:?} {yuv:?}: got {px:?}, want {expected:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn rounded_corners_fade_out_on_gpu() {
        let Some((device, queue)) = test_gpu().await else {
            return;
        };
        let white = (235, 128, 128);
        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let row = render_uniform(&device, &queue, format, white, 4.0);
            assert_eq!(row[0], [0, 0, 0, 0], "{format:?}: the corner is cut away");
            for px in &row[4..12] {
                assert_eq!(
                    *px,
                    [255, 255, 255, 255],
                    "{format:?}: the edge stays whole"
                );
            }
        }
    }

    #[test]
    fn corner_radius_scales_and_stays_within_the_frame() {
        let bounds = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(160.0, 90.0));
        let params = TileParams::new(1920, 1080, &bounds, 2.0, 12.0);
        assert_eq!(params.size, [320.0, 180.0]);
        assert_eq!(params.radius, 24.0);
        assert_eq!(
            TileParams::new(1920, 1080, &bounds, 1.0, 100.0).radius,
            45.0
        );
    }

    #[tokio::test]
    async fn trim_keeps_recently_used_tiles_for_other_windows_and_evicts_stale() {
        let Some((device, queue)) = test_gpu().await else {
            return;
        };
        let mut pipeline = <VideoPipeline as shader::Pipeline>::new(
            &device,
            &queue,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let frame = nv12(4, 2);
        let layout = Nv12Layout::of(&frame, 8192).expect("valid layout");
        let bounds = Rectangle::new(iced::Point::ORIGIN, iced::Size::new(4.0, 2.0));
        let params = TileParams::new(4, 2, &bounds, 1.0, 0.0);
        let t0 = Instant::now();
        pipeline.upload(&device, &queue, 42, &frame, layout, params, t0);
        assert!(pipeline.tiles.contains_key(&42));

        // Another window's frame shortly afterward must not evict an active popout tile.
        pipeline.trim_stale(t0 + Duration::from_millis(500));
        assert!(pipeline.tiles.contains_key(&42));

        // Once the tile has gone unused past the TTL, its textures are freed.
        pipeline.trim_stale(t0 + TILE_IDLE_TTL + Duration::from_millis(1));
        assert!(!pipeline.tiles.contains_key(&42));
    }
}
