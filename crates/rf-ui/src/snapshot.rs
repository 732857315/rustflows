//! 离屏渲染：不创建窗口，把界面渲染成 PNG。用于测试、文档截图和无显示环境下的检查。

use rf_ui_core::{Action, ActionId, AppState, PageId, UiHost};

use crate::UiError;
use crate::render::{RenderTarget, Renderer};
use crate::scene::{self, Frame};
use crate::text::TextEngine;
use crate::theme::{Theme, ThemeMode};

/// 截图参数。
#[derive(Debug, Clone)]
pub struct SnapshotOptions {
    /// 逻辑宽度。
    pub width: u32,
    /// 逻辑高度。
    pub height: u32,
    /// 缩放倍数（物理像素 = 逻辑像素 × scale）。
    pub scale: f32,
    /// 页面标识；None 表示第一页。
    pub page: Option<String>,
    /// 深色主题。
    pub dark: bool,
    /// 截图前依次触发的页面操作（按钮的操作标识），必须是该页面上可用的按钮。
    pub invoke: Vec<String>,
    /// 触发操作前填写的输入框：(输入框标识, 值)。
    pub fields: Vec<(String, String)>,
    /// 触发操作后继续驱动插件的时间（毫秒），用于等待异步输出。
    pub wait_ms: u64,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            width: 960,
            height: 640,
            scale: 2.0,
            page: None,
            dark: false,
            invoke: Vec::new(),
            fields: Vec::new(),
            wait_ms: 0,
        }
    }
}

/// 截图结果。
#[derive(Debug)]
pub struct Snapshot {
    /// PNG 文件内容。
    pub png: Vec<u8>,
    /// GPU 适配器名称与后端。
    pub adapter: String,
    /// 使用的字体族。
    pub font_family: String,
}

/// 渲染一张截图。
pub fn snapshot_png(host: &mut dyn UiHost, opts: &SnapshotOptions) -> Result<Snapshot, UiError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        compatible_surface: None,
        // 只在 GPU 对不可信内容开放时需要（防指纹），本程序不需要。
        apply_limit_buckets: false,
    }))?;
    let info = adapter.get_info();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("rf-ui snapshot"),
        ..Default::default()
    }))?;

    let width = ((opts.width as f32) * opts.scale).round().max(1.0) as u32;
    let height = ((opts.height as f32) * opts.scale).round().max(1.0) as u32;
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rf-ui snapshot"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    let mut text = TextEngine::new();
    let mut state = AppState::new(host);
    if let Some(page) = &opts.page {
        let id = state
            .pages()
            .iter()
            .find(|p| p.id.0 == page)
            .map(|p| p.id)
            .ok_or_else(|| UiError::Snapshot(format!("没有页面 {page}")))?;
        state.apply(Action::Select(id), host);
    }
    let page: Option<PageId> = state.current().map(|p| p.id);
    for (name, value) in &opts.fields {
        let Some(page) = page else {
            return Err(UiError::Snapshot("没有任何页面".to_owned()));
        };
        let field = host
            .view(page)
            .blocks
            .iter()
            .find_map(|b| match b {
                rf_ui_core::Block::Field { id, .. } if id.0 == name => Some(*id),
                _ => None,
            })
            .ok_or_else(|| UiError::Snapshot(format!("页面 {} 上没有输入框 {name}", page.0)))?;
        host.field_changed(page, field, value.clone());
    }
    for name in &opts.invoke {
        let Some(page) = page else {
            return Err(UiError::Snapshot("没有任何页面".to_owned()));
        };
        let action: ActionId = host
            .view(page)
            .actions()
            .into_iter()
            .find(|a| a.0 == name)
            .ok_or_else(|| UiError::Snapshot(format!("页面 {} 上没有操作 {name}", page.0)))?;
        state.apply(Action::Invoke(page, action), host);
    }
    let product = host.product();
    let version = host.version();
    let theme = Theme::pick(opts.dark);
    // 先按布局回报终端尺寸，再在等待期间驱动插件，让异步输出按最终尺寸到达。
    let frame_for = |host: &mut dyn UiHost, text: &mut TextEngine| {
        let page_view = match page {
            Some(p) => host.view(p),
            None => rf_ui_core::View::new(),
        };
        let focus = page.and_then(|p| scene::default_focus(p, &page_view));
        let frame = Frame {
            product: &product,
            version: &version,
            pages: state.pages(),
            current: state.current(),
            view: &page_view,
            theme,
            theme_mode: if opts.dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            toast: None,
            width: width as f32,
            height: height as f32,
            scale: opts.scale,
            scroll: 0.0,
            hover: None,
            pressed: None,
            focus,
            field_caret: None,
            field_select_all: false,
            fullscreen: false,
            float_window: false,
            float_always_on_top: true,
            trackpad_cursor: None,
            fullscreen_drawer: false,
        };
        scene::build(&frame, text)
    };
    let first = frame_for(host, &mut text);
    if let Some((p, cols, rows)) = first.terminal_size {
        host.terminal_resize(p, cols, rows);
    }
    let started = std::time::Instant::now();
    let mut tick_ms = 0u64;
    while started.elapsed().as_millis() < u128::from(opts.wait_ms) {
        host.tick(tick_ms);
        tick_ms += 20;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    host.tick(tick_ms);
    let scene = frame_for(host, &mut text);
    let mut renderer = Renderer::new(&device, &queue, format);
    renderer.render(
        &device,
        &queue,
        RenderTarget {
            view: &view,
            width,
            height,
        },
        &scene,
        &mut text,
    )?;

    // 读回像素：每行按 256 字节对齐。
    let row = width * 4;
    let padded = row.div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rf-ui snapshot readback"),
        size: u64::from(padded) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("rf-ui snapshot copy"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));
    let slice = readback.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| UiError::Readback(e.to_string()))?;
    rx.recv()
        .map_err(|e| UiError::Readback(e.to_string()))?
        .map_err(|e| UiError::Readback(e.to_string()))?;
    let mut pixels = Vec::with_capacity((row * height) as usize);
    {
        let mapped = slice
            .get_mapped_range()
            .map_err(|e| UiError::Readback(e.to_string()))?;
        for y in 0..height as usize {
            let start = y * padded as usize;
            pixels.extend_from_slice(&mapped[start..start + row as usize]);
        }
    }
    readback.unmap();

    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&pixels)?;
    }
    Ok(Snapshot {
        png,
        adapter: format!("{} ({:?})", info.name, info.backend),
        font_family: text.family().to_owned(),
    })
}
