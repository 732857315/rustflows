//! GPU 渲染：所有圆角矩形一次实例化绘制，文字交给 glyphon。

use glyphon::{
    Cache, Color, ColorMode, Resolution, SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer,
    Viewport,
};

use crate::UiError;
use crate::scene::Scene;
use crate::text::TextEngine;
use crate::theme::{Rgba, to_linear};

/// 每个实例：rect(4) + color(4) + clip(4) + radius(1) 个 f32。
const INSTANCE_FLOATS: usize = 13;
const INSTANCE_STRIDE: u64 = (INSTANCE_FLOATS * 4) as u64;

pub(crate) struct RenderTarget<'a> {
    pub(crate) view: &'a wgpu::TextureView,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

// glyphon 的类型没有实现 Debug。
/// 一个视频画面在 GPU 上的资源。
struct GpuImage {
    texture: wgpu::Texture,
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    size: (u32, u32),
    seq: Option<u64>,
}

pub(crate) struct Renderer {
    pipeline: wgpu::RenderPipeline,
    image_pipeline: wgpu::RenderPipeline,
    image_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    images: std::collections::HashMap<usize, GpuImage>,
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    instances: wgpu::Buffer,
    instance_scratch: Vec<u8>,
    capacity: u64,
    srgb_target: bool,
    swash: SwashCache,
    viewport: Viewport,
    atlas: TextAtlas,
    text: TextRenderer,
    overlay_text: TextRenderer,
}

impl Renderer {
    pub(crate) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rf-ui quad"),
            source: wgpu::ShaderSource::Wgsl(include_str!("quad.wgsl").into()),
        });
        let layout_entry = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rf-ui viewport"),
            entries: &[layout_entry],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rf-ui quad"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let attributes = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 16,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x4,
                offset: 32,
                shader_location: 2,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32,
                offset: 48,
                shader_location: 3,
            },
        ];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rf-ui quad"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: INSTANCE_STRIDE,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &attributes,
                })],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rf-ui viewport"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rf-ui viewport"),
            layout: &bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        let capacity = 256;
        let instances = Self::instance_buffer(device, capacity);
        let (image_pipeline, image_layout) = Self::image_pipeline(device, format);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("rf-ui image"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });

        let srgb_target = format.is_srgb();
        let cache = Cache::new(device);
        let viewport = Viewport::new(device, &cache);
        // 非 sRGB 目标：颜色按 sRGB 原样输出，与常见 UI 工具一致。
        let mode = if srgb_target {
            ColorMode::Accurate
        } else {
            ColorMode::Web
        };
        let mut atlas = TextAtlas::with_color_mode(device, queue, &cache, format, mode);
        let text = TextRenderer::new(&mut atlas, device, wgpu::MultisampleState::default(), None);
        let overlay_text =
            TextRenderer::new(&mut atlas, device, wgpu::MultisampleState::default(), None);
        Self {
            pipeline,
            image_pipeline,
            image_layout,
            sampler,
            images: std::collections::HashMap::new(),
            uniform,
            bind_group,
            instances,
            instance_scratch: Vec::new(),
            capacity,
            srgb_target,
            swash: SwashCache::new(),
            viewport,
            atlas,
            text,
            overlay_text,
        }
    }

    fn image_pipeline(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rf-ui image"),
            source: wgpu::ShaderSource::Wgsl(include_str!("image.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rf-ui image"),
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
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rf-ui image"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rf-ui image"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        (pipeline, layout)
    }

    /// 释放所有缓存的视频 GPU 纹理（用于叠加窗口长时间隐藏后归还显存）。
    pub(crate) fn clear_images(&mut self) {
        self.images.clear();
    }

    /// 准备视频画面：尺寸变化时重建纹理，内容变化时只上传变化的区域。
    fn prepare_images(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &Scene,
        target: (u32, u32),
    ) {
        let format = if self.srgb_target {
            wgpu::TextureFormat::Bgra8UnormSrgb
        } else {
            wgpu::TextureFormat::Bgra8Unorm
        };
        let used: std::collections::HashSet<usize> =
            scene.images.iter().map(|i| i.surface.id()).collect();
        self.images.retain(|id, _| used.contains(id));
        for img in &scene.images {
            let mut buf = img.surface.lock();
            let (w, h) = (buf.width, buf.height);
            if w == 0 || h == 0 || buf.pixels.len() < (w as usize) * (h as usize) * 4 {
                continue;
            }
            let entry = self.images.get(&img.surface.id());
            if entry.is_none_or(|e| e.size != (w, h)) {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("rf-ui video"),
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
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let params = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("rf-ui video params"),
                    size: 80,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("rf-ui video"),
                    layout: &self.image_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: params.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                    ],
                });
                self.images.insert(
                    img.surface.id(),
                    GpuImage {
                        texture,
                        params,
                        bind_group,
                        size: (w, h),
                        seq: None,
                    },
                );
            }
            let Some(gpu) = self.images.get_mut(&img.surface.id()) else {
                continue;
            };
            if gpu.seq != Some(buf.seq) {
                let full = (0, 0, w, h);
                let full_area = u64::from(w) * u64::from(h);
                let sparse_area: u64 = buf
                    .dirty_rects
                    .iter()
                    .map(|&(_, _, rw, rh)| u64::from(rw) * u64::from(rh))
                    .sum();
                let use_sparse = gpu.seq.is_some()
                    && !buf.dirty_rects.is_empty()
                    && sparse_area > 0
                    && sparse_area * 100 <= full_area * 65;
                if use_sparse {
                    for &(x, y, raw_rw, raw_rh) in &buf.dirty_rects {
                        let rw = raw_rw.min(w.saturating_sub(x));
                        let rh = raw_rh.min(h.saturating_sub(y));
                        if rw == 0 || rh == 0 {
                            continue;
                        }
                        let offset = (u64::from(y) * u64::from(w) + u64::from(x)) * 4;
                        queue.write_texture(
                            wgpu::TexelCopyTextureInfo {
                                texture: &gpu.texture,
                                mip_level: 0,
                                origin: wgpu::Origin3d { x, y, z: 0 },
                                aspect: wgpu::TextureAspect::All,
                            },
                            &buf.pixels,
                            wgpu::TexelCopyBufferLayout {
                                offset,
                                bytes_per_row: Some(w * 4),
                                rows_per_image: Some(h),
                            },
                            wgpu::Extent3d {
                                width: rw,
                                height: rh,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                } else {
                    let (x, y, rw, rh) = if gpu.seq.is_none() {
                        full
                    } else {
                        buf.dirty.unwrap_or(full)
                    };
                    let (rw, rh) = (rw.min(w.saturating_sub(x)), rh.min(h.saturating_sub(y)));
                    if rw > 0 && rh > 0 {
                        let offset = (u64::from(y) * u64::from(w) + u64::from(x)) * 4;
                        queue.write_texture(
                            wgpu::TexelCopyTextureInfo {
                                texture: &gpu.texture,
                                mip_level: 0,
                                origin: wgpu::Origin3d { x, y, z: 0 },
                                aspect: wgpu::TextureAspect::All,
                            },
                            &buf.pixels,
                            wgpu::TexelCopyBufferLayout {
                                offset,
                                bytes_per_row: Some(w * 4),
                                rows_per_image: Some(h),
                            },
                            wgpu::Extent3d {
                                width: rw,
                                height: rh,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                }
                gpu.seq = Some(buf.seq);
                buf.dirty = None;
                buf.dirty_rects.clear();
            }
            let rot_steps = ((img.adjust.rotation_deg / 90) % 4) as f32;
            let mut params = [0u8; 80];
            for (i, v) in [
                img.rect.x,
                img.rect.y,
                img.rect.w,
                img.rect.h,
                target.0 as f32,
                target.1 as f32,
                if img.opaque { 1.0 } else { 0.0 },
                img.adjust.sharpness.clamp(0.0, 1.0),
                img.adjust.brightness.clamp(-0.4, 0.4),
                img.adjust.contrast.clamp(0.7, 1.4),
                img.adjust.saturation.clamp(0.5, 1.5),
                img.adjust.color_temp.clamp(-1.0, 1.0),
                rot_steps,
                img.adjust.zoom.clamp(1.0, 4.0),
                img.adjust.pan_x.clamp(-0.5, 0.5),
                img.adjust.pan_y.clamp(-0.5, 0.5),
                img.adjust.curvature.clamp(0.0, 1.0),
                if img.adjust.fill { 1.0 } else { 0.0 },
                img.uv_scale.0.clamp(0.1, 1.0),
                img.uv_scale.1.clamp(0.1, 1.0),
            ]
            .into_iter()
            .enumerate()
            {
                params[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
            }
            queue.write_buffer(&gpu.params, 0, &params);
        }
    }

    fn instance_buffer(device: &wgpu::Device, capacity: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rf-ui quads"),
            size: capacity * INSTANCE_STRIDE,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    fn color(&self, c: Rgba) -> Rgba {
        if self.srgb_target { to_linear(c) } else { c }
    }

    /// 把场景画到 `target`（尺寸为物理像素）。
    pub(crate) fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target: RenderTarget<'_>,
        scene: &Scene,
        text: &mut TextEngine,
    ) -> Result<(), UiError> {
        let RenderTarget {
            view,
            width,
            height,
        } = target;
        let mut uniform = [0u8; 16];
        for (i, v) in [width as f32, height as f32, 0.0, 0.0].into_iter().enumerate() {
            uniform[i * 4..(i + 1) * 4].copy_from_slice(&v.to_le_bytes());
        }
        queue.write_buffer(&self.uniform, 0, &uniform);

        let count = scene.quads.len() as u64;
        if count > self.capacity {
            self.capacity = count.next_power_of_two();
            self.instances = Self::instance_buffer(device, self.capacity);
        }
        self.instance_scratch.clear();
        let need = scene.quads.len() * INSTANCE_FLOATS * 4;
        if self.instance_scratch.capacity() < need {
            self.instance_scratch
                .reserve(need - self.instance_scratch.capacity());
        }
        for q in &scene.quads {
            let c = self.color(q.color);
            let floats: [f32; INSTANCE_FLOATS] = [
                q.rect.x,
                q.rect.y,
                q.rect.w,
                q.rect.h,
                c[0],
                c[1],
                c[2],
                c[3],
                q.clip.x,
                q.clip.y,
                q.clip.right(),
                q.clip.bottom(),
                q.radius,
            ];
            for v in floats {
                self.instance_scratch.extend_from_slice(&v.to_le_bytes());
            }
        }
        if !self.instance_scratch.is_empty() {
            queue.write_buffer(&self.instances, 0, &self.instance_scratch);
        }

        self.prepare_images(device, queue, scene, (width, height));
        self.viewport.update(queue, Resolution { width, height });
        fn to_area(t: &crate::scene::TextItem) -> TextArea<'_> {
            let c = t.color;
            let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            TextArea {
                buffer: &t.laid.buffer,
                left: t.x,
                top: t.y,
                scale: 1.0,
                bounds: TextBounds {
                    left: t.clip.x.floor() as i32,
                    top: t.clip.y.floor() as i32,
                    right: t.clip.right().ceil() as i32,
                    bottom: t.clip.bottom().ceil() as i32,
                },
                default_color: Color::rgba(to_u8(c[0]), to_u8(c[1]), to_u8(c[2]), to_u8(c[3])),
                custom_glyphs: &[],
            }
        }
        let split_t = scene.overlay_text_start.min(scene.texts.len());
        let split_q = (scene.overlay_quad_start.min(scene.quads.len())) as u32;
        self.text.prepare(
            device,
            queue,
            &mut text.fonts,
            &mut self.atlas,
            &self.viewport,
            scene.texts[..split_t].iter().map(to_area),
            &mut self.swash,
        )?;
        self.overlay_text.prepare(
            device,
            queue,
            &mut text.fonts,
            &mut self.atlas,
            &self.viewport,
            scene.texts[split_t..].iter().map(to_area),
            &mut self.swash,
        )?;

        let clear = self.color(scene.clear);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("rf-ui frame"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rf-ui frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(clear[0]),
                            g: f64::from(clear[1]),
                            b: f64::from(clear[2]),
                            a: f64::from(clear[3]),
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if split_q > 0 {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instances.slice(..count * INSTANCE_STRIDE));
                pass.draw(0..6, 0..split_q);
            }
            for img in &scene.images {
                let Some(gpu) = self.images.get(&img.surface.id()) else {
                    continue;
                };
                let x0 = img.clip.x.max(0.0).floor() as u32;
                let y0 = img.clip.y.max(0.0).floor() as u32;
                let x1 = (img.clip.right().ceil() as u32).min(width);
                let y1 = (img.clip.bottom().ceil() as u32).min(height);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
                pass.set_pipeline(&self.image_pipeline);
                pass.set_bind_group(0, &gpu.bind_group, &[]);
                pass.draw(0..6, 0..1);
            }
            pass.set_scissor_rect(0, 0, width, height);
            self.text.render(&self.atlas, &self.viewport, &mut pass)?;
            if u64::from(split_q) < count {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instances.slice(..count * INSTANCE_STRIDE));
                pass.draw(0..6, split_q..count as u32);
            }
            if split_t < scene.texts.len() {
                self.overlay_text
                    .render(&self.atlas, &self.viewport, &mut pass)?;
            }
        }
        queue.submit(Some(encoder.finish()));
        self.atlas.trim();
        Ok(())
    }
}
