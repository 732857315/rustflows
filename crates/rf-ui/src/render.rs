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
pub(crate) struct Renderer {
    pipeline: wgpu::RenderPipeline,
    uniform: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    instances: wgpu::Buffer,
    capacity: u64,
    srgb_target: bool,
    swash: SwashCache,
    viewport: Viewport,
    atlas: TextAtlas,
    text: TextRenderer,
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
        Self {
            pipeline,
            uniform,
            bind_group,
            instances,
            capacity,
            srgb_target,
            swash: SwashCache::new(),
            viewport,
            atlas,
            text,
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
        let mut uniform = Vec::with_capacity(16);
        for v in [width as f32, height as f32, 0.0, 0.0] {
            uniform.extend_from_slice(&v.to_le_bytes());
        }
        queue.write_buffer(&self.uniform, 0, &uniform);

        let count = scene.quads.len() as u64;
        if count > self.capacity {
            self.capacity = count.next_power_of_two();
            self.instances = Self::instance_buffer(device, self.capacity);
        }
        let mut data = Vec::with_capacity(scene.quads.len() * INSTANCE_FLOATS * 4);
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
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        if !data.is_empty() {
            queue.write_buffer(&self.instances, 0, &data);
        }

        self.viewport.update(queue, Resolution { width, height });
        let areas = scene.texts.iter().map(|t| {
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
        });
        self.text.prepare(
            device,
            queue,
            &mut text.fonts,
            &mut self.atlas,
            &self.viewport,
            areas,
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
            if count > 0 {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instances.slice(..count * INSTANCE_STRIDE));
                pass.draw(0..6, 0..count as u32);
            }
            self.text.render(&self.atlas, &self.viewport, &mut pass)?;
        }
        queue.submit(Some(encoder.finish()));
        self.atlas.trim();
        Ok(())
    }
}
