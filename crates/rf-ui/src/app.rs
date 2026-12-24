//! 窗口、输入与事件循环（winit）。桌面与移动平台共用。
//!
//! - 鼠标：悬停高亮；按下与松开落在同一区域才算点击。
//! - 滚轮与触控板：滚动内容区。
//! - 触摸：轻点等同点击；移动超过阈值后变为滚动，不触发点击。
//! - 键盘：输入框获得焦点时编辑其内容；终端获得焦点时按键交给插件。Command 组合键留给系统。
//! - 插件有新内容时通过唤醒事件立即刷新，不轮询。
//! - Android 进入后台时释放窗口与 GPU 资源，回到前台时重建。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rf_ui_core::{
    Action, AppState, Block, Key, KeyInput, Modifiers, OrbStatus, PageId, PlatformExtraEvent,
    RemoteOverlay, UiHost, UiRuntimeConfig, UiShortcut, VideoInput, View,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent};
use winit::event::{Ime, KeyEvent, StartCause};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{Key as WinitKey, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::monitor::MonitorHandle;
#[cfg(not(target_os = "macos"))]
use winit::window::Fullscreen;
use winit::window::{
    CursorIcon, Icon, ResizeDirection, Theme as WinitTheme, Window, WindowId, WindowLevel,
};

use crate::UiError;
use crate::orb::OrbCommand;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use crate::orb::{DesktopOrb, ORB_TITLE};
#[cfg(any(target_os = "android", target_os = "ios"))]
use crate::orb::InAppOrb;
use crate::render::{RenderTarget, Renderer};
use crate::scene::{self, DragArea, Focus, Frame, Hit, Rect, VideoArea};
use crate::text::TextEngine;
use crate::theme::{Theme, ThemeMode};
use crate::watchdog::{LastEvent, Phase, WatchdogHandle};

/// 手机/平板触摸移动超过该逻辑距离后视为滚动。
const TOUCH_SLOP: f32 = 12.0;
/// XR 头显（手柄射线 / 隔空手势捏合）防抖滚动阈值。
const HEADSET_TOUCH_SLOP: f32 = 22.0;
/// 远程桌面触摸：超过该逻辑距离进入左键拖动或触控板滑动。
const VIDEO_DRAG_SLOP: f32 = 10.0;
/// XR 头显远程桌面射线防抖阈值：避免扣动扳机微抖把点击误判为拖动。
const HEADSET_VIDEO_DRAG_SLOP: f32 = 18.0;
/// 触控板模式下双击按住拖动的双击最大间隔。
const TRACKPAD_DOUBLE_TAP: Duration = Duration::from_millis(300);
/// 远程桌面双指轻点最长持续时间（短于该时间且移动极小视为快捷右键）。
const VIDEO_TWO_FINGER_TAP: Duration = Duration::from_millis(320);
/// 滚轮一行对应的逻辑像素。
const WHEEL_LINE: f32 = 48.0;
/// 取不到帧时的重试间隔。
const RETRY_DELAY: Duration = Duration::from_millis(250);
/// 交换链过期/重建后的退避重试间隔（避免在 `Outdated`/`Suboptimal` 时紧密 `request_redraw` 饿死事件循环）。
const RECONFIGURE_DELAY: Duration = Duration::from_millis(32);
/// 空闲轮询间隔（所有网络包与插件变化均通过 Waker 毫秒级唤醒，空闲仅需低频驱动定时器）。
const TICK_INTERVAL: Duration = Duration::from_millis(200);
/// 高频网络/键鼠唤醒时，限制 `host.view(page)` 全量视图比对最高约 60Hz（`host.tick` 仍零延迟执行）。
const VIEW_SYNC_INTERVAL: Duration = Duration::from_millis(16);
/// 远程无缝切屏叠加窗隐藏超过该时长后释放其 GPU 视频纹理，归还显存（保留 2 分钟使来回越边零黑框零延迟）。
const OVERLAY_VRAM_TTL: Duration = Duration::from_secs(120);
/// 远程无缝切屏叠加窗标题（供 macOS/Windows 平台后端在主线程定位窗口并提升层级）。
const OVERLAY_TITLE: &str = "RustFlows 远程无缝切屏";

fn window_is_fullscreen(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::WindowExtMacOS;
        window.simple_fullscreen() || window.fullscreen().is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        window.fullscreen().is_some()
    }
}

/// 插件或平台生命周期通过唤醒器发出的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    /// 插件状态或网络事件更新（允许合并去重）。
    Host,
    /// Android `NativeActivity.onDestroy` 立即退出请求（绝不合并丢弃）。
    Destroy,
}

struct Gfx {
    window: Arc<Window>,
    instance: wgpu::Instance,
    #[allow(dead_code)]
    adapter: wgpu::Adapter,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Renderer,
    /// Windows 最小化时会发出 `Resized(0, 0)`；此时跳过 `configure` 与渲染，避免 DX12/Vulkan 校验失败退出。
    minimized: bool,
    /// 窗口被完全遮挡或隐藏时跳过渲染与重试。
    occluded: bool,
    /// 延迟到 `RedrawRequested` 再执行 `surface.configure`（绝不在 Windows `WM_SIZE` 内同步调用 `ResizeBuffers`）。
    needs_configure: bool,
    /// 所选 GPU 后端与设备名（供看门狗卡顿日志记录）。
    gpu_info: String,
}

/// 独立的无边框顶置全屏叠加窗口（软件 KVM「远程无缝切屏模式」专用）：
/// 共享主窗口的 GPU Device/Queue，创建即按目标显示器尺寸定位、先绘制首帧再显示、隐藏时不退全屏，
/// 彻底杜绝进出切屏瞬间的黑框闪烁，并全程隐藏本机光标以消除双光标。
struct OverlayGfx {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    visible: bool,
    needs_configure: bool,
    #[cfg(not(target_os = "macos"))]
    monitor_rect: Option<(i32, i32, u32, u32)>,
}

impl OverlayGfx {
    fn new(
        event_loop: &ActiveEventLoop,
        main: &Gfx,
        monitor: Option<MonitorHandle>,
    ) -> Result<Self, UiError> {
        let monitor_rect = monitor.as_ref().map(|m| {
            let p = m.position();
            let s = m.size();
            (p.x, p.y, s.width.max(1), s.height.max(1))
        });
        let mut attributes = Window::default_attributes()
            .with_title(OVERLAY_TITLE)
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_visible(false);
        if let Some((x, y, w, h)) = monitor_rect {
            attributes = attributes
                .with_position(PhysicalPosition::new(x, y))
                .with_inner_size(PhysicalSize::new(w, h));
        }
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            // 不使用 WS_EX_NOREDIRECTIONBITMAP：wgpu 的 DX12/Vulkan 后端使用 CreateSwapChainForHwnd，
            // 附加 NOREDIRECTIONBITMAP 会导致 DWM 跳过合成使叠加窗完全不可见。
            attributes = attributes.with_skip_taskbar(true).with_active(false);
        }
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            // macOS 层级与跨全屏 Space 行为由 rf-sys-mac 的 configure_overlay_window 精确控制
            // （NSScreenSaverWindowLevel + CanJoinAllSpaces | FullScreenAuxiliary），
            // 不使用 with_borderless_game 以免 winit 改写 presentationOptions 与菜单栏抢层级。
            attributes = attributes.with_has_shadow(false);
        }
        let window = Arc::new(event_loop.create_window(attributes)?);
        window.set_cursor_visible(false);
        let surface = main.instance.create_surface(window.clone())?;
        let size = window.inner_size();
        let (init_w, init_h) = if size.width > 0 && size.height > 0 {
            (size.width, size.height)
        } else if let Some((_, _, w, h)) = monitor_rect {
            (w, h)
        } else {
            (1, 1)
        };
        let mut config = main.config.clone();
        config.width = init_w;
        config.height = init_h;
        surface.configure(&main.device, &config);
        let renderer = Renderer::new(&main.device, &main.queue, main.config.format);
        Ok(Self {
            window,
            surface,
            config,
            renderer,
            visible: false,
            needs_configure: false,
            #[cfg(not(target_os = "macos"))]
            monitor_rect,
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn sync_monitor(&mut self, monitor: Option<&MonitorHandle>, device: &wgpu::Device) {
        let Some(m) = monitor else {
            return;
        };
        let p = m.position();
        let s = m.size();
        let rect = (p.x, p.y, s.width.max(1), s.height.max(1));
        if self.monitor_rect == Some(rect) {
            return;
        }
        self.monitor_rect = Some(rect);
        self.window.set_outer_position(PhysicalPosition::new(rect.0, rect.1));
        let _ = self
            .window
            .request_inner_size(PhysicalSize::new(rect.2, rect.3));
        self.resize(device, PhysicalSize::new(rect.2, rect.3));
    }

    fn note_resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        if self.config.width != size.width || self.config.height != size.height {
            self.config.width = size.width;
            self.config.height = size.height;
            self.needs_configure = true;
        }
    }

    fn resize(&mut self, device: &wgpu::Device, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        if !self.needs_configure
            && self.config.width == size.width
            && self.config.height == size.height
        {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.needs_configure = false;
        self.surface.configure(device, &self.config);
    }
}

/// 解码编译期嵌入的透明双样条图标（`assets/icon.png`）供桌面窗口标题栏与任务栏使用。
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn load_window_icon() -> Option<Icon> {
    const ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    buf.truncate(info.buffer_size());
    Icon::from_rgba(buf, info.width, info.height).ok()
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn load_window_icon() -> Option<Icon> {
    None
}

impl Gfx {
    fn new(event_loop: &ActiveEventLoop, start_hidden: bool) -> Result<Self, UiError> {
        let icon = load_window_icon();
        #[allow(unused_mut)]
        let mut attributes = Window::default_attributes()
            .with_title("RustFlows")
            .with_inner_size(LogicalSize::new(1180.0, 760.0))
            .with_min_inner_size(LogicalSize::new(420.0, 560.0))
            .with_window_icon(icon.clone());
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            // 先以隐藏态创建窗口，待 wgpu 交换链、字体图集与首帧画面提交后再显示，
            // 避免 Windows 启动时先闪出空白 GDI 白屏与底部未初始化的黑色交换链区域。
            let _ = start_hidden;
            attributes = attributes.with_visible(false);
        }
        #[cfg(target_os = "linux")]
        if start_hidden {
            attributes = attributes.with_visible(false);
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        let _ = start_hidden;
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes.with_taskbar_icon(icon);
        }
        let window = Arc::new(event_loop.create_window(attributes)?);
        let init_backend = |backends: Option<wgpu::Backends>| -> Result<
            (
                wgpu::Instance,
                wgpu::Surface<'static>,
                wgpu::Adapter,
                wgpu::Device,
                wgpu::Queue,
            ),
            UiError,
        > {
            let mut instance_desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
                event_loop.owned_display_handle(),
            ));
            if let Some(b) = backends {
                instance_desc.backends = b;
            }
            // 避免 DX12 在窗口最小化/遮挡/缩放时于 `acquire_texture` 的 FrameLatencyWaitableObject 上卡住 1 秒。
            instance_desc.backend_options.dx12.latency_waitable_object =
                wgpu::Dx12UseFrameLatencyWaitableObject::None;
            let instance = wgpu::Instance::new(instance_desc);
            let surface = instance.create_surface(window.clone())?;
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    force_fallback_adapter: false,
                    compatible_surface: Some(&surface),
                    // 只在 GPU 对不可信内容开放时需要（防指纹），本程序不需要。
                    apply_limit_buckets: false,
                }))?;
            let (device, queue) =
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    label: Some("rf-ui"),
                    // 兼容只支持 GLES 的 Android 设备。
                    required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                        .using_resolution(adapter.limits()),
                    ..Default::default()
                }))?;
            Ok((instance, surface, adapter, device, queue))
        };
        // Windows 双显卡笔记本（如 Intel Iris Xe + NVIDIA Optimus）上，wgpu 默认 `Backends::PRIMARY`
        // 会把 Vulkan 排在 DX12 之前，不仅在启动时唤醒独显加载 Vulkan ICD 造成 3~6 秒卡顿，还会在
        // `vkCreateWin32SurfaceKHR` 挂钩 HWND 窗口过程后于点击最小化时在 `DefWindowProcW` 死锁。
        // 因此 Windows 默认独占初始化 DX12（绝不向 HWND 创建 Vulkan Surface），仅在 DX12 不可用或
        // 用户显式设置 `WGPU_BACKEND` 时回退默认后端。
        #[cfg(target_os = "windows")]
        let (instance, surface, adapter, device, queue) =
            if let Some(env_backends) = wgpu::Backends::from_env() {
                init_backend(Some(env_backends))?
            } else {
                match init_backend(Some(wgpu::Backends::DX12)) {
                    Ok(ok) => ok,
                    Err(_) => init_backend(None)?,
                }
            };
        #[cfg(target_os = "android")]
        let (instance, surface, adapter, device, queue) =
            if let Some(env_backends) = wgpu::Backends::from_env() {
                init_backend(Some(env_backends))?
            } else {
                // Android / Meta Quest / PICO 优先独占初始化 Vulkan，不支持或驱动异常时自动回退 OpenGL ES。
                match init_backend(Some(wgpu::Backends::VULKAN)) {
                    Ok(ok) => ok,
                    Err(_) => match init_backend(Some(wgpu::Backends::GL)) {
                        Ok(ok) => ok,
                        Err(_) => init_backend(None)?,
                    },
                }
            };
        #[cfg(not(any(target_os = "windows", target_os = "android")))]
        let (instance, surface, adapter, device, queue) = init_backend(None)?;
        let adapter_info = adapter.get_info();
        let gpu_info = format!("{:?}:{}", adapter_info.backend, adapter_info.name);
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or(UiError::NoSurfaceFormat)?;
        // Windows DX12 下优先采用 Mailbox（`Present(0, 0)` 非阻塞翻转，无撕裂且由事件驱动不会空转 CPU），
        // 避免窗口最小化/遮挡过渡期 `Present(1, 0)` 等待 VBlank 挂起。
        let present_mode = if cfg!(target_os = "windows")
            && adapter_info.backend == wgpu::Backend::Dx12
            && caps.present_modes.contains(&wgpu::PresentMode::Mailbox)
        {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::AutoVsync
        };
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
                wgpu::CompositeAlphaMode::Opaque
            } else {
                caps.alpha_modes
                    .first()
                    .copied()
                    .unwrap_or(wgpu::CompositeAlphaMode::Auto)
            },
            view_formats: Vec::new(),
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let minimized =
            size.width == 0 || size.height == 0 || window.is_minimized() == Some(true);
        if !minimized {
            surface.configure(&device, &config);
        }
        let renderer = Renderer::new(&device, &queue, format);
        Ok(Self {
            window,
            instance,
            adapter,
            surface,
            config,
            device,
            queue,
            renderer,
            minimized,
            occluded: false,
            needs_configure: minimized,
            gpu_info,
        })
    }

    fn is_drawable(&self) -> bool {
        if self.minimized
            || self.window.is_minimized() == Some(true)
            || self.window.is_visible() == Some(false)
        {
            return false;
        }
        // macOS `windowDidChangeOcclusionState:` 在隐藏创建/切 Space/唤醒后可能漏发 `Occluded(false)`，
        // 导致窗口长期停留在旧帧；Metal 本身已通过 `CurrentSurfaceTexture::Occluded` 安全处理遮挡。
        #[cfg(not(target_os = "macos"))]
        if self.occluded {
            return false;
        }
        let s = self.window.inner_size();
        s.width > 0 && s.height > 0
    }

    /// 仅记录尺寸变化并标记延迟重配：绝不在 Windows `WM_SIZE` 回调中同步调用 `surface.configure()`
    /// （其内部会执行 `WaitForSingleObject(INFINITE)` 与 `IDXGISwapChain::ResizeBuffers`）。
    fn note_resize(&mut self, size: PhysicalSize<u32>) -> bool {
        if size.width == 0 || size.height == 0 || self.window.is_minimized() == Some(true) {
            self.minimized = true;
            return false;
        }
        let changed = self.minimized
            || self.needs_configure
            || self.config.width != size.width
            || self.config.height != size.height;
        self.minimized = false;
        if changed {
            self.needs_configure = true;
        }
        changed
    }
}

struct TouchState {
    id: u64,
    start: PhysicalPosition<f64>,
    last: PhysicalPosition<f64>,
    scrolling: bool,
}

/// 远程桌面画面上的单指/双指多点触控与 XR 手势状态：
/// - 单指轻点：左键点击；单指拖动：左键拖选；单指静止长按 450ms：右键点击；
/// - 双指拖动：平滑滚轮滚动；双指轻点：快捷右键点击。
struct VideoTouchState {
    page: PageId,
    trackpad: bool,
    primary_id: u64,
    primary_start: PhysicalPosition<f64>,
    primary_last: PhysicalPosition<f64>,
    started_at: Instant,
    dragging: bool,
    trackpad_moved: bool,
    double_tap_drag_ready: bool,
    right_clicked: bool,
    secondary_id: Option<u64>,
    secondary_start: Option<PhysicalPosition<f64>>,
    secondary_last: Option<PhysicalPosition<f64>>,
    two_finger_moved: bool,
}

pub(crate) struct App {
    host: Box<dyn UiHost>,
    product: String,
    version: String,
    state: AppState,
    text: TextEngine,
    gfx: Option<Gfx>,
    overlay_gfx: Option<OverlayGfx>,
    overlay: Option<RemoteOverlay>,
    overlay_hidden_since: Option<Instant>,
    overlay_reordered_at: Option<Instant>,
    /// 纯净全屏或无边框浮窗下，鼠标移到顶部边缘时临时浮现的控制胶囊是否展开。
    fs_drawer_open: bool,
    /// 无边框按远端屏幕比例贴合的浮窗模式（零侧栏、零程序边框与黑边）。
    float_window: bool,
    /// 浮窗模式当前是否置顶（默认开启，可在悬浮胶囊一键切换）。
    float_always_on_top: bool,
    /// 进入无边框浮窗前的主窗口位置与尺寸，退出浮窗时原样恢复。
    saved_window_geometry: Option<(Option<PhysicalPosition<i32>>, PhysicalSize<u32>)>,
    /// 浮窗模式下最近一次自适应贴合所依据的远端视频尺寸（用于旋转横竖屏时自动重算浮窗比例）。
    last_float_video_dims: Option<(u32, u32)>,
    theme_mode: ThemeMode,
    system_dark: bool,
    toast: Option<(String, Instant)>,
    scroll: f32,
    max_scroll: f32,
    cursor: Option<PhysicalPosition<f64>>,
    hover: Option<Action>,
    pressed: Option<Action>,
    touch: Option<TouchState>,
    hits: Vec<Hit>,
    focus_areas: Vec<(Rect, Focus)>,
    drag_areas: Vec<DragArea>,
    video_areas: Vec<VideoArea>,
    /// 在视频画面上按下、尚未松开的鼠标按钮（位 0 为左键）。
    video_buttons: u8,
    /// 正在视频画面上的单指/双指触摸手势状态。
    video_touch: Option<VideoTouchState>,
    /// 虚拟触控板模式下的远端光标归一化位置（0..=1），切换模式或松手后持续记住位置。
    trackpad_cursor: (f64, f64),
    /// 触控板模式上次轻点时间（用于识别双击按住拖动）。
    last_trackpad_tap: Option<Instant>,
    /// 正在拖动的分组与上一次指针位置。
    dragging: Option<(DragArea, PhysicalPosition<f64>, Option<u64>)>,
    focus: Option<Focus>,
    /// 当前焦点输入框的光标字符位置与全选状态。
    field_caret: usize,
    field_select_all: bool,
    /// 当前窗口是否处于系统前台焦点（失焦时释放远端按键，悬停不抢占远端指针）。
    window_focused: bool,
    /// 上一次提交给系统的鼠标手型（避免重复调用系统 API）。
    cursor_icon: CursorIcon,
    /// 本机窗口光标当前是否可见（远程桌面可交互画面上自动隐藏，彻底杜绝双光标）。
    cursor_visible: bool,
    /// 用户主动取消了焦点：在切换页面之前不再自动聚焦。
    blurred: bool,
    modifiers: ModifiersState,
    last_view: View,
    /// `tick_host()` 刚构建且尚未被 `redraw()` 消费的页面视图，避免同一帧内重复调用两次 `host.view()`。
    pending_view: Option<(PageId, View)>,
    /// 上一个按键事件已输入的文字。同一次按键的输入法提交与之相同时跳过，避免重复输入。
    last_key_text: Option<String>,
    /// 上一个输入法提交的文字。紧随其后的按键事件文字与之相同时跳过。
    last_commit: Option<String>,
    terminal_size_sent: Option<(PageId, u16, u16)>,
    retry_at: Option<Instant>,
    clock_start: Instant,
    /// 启动默认放大倍数（头显等需要更大的点击目标）。
    base_zoom: f32,
    /// 当前生效的界面放大倍数（支持运行时动态调节）。
    pub(crate) zoom: f32,
    /// 插件下发的运行时可调 UI/XR 属性（缩放、防抖、灵敏度、滚轮倍率、长按、悬浮球与后台策略）。
    runtime_cfg: UiRuntimeConfig,
    /// 主窗口当前是否处于前台可见态（支持后台静默开启与关闭隐藏到后台）。
    main_visible: bool,
    /// 最近一次同步的悬浮球运行状态摘要。
    orb_status: OrbStatus,
    /// 桌面端独立透明置顶悬浮球窗口（macOS / Windows / Linux）。
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    desktop_orb: Option<DesktopOrb>,
    /// 移动与 XR 端应用内贴边悬浮球（Android / Meta Quest / iOS）。
    #[cfg(any(target_os = "android", target_os = "ios"))]
    mobile_orb: InAppOrb,
    wake_pending: Arc<AtomicBool>,
    next_tick: Instant,
    last_view_sync: Option<Instant>,
    view_dirty: bool,
    destroy_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    host_stopped: bool,
    watchdog: WatchdogHandle,
    pub(crate) error: Option<UiError>,
}

impl App {
    pub(crate) fn new(
        host: Box<dyn UiHost>,
        wake_pending: Arc<AtomicBool>,
        watchdog: WatchdogHandle,
    ) -> Self {
        let state = AppState::new(host.as_ref());
        let init_cfg = host.runtime_config();
        let now = Instant::now();
        Self {
            product: host.product(),
            version: host.version(),
            host,
            state,
            text: TextEngine::new(),
            gfx: None,
            overlay_gfx: None,
            overlay: None,
            overlay_hidden_since: None,
            overlay_reordered_at: None,
            fs_drawer_open: false,
            float_window: false,
            float_always_on_top: true,
            saved_window_geometry: None,
            last_float_video_dims: None,
            theme_mode: ThemeMode::System,
            system_dark: true,
            toast: None,
            scroll: 0.0,
            max_scroll: 0.0,
            cursor: None,
            hover: None,
            pressed: None,
            touch: None,
            hits: Vec::new(),
            focus_areas: Vec::new(),
            drag_areas: Vec::new(),
            video_areas: Vec::new(),
            video_buttons: 0,
            video_touch: None,
            trackpad_cursor: (0.5, 0.5),
            last_trackpad_tap: None,
            dragging: None,
            focus: None,
            field_caret: 0,
            field_select_all: false,
            window_focused: true,
            cursor_icon: CursorIcon::Default,
            cursor_visible: true,
            blurred: false,
            modifiers: ModifiersState::empty(),
            last_view: View::new(),
            pending_view: None,
            last_key_text: None,
            last_commit: None,
            terminal_size_sent: None,
            retry_at: None,
            clock_start: now,
            base_zoom: 1.0,
            zoom: 1.0,
            runtime_cfg: init_cfg,
            main_visible: !init_cfg.start_silent,
            orb_status: OrbStatus::default(),
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            desktop_orb: None,
            #[cfg(any(target_os = "android", target_os = "ios"))]
            mobile_orb: InAppOrb::new(init_cfg),
            wake_pending,
            next_tick: now + TICK_INTERVAL,
            last_view_sync: None,
            view_dirty: true,
            destroy_check: None,
            host_stopped: false,
            watchdog,
            error: None,
        }
    }

    pub(crate) fn set_destroy_check(
        &mut self,
        check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        self.destroy_check = check;
    }

    fn destroy_requested(&self) -> bool {
        self.destroy_check.as_ref().is_some_and(|f| f())
    }

    /// 立即释放全部 GPU 表面、焦点状态并停机宿主插件（幂等，可安全重复调用）。
    pub(crate) fn teardown_host(&mut self) {
        if let Some(Focus::Video(page)) = self.focus {
            self.host.video_input(page, VideoInput::FocusLost);
        }
        self.video_buttons = 0;
        self.video_touch = None;
        self.touch = None;
        self.pressed = None;
        self.host.set_soft_keyboard(false);
        self.overlay_gfx = None;
        self.overlay = None;
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            self.desktop_orb = None;
        }
        self.gfx = None;
        if !self.host_stopped {
            self.host_stopped = true;
            self.host.stop();
        }
    }

    pub(crate) fn set_base_zoom(&mut self, zoom: f32) {
        self.base_zoom = zoom.clamp(0.5, 3.0);
        self.zoom = self
            .runtime_cfg
            .ui_zoom
            .unwrap_or(self.base_zoom)
            .clamp(0.5, 3.0);
    }

    fn show_main_window(&mut self) {
        self.main_visible = true;
        if let Some(g) = &mut self.gfx {
            g.minimized = false;
            g.occluded = false;
            g.needs_configure = true;
            g.window.set_minimized(false);
            g.window.set_visible(true);
            g.window.focus_window();
            g.window.request_redraw();
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if let Some(orb) = &self.desktop_orb {
            orb.request_redraw();
        }
    }

    fn hide_main_window(&mut self) {
        self.main_visible = false;
        if let Some(g) = &mut self.gfx {
            g.occluded = true;
            g.window.set_visible(false);
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if let Some(orb) = &self.desktop_orb {
            orb.request_redraw();
        }
    }

    fn apply_orb_command(&mut self, cmd: OrbCommand, event_loop: &ActiveEventLoop) {
        match cmd {
            OrbCommand::ToggleMainWindow => {
                if self.main_visible {
                    self.hide_main_window();
                } else {
                    self.show_main_window();
                }
            }
            OrbCommand::OpenPage(page) => {
                self.dispatch(Action::Select(page));
                self.show_main_window();
            }
            OrbCommand::RequestExit => {
                self.host.request_exit();
                event_loop.exit();
            }
            OrbCommand::MoveToBackground => {
                self.host.move_to_background();
            }
            OrbCommand::PersistPos(edge, y_pct) => {
                self.host.persist_orb_pos(edge, y_pct);
            }
        }
    }

    fn sync_orb(&mut self, event_loop: &ActiveEventLoop) {
        let next_status = self.host.orb_status();
        let status_changed = next_status != self.orb_status;
        self.orb_status = next_status;

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            let want_visible = self.runtime_cfg.floating_orb && !next_status.privacy_active;
            let monitor = self.gfx.as_ref().and_then(|g| g.window.current_monitor());
            if want_visible && self.desktop_orb.is_none()
                && let Some(g) = &self.gfx
                && let Ok(orb) = DesktopOrb::new(
                    event_loop,
                    &g.instance,
                    &g.adapter,
                    &g.device,
                    &g.queue,
                    g.config.format,
                    monitor.clone(),
                    self.runtime_cfg,
                )
            {
                self.desktop_orb = Some(orb);
                self.host.configure_orb_window(ORB_TITLE, false);
            }
            if let Some(orb) = &mut self.desktop_orb {
                orb.apply_config(self.runtime_cfg, monitor.as_ref());
                let toggled = orb.set_visible(want_visible, monitor.as_ref());
                if toggled && want_visible {
                    self.host.configure_orb_window(ORB_TITLE, true);
                } else if status_changed && want_visible {
                    orb.request_redraw();
                }
            }
        }

        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let _ = event_loop;
            self.mobile_orb.apply_config(self.runtime_cfg);
            if status_changed {
                self.request_redraw();
            }
        }
    }

    fn request_redraw(&mut self) {
        self.pending_view = None;
        self.last_view_sync = None;
        self.view_dirty = false;
        if let Some(g) = &self.gfx
            && g.is_drawable()
        {
            g.window.request_redraw();
        }
    }

    fn scale(&self) -> f32 {
        self.gfx
            .as_ref()
            .map(|g| g.window.scale_factor() as f32)
            .unwrap_or(1.0)
            * self.zoom
    }

    fn hit_at(&self, p: PhysicalPosition<f64>) -> Option<Action> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.hits
            .iter()
            .rev()
            .find(|h| h.rect.contains(x, y))
            .map(|h| h.action)
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_millis(2800)));
        self.request_redraw();
    }

    fn effective_dark(&self) -> bool {
        self.theme_mode.resolve_dark(self.system_dark)
    }

    /// 将当前配色模式同步到系统原生窗口标题栏（macOS / Windows 深浅标题栏与内容区严格一致）。
    fn sync_window_theme(&self) {
        if let Some(g) = &self.gfx {
            let target = match self.theme_mode {
                ThemeMode::System => None,
                ThemeMode::Dark => Some(WinitTheme::Dark),
                ThemeMode::Light => Some(WinitTheme::Light),
            };
            g.window.set_theme(target);
        }
    }

    fn sync_overlay(&mut self, event_loop: &ActiveEventLoop) {
        let _guard = self.watchdog.enter(Phase::SyncOverlay);
        let next = self.host.remote_overlay();
        let changed = self
            .overlay
            .as_ref()
            .map(|o| (o.seq, o.width, o.height, o.banner.as_str(), o.cursor_norm))
            != next
                .as_ref()
                .map(|o| (o.seq, o.width, o.height, o.banner.as_str(), o.cursor_norm));
        match next {
            Some(ov) => {
                self.overlay_hidden_since = None;
                let monitor = self
                    .gfx
                    .as_ref()
                    .and_then(|g| g.window.current_monitor())
                    .or_else(|| event_loop.primary_monitor());
                if self.overlay_gfx.is_none()
                    && let Some(main) = &self.gfx
                    && let Ok(og) = OverlayGfx::new(event_loop, main, monitor.clone())
                {
                    self.overlay_gfx = Some(og);
                    self.host.configure_overlay_window(OVERLAY_TITLE, false);
                }
                let has_frame = ov.width > 0 && ov.height > 0;
                self.overlay = Some(ov);
                // 首帧尚未解码完成前绝不显示叠加窗，彻底避免弹出“正在切入”纯黑屏或黑框。
                if !has_frame {
                    return;
                }
                let need_show = self.overlay_gfx.as_ref().is_some_and(|og| !og.visible);
                if need_show {
                    if let (Some(main), Some(og)) = (&self.gfx, &mut self.overlay_gfx) {
                        #[cfg(not(target_os = "macos"))]
                        {
                            og.sync_monitor(monitor.as_ref(), &main.device);
                            og.window.set_window_level(WindowLevel::AlwaysOnTop);
                        }
                        #[cfg(target_os = "macos")]
                        let _ = main;
                        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                        {
                            og.window.set_fullscreen(Some(Fullscreen::Borderless(monitor)));
                        }
                        og.window.set_cursor_visible(false);
                    }
                    // 显示前先在平台层升至最高层级并铺满鼠标所在屏（macOS 避免被菜单栏裁剪或留在旧 Space）。
                    self.host.configure_overlay_window(OVERLAY_TITLE, false);
                    // 隐藏状态下先向交换链渲染并提交首帧远端画面，再把窗口置为可见，降低闪烁。
                    let _ = self.render_overlay_now(true);
                    if let Some(og) = &mut self.overlay_gfx {
                        og.window.set_visible(true);
                        og.window.set_cursor_visible(false);
                        og.visible = true;
                    }
                    self.overlay_reordered_at = Some(Instant::now());
                    self.host.configure_overlay_window(OVERLAY_TITLE, true);
                    if let Some(og) = &self.overlay_gfx {
                        // 显示后始终补刷一帧到可见交换链，确保 Metal / DX12 在窗口刚可见时立即出图。
                        og.window.request_redraw();
                    }
                } else if changed
                    && let Some(og) = &self.overlay_gfx
                {
                    og.window.request_redraw();
                }
            }
            None => {
                self.overlay = None;
                let mut just_hidden = false;
                if let Some(og) = &mut self.overlay_gfx {
                    if og.visible {
                        // 关键：先隐藏窗口再恢复光标与全屏态，避免窗口缩小成黑框闪现。
                        og.window.set_visible(false);
                        og.window.set_cursor_visible(true);
                        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                        {
                            og.window.set_fullscreen(None);
                        }
                        og.visible = false;
                        just_hidden = true;
                        self.overlay_hidden_since = Some(Instant::now());
                    } else if self
                        .overlay_hidden_since
                        .is_some_and(|t| t.elapsed() >= OVERLAY_VRAM_TTL)
                    {
                        og.renderer.clear_images();
                        self.overlay_hidden_since = None;
                    }
                }
                if just_hidden {
                    self.request_redraw();
                }
            }
        }
    }

    fn render_overlay_now(&mut self, allow_hidden: bool) -> bool {
        let (Some(main), Some(og), Some(ov)) =
            (&self.gfx, &mut self.overlay_gfx, &self.overlay)
        else {
            return false;
        };
        if !allow_hidden && !og.visible {
            return false;
        }
        if ov.width == 0 || ov.height == 0 {
            return false;
        }
        let cur = og.window.inner_size();
        if cur.width > 0 && cur.height > 0 {
            og.resize(&main.device, cur);
        } else if og.config.width == 0 || og.config.height == 0 {
            return false;
        }
        let scale = og.window.scale_factor() as f32 * self.zoom;
        let scene = scene::build_overlay(
            ov,
            og.config.width as f32,
            og.config.height as f32,
            scale,
            &mut self.text,
        );
        let surface_texture = match og.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
                og.needs_configure = true;
                return false;
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                if let Ok(surface) = main.instance.create_surface(og.window.clone()) {
                    og.surface = surface;
                    og.needs_configure = true;
                }
                return false;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => return false,
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let _ = og.renderer.render(
            &main.device,
            &main.queue,
            RenderTarget {
                view: &view,
                width: og.config.width,
                height: og.config.height,
            },
            &scene,
            &mut self.text,
        );
        og.window.pre_present_notify();
        main.queue.present(surface_texture);
        true
    }

    fn dispatch(&mut self, action: Action) {
        if action == Action::ToggleTheme {
            self.theme_mode = self.theme_mode.next();
            self.sync_window_theme();
            let dark = self.effective_dark();
            self.show_toast(self.theme_mode.toast(dark));
            return;
        }
        if matches!(action, Action::Invoke(_, a) if a == rf_ui_core::TOGGLE_FULLSCREEN) {
            self.toggle_fullscreen();
            return;
        }
        if matches!(action, Action::Invoke(_, a) if a == rf_ui_core::TOGGLE_FLOAT_WINDOW) {
            self.toggle_float_window();
            return;
        }
        if matches!(action, Action::Invoke(_, a) if a == rf_ui_core::TOGGLE_FLOAT_PIN) {
            self.toggle_float_pin();
            return;
        }
        if matches!(action, Action::Invoke(_, a) if a == rf_ui_core::DRAG_WINDOW) {
            return;
        }
        if matches!(action, Action::Invoke(_, a) if a == rf_ui_core::SHOW_SOFT_KEYBOARD) {
            self.blurred = false;
            self.host.set_soft_keyboard(true);
            return;
        }
        if self.state.apply(action, self.host.as_mut()) {
            self.scroll = 0.0;
            self.set_focus(None);
            self.blurred = false;
        }
        if let Some(msg) = self.host.take_toast() {
            self.show_toast(msg);
        }
        self.request_redraw();
    }

    fn focus_at(&self, p: PhysicalPosition<f64>) -> Option<Focus> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.focus_areas
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, f)| *f)
    }

    fn float_resize_direction(&self, p: PhysicalPosition<f64>) -> Option<ResizeDirection> {
        if !self.float_window || !cfg!(any(target_os = "macos", target_os = "windows", target_os = "linux")) {
            return None;
        }
        if self.hit_at(p).is_some() {
            return None;
        }
        let g = self.gfx.as_ref()?;
        let scale = f64::from(self.scale().max(0.5));
        let edge = (7.0 * scale).max(6.0);
        let w = f64::from(g.config.width);
        let h = f64::from(g.config.height);
        if w < edge * 4.0 || h < edge * 4.0 {
            return None;
        }
        let left = p.x <= edge;
        let right = p.x >= w - edge;
        let top = p.y <= edge && !self.fs_drawer_open;
        let bottom = p.y >= h - edge;
        match (left, right, top, bottom) {
            (true, _, true, _) => Some(ResizeDirection::NorthWest),
            (_, true, true, _) => Some(ResizeDirection::NorthEast),
            (true, _, _, true) => Some(ResizeDirection::SouthWest),
            (_, true, _, true) => Some(ResizeDirection::SouthEast),
            (true, _, _, _) => Some(ResizeDirection::West),
            (_, true, _, _) => Some(ResizeDirection::East),
            (_, _, true, _) => Some(ResizeDirection::North),
            (_, _, _, true) => Some(ResizeDirection::South),
            _ => None,
        }
    }

    fn update_cursor_icon(&mut self) {
        let float_resize = self.cursor.and_then(|p| self.float_resize_direction(p));
        let hide_local = float_resize.is_none()
            && self.window_focused
            && self.dragging.is_none()
            && self.cursor.is_some_and(|p| {
                self.video_at(p).is_some_and(|a| a.hide_local_cursor) && self.hit_at(p).is_none()
            });
        let want_visible = !hide_local;
        if want_visible != self.cursor_visible {
            self.cursor_visible = want_visible;
            if let Some(g) = &self.gfx {
                g.window.set_cursor_visible(want_visible);
            }
        }
        let next = if self.dragging.is_some() {
            CursorIcon::Grabbing
        } else if let Some(dir) = float_resize {
            match dir {
                ResizeDirection::North => CursorIcon::NResize,
                ResizeDirection::South => CursorIcon::SResize,
                ResizeDirection::West => CursorIcon::WResize,
                ResizeDirection::East => CursorIcon::EResize,
                ResizeDirection::NorthWest => CursorIcon::NwResize,
                ResizeDirection::NorthEast => CursorIcon::NeResize,
                ResizeDirection::SouthWest => CursorIcon::SwResize,
                ResizeDirection::SouthEast => CursorIcon::SeResize,
            }
        } else if let Some(p) = self.cursor {
            if self.drag_at(p).is_some()
                || matches!(self.hit_at(p), Some(Action::Invoke(_, a)) if a == rf_ui_core::DRAG_WINDOW)
            {
                CursorIcon::Grab
            } else if matches!(self.focus_at(p), Some(Focus::Field(..))) {
                CursorIcon::Text
            } else if self.hit_at(p).is_some() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            }
        } else {
            CursorIcon::Default
        };
        if next != self.cursor_icon {
            self.cursor_icon = next;
            if let Some(g) = &self.gfx {
                g.window.set_cursor(next);
            }
        }
    }

    fn set_focus(&mut self, focus: Option<Focus>) {
        if self.focus != focus {
            if let Some(Focus::Video(page)) = self.focus {
                // 离开视频画面：让插件释放按住的键和按钮。
                self.video_buttons = 0;
                self.host.video_input(page, VideoInput::FocusLost);
            }
            self.focus = focus;
            self.field_select_all = false;
            self.field_caret = match focus {
                Some(Focus::Field(_, field)) => field_value(&self.last_view, field)
                    .map_or(0, |v| v.chars().count()),
                _ => 0,
            };
            if let Some(g) = &self.gfx {
                // 有文字输入目标时才允许输入法（中文等）；视频画面直接发送物理键。
                let text = matches!(focus, Some(Focus::Field(..) | Focus::Terminal(_)));
                g.window.set_ime_allowed(text);
                self.host.set_soft_keyboard(text);
            }
            self.request_redraw();
        }
    }

    fn video_at(&self, p: PhysicalPosition<f64>) -> Option<VideoArea> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.video_areas
            .iter()
            .find(|a| a.visible.contains(x, y))
            .copied()
    }

    /// 指针在视频画面上移动（或按住按钮拖出画面）时告知插件；后台未聚焦窗口不抢占远端指针。
    fn video_pointer(&mut self, p: PhysicalPosition<f64>) -> bool {
        if !self.window_focused && self.video_buttons == 0 {
            return false;
        }
        if self.video_buttons == 0 && self.hit_at(p).is_some() {
            return false;
        }
        let area = match (self.video_at(p), self.focus) {
            (Some(a), _) => a,
            (None, Some(Focus::Video(page))) if self.video_buttons != 0 => {
                match self.video_areas.iter().find(|a| a.page == page) {
                    Some(a) => *a,
                    None => return false,
                }
            }
            _ => return false,
        };
        let (x, y) = area.normalize(p.x as f32, p.y as f32);
        self.host
            .video_input(area.page, VideoInput::PointerMove { x, y });
        true
    }

    /// 视频画面上的鼠标按钮。返回是否已处理。
    fn video_button(&mut self, button: u8, pressed: bool) -> bool {
        let bit = 1u8 << (button - 1);
        if pressed {
            if self.cursor.is_some_and(|p| self.hit_at(p).is_some()) {
                return false;
            }
            let Some(area) = self.cursor.and_then(|p| self.video_at(p)) else {
                return false;
            };
            self.blurred = false;
            self.set_focus(Some(Focus::Video(area.page)));
            if let Some(p) = self.cursor {
                self.video_pointer(p);
            }
            self.video_buttons |= bit;
            self.host
                .video_input(area.page, VideoInput::Button { button, pressed });
            true
        } else if self.video_buttons & bit != 0 {
            self.video_buttons &= !bit;
            if let Some(Focus::Video(page)) = self.focus {
                self.host
                    .video_input(page, VideoInput::Button { button, pressed });
            }
            true
        } else {
            false
        }
    }

    /// 点击（鼠标松开或轻点）：优先触发操作，否则把焦点交给点中的目标，点空白处取消焦点。
    fn click(&mut self, at: PhysicalPosition<f64>, pressed: Option<Action>) {
        if pressed.is_some() && self.hit_at(at) == pressed {
            if let Some(action) = pressed {
                self.dispatch(action);
            }
            return;
        }
        match self.focus_at(at) {
            Some(f) => {
                self.blurred = false;
                if self.focus == Some(f) {
                    // 用户手动收起系统软键盘后再次轻点同一输入框或终端，需重新唤起软键盘。
                    if matches!(f, Focus::Field(..) | Focus::Terminal(_)) {
                        self.host.set_soft_keyboard(true);
                    }
                } else {
                    self.set_focus(Some(f));
                }
            }
            None if pressed.is_none() => {
                self.blurred = true;
                self.set_focus(None);
            }
            None => {}
        }
    }

    fn drag_at(&self, p: PhysicalPosition<f64>) -> Option<DragArea> {
        let (x, y) = (p.x as f32, p.y as f32);
        self.drag_areas
            .iter()
            .rev()
            .find(|d| d.rect.contains(x, y))
            .copied()
    }

    /// 拖动中：把物理像素位移换算成逻辑点交给插件。
    fn drag_move(&mut self, to: PhysicalPosition<f64>) {
        if let Some((area, last, _)) = &mut self.dragging {
            let scale = f64::from(area.scale.max(0.001));
            let (dx, dy) = ((to.x - last.x) / scale, (to.y - last.y) / scale);
            *last = to;
            let (page, group) = (area.page, area.group);
            self.host.arrange_drag(page, group, dx, dy);
            self.request_redraw();
        }
    }

    fn drag_end(&mut self) {
        if let Some((area, _, _)) = self.dragging.take() {
            self.host.arrange_drop(area.page, area.group);
            self.request_redraw();
        }
    }

    /// 消费平台原生软键盘/输入法、外接键鼠与 Quest 手柄桥接队列。
    fn drain_platform_input(&mut self) {
        let events = self.host.drain_platform_input();
        for input in events {
            match input {
                KeyInput::Text(text) => {
                    if self.focus.is_none()
                        && let Some(page) = self.state.current().map(|p| p.id)
                    {
                        let targets = focus_targets(page, &self.last_view);
                        if let Some(&f) = targets
                            .iter()
                            .find(|f| matches!(f, Focus::Video(_) | Focus::Terminal(_)))
                        {
                            self.focus = Some(f);
                        }
                    }
                    self.text_input(&text);
                }
                KeyInput::Key { key, mods } => self.handle_platform_key(key, mods),
            }
        }
        let extras = self.host.drain_platform_extra_events();
        if extras.is_empty() {
            return;
        }
        let ws = self.runtime_cfg.wheel_scale;
        let sens = self.runtime_cfg.trackpad_sensitivity.clamp(0.3, 4.0);
        let active_video_page = match self.focus {
            Some(Focus::Video(p)) => Some(p),
            _ => self.video_areas.first().map(|a| a.page),
        };
        for ev in extras {
            match ev {
                PlatformExtraEvent::Scroll { dx, dy } => {
                    let sdx = (dx as f32 * ws).round() as i32;
                    let sdy = (dy as f32 * ws).round() as i32;
                    if let Some(page) = active_video_page {
                        self.host
                            .video_input(page, VideoInput::Wheel { dx: sdx, dy: sdy });
                    } else if let Some(Focus::Terminal(page)) = self.focus {
                        let lines = if sdy > 0 {
                            3
                        } else if sdy < 0 {
                            -3
                        } else {
                            0
                        };
                        if lines != 0 {
                            self.host.terminal_scroll(page, lines);
                            self.request_redraw();
                        }
                    } else {
                        self.scroll_by(-sdy as f32 * self.scale());
                    }
                }
                PlatformExtraEvent::MouseButton { button, pressed } => {
                    if let Some(page) = active_video_page {
                        self.blurred = false;
                        self.set_focus(Some(Focus::Video(page)));
                        self.host
                            .video_input(page, VideoInput::Button { button, pressed });
                    }
                }
                PlatformExtraEvent::Thumbstick { x, y, right_stick } => {
                    let mode = self.runtime_cfg.thumbstick_mode;
                    let use_cursor = mode == 1 || (mode == 2 && !right_stick);
                    if use_cursor {
                        if let Some(page) = active_video_page {
                            let nx = (self.trackpad_cursor.0 + f64::from(x) * 0.018 * sens)
                                .clamp(0.0, 1.0);
                            let ny = (self.trackpad_cursor.1 + f64::from(y) * 0.018 * sens)
                                .clamp(0.0, 1.0);
                            self.trackpad_cursor = (nx, ny);
                            self.host
                                .video_input(page, VideoInput::PointerMove { x: nx, y: ny });
                            if self
                                .video_areas
                                .iter()
                                .any(|a| a.page == page && a.trackpad_mode && !a.hide_local_cursor)
                            {
                                self.request_redraw();
                            }
                        }
                    } else if let Some(page) = active_video_page {
                        let sdx = (x * 20.0 * ws).round() as i32;
                        let sdy = (-y * 30.0 * ws).round() as i32;
                        if sdx != 0 || sdy != 0 {
                            self.host
                                .video_input(page, VideoInput::Wheel { dx: sdx, dy: sdy });
                        }
                    } else {
                        self.scroll_by(y * 36.0 * self.scale());
                    }
                }
                PlatformExtraEvent::Shortcut(sc) => {
                    if sc == UiShortcut::RightClick {
                        if let Some(page) = active_video_page {
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: 2,
                                    pressed: true,
                                },
                            );
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: 2,
                                    pressed: false,
                                },
                            );
                        }
                    } else if let Some(page) = self.state.current().map(|p| p.id) {
                        self.host.platform_shortcut(page, sc);
                        if let Some(msg) = self.host.take_toast() {
                            self.show_toast(msg);
                        }
                        self.request_redraw();
                    }
                }
            }
        }
    }

    fn handle_platform_key(&mut self, key: Key, mods: Modifiers) {
        let target = self.focus.or_else(|| {
            let page = self.state.current()?.id;
            focus_targets(page, &self.last_view)
                .into_iter()
                .find(|f| matches!(f, Focus::Video(_) | Focus::Terminal(_)))
        });
        match target {
            Some(Focus::Field(page, field)) => match key {
                Key::Enter => {
                    if let Some(action) = field_submit(&self.last_view, field) {
                        self.dispatch(Action::Invoke(page, action));
                    }
                }
                Key::Backspace => {
                    let cur = field_value(&self.last_view, field).unwrap_or_default();
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                        self.host.field_changed(page, field, String::new());
                        self.request_redraw();
                    } else {
                        let chars: Vec<char> = cur.chars().collect();
                        let pos = self.field_caret.min(chars.len());
                        if pos > 0 {
                            let del_from = pos - 1;
                            let next: String = chars[..del_from]
                                .iter()
                                .chain(&chars[pos..])
                                .collect();
                            self.field_caret = del_from;
                            self.host.field_changed(page, field, next);
                            self.request_redraw();
                        }
                    }
                }
                Key::Delete => {
                    let cur = field_value(&self.last_view, field).unwrap_or_default();
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                        self.host.field_changed(page, field, String::new());
                        self.request_redraw();
                    } else {
                        let chars: Vec<char> = cur.chars().collect();
                        let pos = self.field_caret.min(chars.len());
                        if pos < chars.len() {
                            let next: String = chars[..pos]
                                .iter()
                                .chain(&chars[pos + 1..])
                                .collect();
                            self.host.field_changed(page, field, next);
                            self.request_redraw();
                        }
                    }
                }
                Key::Left => {
                    let len = field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    self.field_select_all = false;
                    self.field_caret = self.field_caret.min(len).saturating_sub(1);
                    self.request_redraw();
                }
                Key::Right => {
                    let len = field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    self.field_select_all = false;
                    self.field_caret = (self.field_caret + 1).min(len);
                    self.request_redraw();
                }
                Key::Escape => {
                    self.field_select_all = false;
                    self.blurred = true;
                    self.set_focus(None);
                }
                _ => {}
            },
            Some(Focus::Terminal(page)) => {
                self.host.key_input(page, KeyInput::Key { key, mods });
                self.request_redraw();
            }
            Some(Focus::Video(page)) => {
                let usage = match key {
                    Key::Enter => Some(0x28),
                    Key::Escape => Some(0x29),
                    Key::Backspace => Some(0x2A),
                    Key::Tab => Some(0x2B),
                    Key::Delete => Some(0x4C),
                    Key::Right => Some(0x4F),
                    Key::Left => Some(0x50),
                    Key::Down => Some(0x51),
                    Key::Up => Some(0x52),
                    _ => None,
                };
                if let Some(usage) = usage {
                    self.host
                        .video_input(page, VideoInput::Key { usage, pressed: true });
                    self.host
                        .video_input(page, VideoInput::Key { usage, pressed: false });
                }
            }
            None => {}
        }
    }

    /// 驱动插件；仅在窗口可见且未被全屏无缝切屏覆盖、且当前页面内容变化时重绘。
    fn tick_host(&mut self, force_view: bool) {
        self.drain_platform_input();
        let elapsed = self.clock_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        {
            let _guard = self.watchdog.enter(Phase::TickHost);
            self.host.tick(elapsed);
        }
        let next_cfg = self.host.runtime_config();
        if next_cfg != self.runtime_cfg {
            self.runtime_cfg = next_cfg;
            let next_zoom = next_cfg.ui_zoom.unwrap_or(self.base_zoom).clamp(0.5, 3.0);
            if (next_zoom - self.zoom).abs() > 0.001 {
                self.zoom = next_zoom;
                self.request_redraw();
            }
        }
        let overlay_covering = self.overlay_gfx.as_ref().is_some_and(|og| og.visible);
        let visible = !overlay_covering && self.gfx.as_ref().is_some_and(Gfx::is_drawable);
        if visible
            && let Some(page) = self.state.current().map(|p| p.id)
        {
            let due = force_view
                || self
                    .last_view_sync
                    .is_none_or(|t| t.elapsed() >= VIEW_SYNC_INTERVAL);
            if due {
                self.last_view_sync = Some(Instant::now());
                self.view_dirty = false;
                let after = {
                    let _guard = self.watchdog.enter(Phase::HostView);
                    self.host.view(page)
                };
                if after != self.last_view {
                    self.request_redraw();
                    self.last_view_sync = Some(Instant::now());
                    self.pending_view = Some((page, after));
                }
            } else {
                self.view_dirty = true;
            }
        }
        if let Some(msg) = self.host.take_toast() {
            self.show_toast(msg);
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, exp)| Instant::now() >= *exp)
        {
            self.toast = None;
            self.request_redraw();
        }
        if self.host.take_focus_request() {
            self.show_main_window();
        }
        if let Some(wanted) = self.host.attention() {
            self.dispatch(Action::Select(wanted));
            self.show_main_window();
            if let Some(g) = &self.gfx {
                g.window
                    .request_user_attention(Some(winit::window::UserAttentionType::Critical));
            }
        }
    }

    /// 按键事件带来的文字。
    fn key_text(&mut self, text: &str) {
        let duplicate = self.last_commit.take().is_some_and(|c| c == text);
        if duplicate {
            return;
        }
        self.last_key_text = Some(text.to_owned());
        self.text_input(text);
    }

    /// 输入法提交的文字。
    fn ime_commit(&mut self, text: &str) {
        let duplicate = self.last_key_text.take().is_some_and(|k| k == text);
        if duplicate {
            return;
        }
        self.last_commit = Some(text.to_owned());
        self.text_input(text);
    }

    /// 文字输入（按键文字或输入法提交）。
    fn text_input(&mut self, text: &str) {
        match self.focus {
            Some(Focus::Field(page, field)) => {
                let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    let inserted = clean.chars().count();
                    let next = if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = inserted;
                        clean
                    } else {
                        let cur = field_value(&self.last_view, field).unwrap_or_default();
                        let len = cur.chars().count();
                        let pos = self.field_caret.min(len);
                        let (a, b) = split_at_char(&cur, pos);
                        self.field_caret = pos + inserted;
                        format!("{a}{clean}{b}")
                    };
                    self.host.field_changed(page, field, next);
                    self.request_redraw();
                }
            }
            Some(Focus::Terminal(page)) => {
                self.host.key_input(page, KeyInput::Text(text.to_owned()));
            }
            Some(Focus::Video(page)) if !text.is_empty() => {
                self.host
                    .video_input(page, VideoInput::Text(text.to_owned()));
            }
            Some(Focus::Video(_)) | None => {}
        }
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(Focus::Video(page)) = self.focus {
            self.host.video_input(page, VideoInput::FocusLost);
        }
        self.fs_drawer_open = false;
        // 从无边框浮窗直接切入全屏时，先恢复正常窗口属性，以便退出全屏后能 cleanly 回到原窗口。
        if self.float_window {
            self.float_window = false;
            self.last_float_video_dims = None;
            if let Some(g) = &self.gfx {
                g.window.set_window_level(WindowLevel::Normal);
                g.window.set_decorations(true);
                g.window
                    .set_min_inner_size(Some(LogicalSize::new(420.0, 560.0)));
            }
        }
        if let Some(gfx) = &self.gfx {
            let is_fs = window_is_fullscreen(&gfx.window);
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::WindowExtMacOS;
                // macOS 优先使用同桌面无动画简单全屏：零切换延迟、不切独立 Space、无系统菜单栏滑落遮挡。
                if gfx.window.fullscreen().is_some() {
                    gfx.window.set_fullscreen(None);
                } else {
                    gfx.window.set_simple_fullscreen(!is_fs);
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let next = if is_fs {
                    None
                } else {
                    Some(Fullscreen::Borderless(None))
                };
                gfx.window.set_fullscreen(next);
            }
            if is_fs
                && let Some((pos, size)) = self.saved_window_geometry.take()
            {
                let _ = gfx.window.request_inner_size(size);
                if let Some(p) = pos {
                    gfx.window.set_outer_position(p);
                }
            }
            self.request_redraw();
        }
    }

    fn toggle_float_window(&mut self) {
        if !cfg!(any(target_os = "macos", target_os = "windows", target_os = "linux")) {
            return;
        }
        if self.float_window {
            self.exit_float_window();
            return;
        }
        if !scene::view_supports_pure_stage(&self.last_view) {
            self.show_toast("请先打开单个远程画面再切换无边框浮窗");
            return;
        }
        self.enter_float_window();
    }

    fn enter_float_window(&mut self) {
        if let Some(Focus::Video(page)) = self.focus {
            self.host.video_input(page, VideoInput::FocusLost);
        }
        self.fs_drawer_open = false;
        let dims = extract_single_video_dims(&self.last_view);
        if let Some(g) = &self.gfx {
            if window_is_fullscreen(&g.window) {
                #[cfg(target_os = "macos")]
                {
                    use winit::platform::macos::WindowExtMacOS;
                    if g.window.fullscreen().is_some() {
                        g.window.set_fullscreen(None);
                    }
                    if g.window.simple_fullscreen() {
                        g.window.set_simple_fullscreen(false);
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    g.window.set_fullscreen(None);
                }
            } else if self.saved_window_geometry.is_none() {
                self.saved_window_geometry =
                    Some((g.window.outer_position().ok(), g.window.inner_size()));
            }
            g.window
                .set_min_inner_size(Some(LogicalSize::new(220.0, 220.0)));
            g.window.set_decorations(false);
            g.window.set_resizable(true);
            g.window.set_window_level(if self.float_always_on_top {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        }
        self.float_window = true;
        self.last_float_video_dims = dims;
        let (vw, vh) = dims.unwrap_or((1280, 720));
        self.fit_float_window_to_dims(vw, vh);
        self.request_redraw();
    }

    fn exit_float_window(&mut self) {
        if !self.float_window {
            return;
        }
        if let Some(Focus::Video(page)) = self.focus {
            self.host.video_input(page, VideoInput::FocusLost);
        }
        self.float_window = false;
        self.fs_drawer_open = false;
        self.last_float_video_dims = None;
        if let Some(g) = &self.gfx {
            g.window.set_window_level(WindowLevel::Normal);
            g.window.set_decorations(true);
            g.window
                .set_min_inner_size(Some(LogicalSize::new(420.0, 560.0)));
            if let Some((pos, size)) = self.saved_window_geometry.take() {
                let _ = g.window.request_inner_size(size);
                if let Some(p) = pos {
                    g.window.set_outer_position(p);
                }
            }
        }
        self.request_redraw();
    }

    fn toggle_float_pin(&mut self) {
        if !self.float_window {
            return;
        }
        self.float_always_on_top = !self.float_always_on_top;
        if let Some(g) = &self.gfx {
            g.window.set_window_level(if self.float_always_on_top {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            });
        }
        self.show_toast(if self.float_always_on_top {
            "浮窗已置顶"
        } else {
            "已取消浮窗置顶"
        });
    }

    /// 按远端屏幕真实宽高比计算最舒适的桌面浮窗尺寸（竖屏手机如实纤细无黑边，横屏电脑贴合比例无多余边框）。
    fn fit_float_window_to_dims(&mut self, vw: u32, vh: u32) {
        let Some(g) = &self.gfx else {
            return;
        };
        let sf = g.window.scale_factor().max(1.0);
        let (mon_x, mon_y, mon_w, mon_h) = g
            .window
            .current_monitor()
            .map(|m| {
                let p = m.position();
                let s = m.size();
                (
                    f64::from(p.x),
                    f64::from(p.y),
                    f64::from(s.width) / sf,
                    f64::from(s.height) / sf,
                )
            })
            .unwrap_or((0.0, 0.0, 1440.0, 900.0));
        let (target_w, target_h) = compute_float_logical_size(vw, vh, mon_w, mon_h);
        let _ = g
            .window
            .request_inner_size(LogicalSize::new(target_w.round(), target_h.round()));
        // 若缩放后浮窗超出当前显示器边界，柔和拉回屏幕可视区域内。
        if let Ok(pos) = g.window.outer_position() {
            let pw = target_w * sf;
            let ph = target_h * sf;
            let mon_pw = mon_w * sf;
            let mon_ph = mon_h * sf;
            let margin = 16.0 * sf;
            let max_x = (mon_x + mon_pw - pw - margin).max(mon_x + margin);
            let max_y = (mon_y + mon_ph - ph - margin).max(mon_y + margin);
            let nx = f64::from(pos.x).clamp(mon_x + margin, max_x);
            let ny = f64::from(pos.y).clamp(mon_y + margin, max_y);
            if (nx - f64::from(pos.x)).abs() > 2.0 || (ny - f64::from(pos.y)).abs() > 2.0 {
                g.window
                    .set_outer_position(PhysicalPosition::new(nx.round() as i32, ny.round() as i32));
            }
        }
    }

    fn sync_float_window(&mut self, view: &View) {
        if !self.float_window {
            return;
        }
        if !scene::view_supports_pure_stage(view) {
            self.exit_float_window();
            return;
        }
        if let Some((vw, vh)) = extract_single_video_dims(view) {
            let need_refit = match self.last_float_video_dims {
                None => true,
                Some((pw, ph)) => {
                    let prev_aspect = f64::from(pw) / f64::from(ph.max(1));
                    let next_aspect = f64::from(vw) / f64::from(vh.max(1));
                    ((next_aspect - prev_aspect) / prev_aspect.max(0.01)).abs() > 0.05
                }
            };
            if need_refit {
                self.last_float_video_dims = Some((vw, vh));
                self.fit_float_window_to_dims(vw, vh);
            }
        }
    }

    fn keyboard(&mut self, event: &KeyEvent) {
        let mods = to_modifiers(self.modifiers);
        // Android / Quest 系统返回键：优先退出全屏或收起输入框键盘，避免误退出应用。
        if event.state == ElementState::Pressed
            && !event.repeat
            && (matches!(&event.logical_key, WinitKey::Named(NamedKey::GoBack))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::BrowserBack)))
        {
            if self.gfx.as_ref().is_some_and(|g| window_is_fullscreen(&g.window)) {
                self.toggle_fullscreen();
                return;
            }
            if matches!(self.focus, Some(Focus::Field(..))) {
                self.blurred = true;
                self.set_focus(None);
                return;
            }
        }
        // Ctrl+Alt+F（全屏）、Ctrl+Alt+W（无边框屏幕比例浮窗）或 F11（非文字输入框焦点下切换全屏）。
        if event.state == ElementState::Pressed && !event.repeat {
            let is_f = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("f"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyF));
            let is_w = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("w"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyW));
            let ctrl_alt_f = mods.ctrl && mods.alt && !mods.meta && is_f;
            let ctrl_alt_w = mods.ctrl && mods.alt && !mods.meta && is_w;
            let plain_f11 = !matches!(self.focus, Some(Focus::Field(_, _)))
                && matches!(&event.logical_key, WinitKey::Named(NamedKey::F11));
            if ctrl_alt_f || plain_f11 {
                self.toggle_fullscreen();
                return;
            }
            if ctrl_alt_w {
                self.toggle_float_window();
                return;
            }
        }
        // 视频画面获得焦点时优先按物理键发送按下与松开（支持长按连发，包括退格与方向键）；
        // Android / Quest 3 / iOS 软键盘可能只上报 Unidentified 物理键 + 命名键/文字，此时自动回退转发。
        if let Some(Focus::Video(page)) = self.focus {
            if let PhysicalKey::Code(code) = event.physical_key
                && let Some(usage) = crate::hid::hid_usage(code)
            {
                let pressed = event.state == ElementState::Pressed;
                self.host
                    .video_input(page, VideoInput::Key { usage, pressed });
                return;
            }
            if event.state == ElementState::Pressed {
                if let WinitKey::Named(named) = event.logical_key
                    && let Some(usage) = crate::hid::named_key_hid(named)
                {
                    self.host.video_input(
                        page,
                        VideoInput::Key {
                            usage,
                            pressed: true,
                        },
                    );
                    self.host.video_input(
                        page,
                        VideoInput::Key {
                            usage,
                            pressed: false,
                        },
                    );
                } else if let Some(text) = &event.text
                    && !text.is_empty()
                {
                    self.key_text(text);
                }
            }
            return;
        }
        if event.state != ElementState::Pressed {
            return;
        }
        // 新的按键开始：上一个按键的文字不再用于去重。
        self.last_key_text = None;
        let mods = to_modifiers(self.modifiers);
        let cmd = if cfg!(target_os = "macos") {
            mods.meta && !mods.ctrl && !mods.alt
        } else {
            mods.ctrl && !mods.meta && !mods.alt
        };
        // 页面快捷切换：Cmd+1..5（macOS）或 Ctrl+1..5（Win/Linux，非输入框与终端焦点）。
        if cmd
            && !matches!(self.focus, Some(Focus::Terminal(_)))
            && let WinitKey::Character(s) = &event.logical_key
            && let Ok(n) = s.parse::<usize>()
            && (1..=9).contains(&n)
            && let Some(target_page) = self.state.pages().get(n - 1).map(|p| p.id)
        {
            self.dispatch(Action::Select(target_page));
            return;
        }
        // 剪贴板粘贴（Cmd+V / Ctrl+V in Field；Cmd+V / Ctrl+Shift+V in Terminal）与复制/清空。
        // Windows 下按住 Ctrl 或开启中文输入法时 logical_key 可能变成控制字符，因此同时兼容物理键。
        if cmd {
            let is_a = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("a"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyA));
            let is_x = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("x"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyX));
            let is_v = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("v"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyV));
            let is_c = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("c"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyC));
            if is_a && let Some(Focus::Field(_, field)) = self.focus {
                let len = field_value(&self.last_view, field)
                    .map_or(0, |v| v.chars().count());
                self.field_caret = len;
                self.field_select_all = len > 0;
                self.request_redraw();
                return;
            } else if is_x && let Some(Focus::Field(page, field)) = self.focus {
                if let Some((val, secret)) = field_value_and_secret(&self.last_view, field)
                    && !secret
                    && !val.is_empty()
                {
                    let _ = self.host.clipboard_write(&val);
                    self.field_caret = 0;
                    self.field_select_all = false;
                    self.host.field_changed(page, field, String::new());
                    self.request_redraw();
                }
                return;
            } else if is_v {
                match self.focus {
                    Some(Focus::Field(page, field)) => {
                        if let Some(clip) = self.host.clipboard_read() {
                            let clean: String =
                                clip.chars().filter(|c| !c.is_control()).collect();
                            if !clean.is_empty() {
                                let inserted = clean.chars().count();
                                let next = if self.field_select_all {
                                    self.field_select_all = false;
                                    self.field_caret = inserted;
                                    clean
                                } else {
                                    let cur =
                                        field_value(&self.last_view, field).unwrap_or_default();
                                    let len = cur.chars().count();
                                    let pos = self.field_caret.min(len);
                                    let (a, b) = split_at_char(&cur, pos);
                                    self.field_caret = pos + inserted;
                                    format!("{a}{clean}{b}")
                                };
                                self.host.field_changed(page, field, next);
                                self.request_redraw();
                            }
                        }
                        return;
                    }
                    Some(Focus::Terminal(page))
                        if cfg!(target_os = "macos") || mods.shift =>
                    {
                        if let Some(clip) = self.host.clipboard_read()
                            && !clip.is_empty()
                        {
                            self.host.key_input(page, KeyInput::Text(clip));
                            self.request_redraw();
                        }
                        return;
                    }
                    _ => {}
                }
            } else if is_c
                && let Some(Focus::Field(_, field)) = self.focus
            {
                if let Some((val, secret)) = field_value_and_secret(&self.last_view, field)
                    && !secret
                    && !val.is_empty()
                    && self.host.clipboard_write(&val)
                {
                    self.show_toast("已复制到剪贴板");
                }
                return;
            }
        }
        // 清空输入框：Cmd+Backspace（macOS）或 Ctrl+U（通用）。
        if let Some(Focus::Field(page, field)) = self.focus {
            let is_u = matches!(&event.logical_key, WinitKey::Character(s) if s.eq_ignore_ascii_case("u"))
                || matches!(event.physical_key, PhysicalKey::Code(KeyCode::KeyU));
            let clear = (cfg!(target_os = "macos")
                && mods.meta
                && matches!(&event.logical_key, WinitKey::Named(NamedKey::Backspace)))
                || (mods.ctrl && is_u);
            if clear {
                self.field_caret = 0;
                self.field_select_all = false;
                self.host.field_changed(page, field, String::new());
                self.request_redraw();
                return;
            }
        }
        // 其他 Command 组合键留给系统和应用菜单。
        if mods.meta {
            return;
        }
        match self.focus {
            Some(Focus::Field(page, field)) => match &event.logical_key {
                WinitKey::Named(NamedKey::Enter) => {
                    if let Some(action) = field_submit(&self.last_view, field) {
                        self.dispatch(Action::Invoke(page, action));
                    }
                }
                WinitKey::Named(NamedKey::ArrowLeft) => {
                    let len = field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                    } else {
                        self.field_caret = self.field_caret.min(len).saturating_sub(1);
                    }
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::ArrowRight) => {
                    let len = field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = len;
                    } else {
                        self.field_caret = (self.field_caret + 1).min(len);
                    }
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::Home) => {
                    self.field_select_all = false;
                    self.field_caret = 0;
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::End) => {
                    self.field_select_all = false;
                    self.field_caret =
                        field_value(&self.last_view, field).map_or(0, |v| v.chars().count());
                    self.request_redraw();
                }
                WinitKey::Named(NamedKey::Backspace) => {
                    let cur = field_value(&self.last_view, field).unwrap_or_default();
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                        self.host.field_changed(page, field, String::new());
                        self.request_redraw();
                    } else {
                        let chars: Vec<char> = cur.chars().collect();
                        let pos = self.field_caret.min(chars.len());
                        if pos > 0 {
                            let del_from = if mods.alt || mods.ctrl {
                                word_start_before(&chars, pos)
                            } else {
                                pos - 1
                            };
                            let next: String = chars[..del_from]
                                .iter()
                                .chain(&chars[pos..])
                                .collect();
                            self.field_caret = del_from;
                            self.host.field_changed(page, field, next);
                            self.request_redraw();
                        }
                    }
                }
                WinitKey::Named(NamedKey::Delete) => {
                    let cur = field_value(&self.last_view, field).unwrap_or_default();
                    if self.field_select_all {
                        self.field_select_all = false;
                        self.field_caret = 0;
                        self.host.field_changed(page, field, String::new());
                        self.request_redraw();
                    } else {
                        let chars: Vec<char> = cur.chars().collect();
                        let pos = self.field_caret.min(chars.len());
                        if pos < chars.len() {
                            let next: String = chars[..pos]
                                .iter()
                                .chain(&chars[pos + 1..])
                                .collect();
                            self.host.field_changed(page, field, next);
                            self.request_redraw();
                        }
                    }
                }
                WinitKey::Named(NamedKey::Escape) => {
                    self.field_select_all = false;
                    self.blurred = true;
                    self.set_focus(None);
                }
                _ => {
                    if !mods.ctrl
                        && let Some(text) = &event.text
                    {
                        self.key_text(text);
                    }
                }
            },
            Some(Focus::Terminal(page)) => match to_key_input(event, mods) {
                Some(KeyInput::Text(text)) => self.key_text(&text),
                Some(input) => self.host.key_input(page, input),
                None => {}
            },
            Some(Focus::Video(_)) | None => {}
        }
    }

    /// 校验焦点仍然存在；没有焦点且用户未主动取消时，仅自动聚焦终端或远端视频（避免普通页面输入框刚打开就出现刺眼蓝框）。
    fn ensure_focus(&mut self, page: Option<PageId>, view: &View) {
        let Some(page) = page else {
            self.set_focus(None);
            return;
        };
        let targets = focus_targets(page, view);
        if self.focus.is_some_and(|f| targets.contains(&f)) {
            return;
        }
        let preferred = targets
            .iter()
            .find(|f| matches!(f, Focus::Terminal(_)))
            .or_else(|| targets.iter().find(|f| matches!(f, Focus::Video(_))))
            .copied();
        self.set_focus(if self.blurred { None } else { preferred });
    }

    fn scroll_by(&mut self, dy: f32) {
        self.scroll = (self.scroll + dy).clamp(0.0, self.max_scroll);
        self.request_redraw();
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop, allow_hidden: bool) {
        if let Some(g) = &mut self.gfx {
            let iconic = g.window.is_minimized() == Some(true);
            let hidden = !allow_hidden && g.window.is_visible() == Some(false);
            let occluded = cfg!(not(target_os = "macos")) && !allow_hidden && g.occluded;
            let actual = g.window.inner_size();
            if iconic || hidden || actual.width == 0 || actual.height == 0 || occluded {
                if iconic || actual.width == 0 || actual.height == 0 {
                    g.minimized = true;
                }
                self.retry_at = None;
                return;
            }
            if g.minimized
                || g.needs_configure
                || actual.width != g.config.width
                || actual.height != g.config.height
            {
                g.minimized = false;
                g.config.width = actual.width;
                g.config.height = actual.height;
                g.needs_configure = false;
                let _guard = self.watchdog.enter(Phase::RedrawConfigure);
                g.surface.configure(&g.device, &g.config);
            }
        } else {
            return;
        }
        let page = self.state.current().map(|p| p.id);
        let page_view = match page {
            Some(id) => match self.pending_view.take() {
                Some((cached_id, view)) if cached_id == id => view,
                _ => self.host.view(id),
            },
            None => View::new(),
        };
        self.ensure_focus(page, &page_view);
        self.sync_float_window(&page_view);
        let dark = self.effective_dark();
        let Some(g) = &mut self.gfx else {
            return;
        };
        let current = self.state.current();
        let frame = Frame {
            product: &self.product,
            version: &self.version,
            pages: self.state.pages(),
            current,
            view: &page_view,
            theme: Theme::pick(dark),
            theme_mode: self.theme_mode,
            toast: self.toast.as_ref().map(|(m, _)| m.as_str()),
            width: g.config.width as f32,
            height: g.config.height as f32,
            scale: g.window.scale_factor() as f32 * self.zoom,
            scroll: self.scroll,
            hover: self.hover,
            pressed: self.pressed,
            focus: self.focus,
            field_caret: matches!(self.focus, Some(Focus::Field(..))).then_some(self.field_caret),
            field_select_all: self.field_select_all,
            fullscreen: window_is_fullscreen(&g.window),
            float_window: self.float_window,
            float_always_on_top: self.float_always_on_top,
            trackpad_cursor: Some((self.trackpad_cursor.0 as f32, self.trackpad_cursor.1 as f32)),
            fullscreen_drawer: self.fs_drawer_open,
        };
        #[allow(unused_mut)]
        let mut scene = scene::build(&frame, &mut self.text);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let theme = Theme::pick(dark);
            self.mobile_orb.draw_into_scene(
                &mut scene,
                &mut self.text,
                theme,
                self.orb_status,
                frame.width,
                frame.height,
                frame.scale,
            );
        }
        self.scroll = scene.scroll;
        self.max_scroll = scene.max_scroll;
        if scene.terminal_size != self.terminal_size_sent {
            if let Some((page, cols, rows)) = scene.terminal_size {
                self.host.terminal_resize(page, cols, rows);
                g.window.request_redraw();
            }
            self.terminal_size_sent = scene.terminal_size;
        }

        let surface_texture = {
            let _guard = self.watchdog.enter(Phase::RedrawGetTexture);
            match g.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t) => t,
                // 窗口尚未显示（macOS 在窗口可见前报告 Occluded）或暂时取不到帧：
                // 不忙等，稍后重试一次；窗口变为可见时 Occluded(false) 也会触发重画。
                wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                    if g.is_drawable() {
                        let next = Instant::now() + RETRY_DELAY;
                        self.retry_at = Some(next);
                        event_loop.set_control_flow(ControlFlow::WaitUntil(next));
                    } else {
                        self.retry_at = None;
                    }
                    return;
                }
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
                    // 标记延迟重配并短暂退避，绝不在此紧密 `request_redraw()` 导致事件循环饥饿卡死。
                    g.needs_configure = true;
                    if g.is_drawable() {
                        let next = Instant::now() + RECONFIGURE_DELAY;
                        self.retry_at = Some(next);
                        event_loop.set_control_flow(ControlFlow::WaitUntil(next));
                    } else {
                        self.retry_at = None;
                    }
                    return;
                }
                wgpu::CurrentSurfaceTexture::Lost => {
                    match g.instance.create_surface(g.window.clone()) {
                        Ok(surface) => {
                            g.surface = surface;
                            g.needs_configure = true;
                            if g.is_drawable() {
                                let next = Instant::now() + RECONFIGURE_DELAY;
                                self.retry_at = Some(next);
                                event_loop.set_control_flow(ControlFlow::WaitUntil(next));
                            } else {
                                self.retry_at = None;
                            }
                        }
                        Err(e) => {
                            self.error = Some(e.into());
                            event_loop.exit();
                        }
                    }
                    return;
                }
                wgpu::CurrentSurfaceTexture::Validation => {
                    self.error = Some(UiError::Surface("validation error".to_owned()));
                    event_loop.exit();
                    return;
                }
            }
        };
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let result = {
            let _guard = self.watchdog.enter(Phase::RedrawRender);
            g.renderer.render(
                &g.device,
                &g.queue,
                RenderTarget {
                    view: &view,
                    width: g.config.width,
                    height: g.config.height,
                },
                &scene,
                &mut self.text,
            )
        };
        {
            let _guard = self.watchdog.enter(Phase::RedrawPresent);
            g.window.pre_present_notify();
            g.queue.present(surface_texture);
        }
        self.hits = scene.hits;
        self.focus_areas = scene.focus_areas;
        self.drag_areas = scene.drag_areas;
        self.video_areas = scene.video_areas;
        self.last_view = page_view;
        self.update_cursor_icon();
        if let Err(e) = result {
            self.error = Some(e);
            event_loop.exit();
        }
    }

    /// 检查单指在远程桌面画面上是否已静止长按超过配置时长，若是则立即触发右键点击。
    fn check_video_long_press(&mut self) {
        let long_press = Duration::from_millis(self.runtime_cfg.long_press_ms.clamp(200, 1200));
        let trigger = self.video_touch.as_ref().and_then(|vt| {
            if !vt.dragging
                && !vt.trackpad_moved
                && !vt.right_clicked
                && vt.secondary_id.is_none()
                && vt.started_at.elapsed() >= long_press
            {
                Some((vt.page, vt.trackpad, vt.primary_last))
            } else {
                None
            }
        });
        if let Some((page, trackpad, pos)) = trigger {
            if let Some(vt) = &mut self.video_touch {
                vt.right_clicked = true;
            }
            if trackpad {
                let (x, y) = self.trackpad_cursor;
                self.host
                    .video_input(page, VideoInput::PointerMove { x, y });
            } else if let Some(area) = self.video_areas.iter().find(|a| a.page == page).copied() {
                let (x, y) = area.normalize(pos.x as f32, pos.y as f32);
                self.trackpad_cursor = (x, y);
                self.host
                    .video_input(page, VideoInput::PointerMove { x, y });
            }
            self.host.video_input(
                page,
                VideoInput::Button {
                    button: 2,
                    pressed: true,
                },
            );
            self.host.video_input(
                page,
                VideoInput::Button {
                    button: 2,
                    pressed: false,
                },
            );
        }
    }

    fn touch(&mut self, event_loop: &ActiveEventLoop, t: Touch) {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let (px, py) = (t.location.x as f32, t.location.y as f32);
            let (win_w, win_h) = self
                .gfx
                .as_ref()
                .map(|g| (g.config.width as f32, g.config.height as f32))
                .unwrap_or((1280.0, 720.0));
            let (cmd, consumed) = match t.phase {
                TouchPhase::Started => self.mobile_orb.on_pointer_down(px, py),
                TouchPhase::Moved => (None, self.mobile_orb.on_pointer_move(px, py, win_w, win_h)),
                TouchPhase::Ended | TouchPhase::Cancelled => self.mobile_orb.on_pointer_up(),
            };
            if let Some(c) = cmd {
                self.apply_orb_command(c, event_loop);
            }
            if consumed {
                self.request_redraw();
                return;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let _ = event_loop;
        let scale = self.scale().max(0.1);
        let headset = self.base_zoom > 1.05 || self.zoom > 1.05;
        let base_video_slop = self.runtime_cfg.video_drag_slop.unwrap_or(if headset {
            HEADSET_VIDEO_DRAG_SLOP
        } else {
            VIDEO_DRAG_SLOP
        });
        let drag_slop = f64::from(base_video_slop * scale);
        let trackpad_sens = self
            .runtime_cfg
            .trackpad_sensitivity
            .clamp(0.3, 4.0);
        let wheel_scale = f64::from(self.runtime_cfg.wheel_scale);
        let long_press = Duration::from_millis(self.runtime_cfg.long_press_ms.clamp(200, 1200));
        // 移动端/XR 纯净全屏下，轻点顶部居中拉环即可展开悬浮控制条（点击画面其他区域时自动收起）。
        if t.phase == TouchPhase::Started
            && let Some(g) = &self.gfx
            && window_is_fullscreen(&g.window)
        {
            let w = f64::from(g.config.width);
            let s = f64::from(scale);
            let in_pull_tab = !self.fs_drawer_open
                && t.location.y <= 36.0 * s
                && (t.location.x - w * 0.5).abs() <= 76.0 * s;
            if in_pull_tab {
                self.fs_drawer_open = true;
                self.request_redraw();
                return;
            }
            if self.fs_drawer_open && self.hit_at(t.location).is_none() && t.location.y > 68.0 * s {
                self.fs_drawer_open = false;
                self.request_redraw();
            }
        }
        // 视频画面上的多点触控与 XR 手势：
        // - 触控板模式（手机默认）：单指滑动相对移动远端光标、短轻点左键、双击按住拖动、长按/双指轻点右键、双指滚轮；
        // - 直接触控/射线模式（Quest 3 与平板默认）：轻点即定位+左键、拖动即左键拖选、长按/双指轻点右键、双指滚轮。
        if let Some(mut vt) = self.video_touch.take() {
            let page = vt.page;
            let area = self.video_areas.iter().find(|a| a.page == page).copied();
            if t.phase == TouchPhase::Started && vt.secondary_id.is_none() && t.id != vt.primary_id
            {
                let already_moved_or_dragged =
                    vt.dragging || vt.trackpad_moved || vt.two_finger_moved;
                if vt.dragging {
                    self.host.video_input(
                        page,
                        VideoInput::Button {
                            button: 1,
                            pressed: false,
                        },
                    );
                    vt.dragging = false;
                }
                vt.secondary_id = Some(t.id);
                vt.secondary_start = Some(t.location);
                vt.secondary_last = Some(t.location);
                if already_moved_or_dragged {
                    // 单指已发生移动/拖动或本手势已发生过双指滚动：整段手势禁止再误发双指右键或补发单击。
                    vt.two_finger_moved = true;
                    vt.right_clicked = true;
                }
                self.video_touch = Some(vt);
                return;
            }
            if Some(t.id) == vt.secondary_id {
                match t.phase {
                    TouchPhase::Moved => {
                        if let Some(prev) = vt.secondary_last {
                            let dx = (t.location.x - prev.x) / f64::from(scale);
                            let dy = (t.location.y - prev.y) / f64::from(scale);
                            if let Some(st) = vt.secondary_start
                                && ((t.location.x - st.x).abs().max((t.location.y - st.y).abs())
                                    > drag_slop)
                            {
                                vt.two_finger_moved = true;
                            }
                            vt.secondary_last = Some(t.location);
                            if vt.two_finger_moved && (dx.abs() >= 1.0 || dy.abs() >= 1.0) {
                                self.host.video_input(
                                    page,
                                    VideoInput::Wheel {
                                        dx: (dx * wheel_scale).round() as i32,
                                        dy: (dy * wheel_scale).round() as i32,
                                    },
                                );
                            }
                        }
                        self.video_touch = Some(vt);
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        if t.phase == TouchPhase::Ended
                            && !vt.two_finger_moved
                            && !vt.right_clicked
                            && vt.started_at.elapsed() <= VIDEO_TWO_FINGER_TAP
                        {
                            vt.right_clicked = true;
                            if vt.trackpad {
                                let (x, y) = self.trackpad_cursor;
                                self.host
                                    .video_input(page, VideoInput::PointerMove { x, y });
                            } else if let Some(a) = area {
                                let (x, y) = a.normalize(
                                    vt.primary_last.x as f32,
                                    vt.primary_last.y as f32,
                                );
                                self.trackpad_cursor = (x, y);
                                self.host
                                    .video_input(page, VideoInput::PointerMove { x, y });
                            }
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: 2,
                                    pressed: true,
                                },
                            );
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: 2,
                                    pressed: false,
                                },
                            );
                        }
                        vt.secondary_id = None;
                        vt.secondary_start = None;
                        vt.secondary_last = None;
                        vt.right_clicked = true;
                        self.video_touch = Some(vt);
                    }
                    TouchPhase::Started => self.video_touch = Some(vt),
                }
                return;
            }
            if t.id == vt.primary_id {
                match t.phase {
                    TouchPhase::Moved => {
                        if vt.secondary_id.is_some() {
                            let dx = (t.location.x - vt.primary_last.x) / f64::from(scale);
                            let dy = (t.location.y - vt.primary_last.y) / f64::from(scale);
                            if (t.location.x - vt.primary_start.x)
                                .abs()
                                .max((t.location.y - vt.primary_start.y).abs())
                                > drag_slop
                            {
                                vt.two_finger_moved = true;
                            }
                            vt.primary_last = t.location;
                            if vt.two_finger_moved && (dx.abs() >= 1.0 || dy.abs() >= 1.0) {
                                self.host.video_input(
                                    page,
                                    VideoInput::Wheel {
                                        dx: (dx * wheel_scale).round() as i32,
                                        dy: (dy * wheel_scale).round() as i32,
                                    },
                                );
                            }
                        } else if !vt.right_clicked {
                            let dist = (t.location.x - vt.primary_start.x)
                                .abs()
                                .max((t.location.y - vt.primary_start.y).abs());
                            let step_dx = t.location.x - vt.primary_last.x;
                            let step_dy = t.location.y - vt.primary_last.y;
                            vt.primary_last = t.location;
                            if vt.trackpad {
                                if dist > drag_slop {
                                    vt.trackpad_moved = true;
                                    if vt.double_tap_drag_ready && !vt.dragging {
                                        vt.dragging = true;
                                        let (x, y) = self.trackpad_cursor;
                                        self.host
                                            .video_input(page, VideoInput::PointerMove { x, y });
                                        self.host.video_input(
                                            page,
                                            VideoInput::Button {
                                                button: 1,
                                                pressed: true,
                                            },
                                        );
                                    }
                                }
                                if vt.trackpad_moved
                                    && let Some(a) = area
                                {
                                    let dnx =
                                        (step_dx / f64::from(a.rect.w.max(1.0))) * trackpad_sens;
                                    let dny =
                                        (step_dy / f64::from(a.rect.h.max(1.0))) * trackpad_sens;
                                    let nx = (self.trackpad_cursor.0 + dnx).clamp(0.0, 1.0);
                                    let ny = (self.trackpad_cursor.1 + dny).clamp(0.0, 1.0);
                                    self.trackpad_cursor = (nx, ny);
                                    self.host.video_input(
                                        page,
                                        VideoInput::PointerMove { x: nx, y: ny },
                                    );
                                    if !a.hide_local_cursor {
                                        self.request_redraw();
                                    }
                                }
                            } else {
                                if !vt.dragging && dist > drag_slop {
                                    vt.dragging = true;
                                    if let Some(a) = area {
                                        let (sx, sy) = a.normalize(
                                            vt.primary_start.x as f32,
                                            vt.primary_start.y as f32,
                                        );
                                        self.trackpad_cursor = (sx, sy);
                                        self.host.video_input(
                                            page,
                                            VideoInput::PointerMove { x: sx, y: sy },
                                        );
                                    }
                                    self.host.video_input(
                                        page,
                                        VideoInput::Button {
                                            button: 1,
                                            pressed: true,
                                        },
                                    );
                                }
                                if vt.dragging
                                    && let Some(a) = area
                                {
                                    let (x, y) =
                                        a.normalize(t.location.x as f32, t.location.y as f32);
                                    self.trackpad_cursor = (x, y);
                                    self.host
                                        .video_input(page, VideoInput::PointerMove { x, y });
                                }
                            }
                        }
                        self.video_touch = Some(vt);
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        if vt.dragging {
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: 1,
                                    pressed: false,
                                },
                            );
                        } else if t.phase == TouchPhase::Ended
                            && !vt.trackpad_moved
                            && !vt.right_clicked
                            && vt.secondary_id.is_none()
                        {
                            let btn = if vt.started_at.elapsed() >= long_press {
                                2
                            } else {
                                1
                            };
                            if vt.trackpad {
                                let (x, y) = self.trackpad_cursor;
                                self.host
                                    .video_input(page, VideoInput::PointerMove { x, y });
                                if btn == 1 {
                                    self.last_trackpad_tap = Some(Instant::now());
                                }
                            } else if let Some(a) = area {
                                let (x, y) =
                                    a.normalize(t.location.x as f32, t.location.y as f32);
                                self.trackpad_cursor = (x, y);
                                self.host
                                    .video_input(page, VideoInput::PointerMove { x, y });
                            }
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: btn,
                                    pressed: true,
                                },
                            );
                            self.host.video_input(
                                page,
                                VideoInput::Button {
                                    button: btn,
                                    pressed: false,
                                },
                            );
                        }
                    }
                    TouchPhase::Started => self.video_touch = Some(vt),
                }
                return;
            }
            self.video_touch = Some(vt);
            return;
        }
        // 按钮（含全屏悬浮控制条按钮）优先于视频画面命中，避免点击浮层按钮被画面吞掉。
        if t.phase == TouchPhase::Started
            && self.hit_at(t.location).is_none()
            && let Some(area) = self.video_at(t.location)
        {
            self.blurred = false;
            self.set_focus(Some(Focus::Video(area.page)));
            let double_tap_drag_ready = area.trackpad_mode
                && self
                    .last_trackpad_tap
                    .is_some_and(|prev| prev.elapsed() <= TRACKPAD_DOUBLE_TAP);
            if !area.trackpad_mode {
                let (x, y) = area.normalize(t.location.x as f32, t.location.y as f32);
                self.trackpad_cursor = (x, y);
                self.host
                    .video_input(area.page, VideoInput::PointerMove { x, y });
            }
            self.video_touch = Some(VideoTouchState {
                page: area.page,
                trackpad: area.trackpad_mode,
                primary_id: t.id,
                primary_start: t.location,
                primary_last: t.location,
                started_at: Instant::now(),
                dragging: false,
                trackpad_moved: false,
                double_tap_drag_ready,
                right_clicked: false,
                secondary_id: None,
                secondary_start: None,
                secondary_last: None,
                two_finger_moved: false,
            });
            return;
        }
        let slop = if headset {
            HEADSET_TOUCH_SLOP
        } else {
            TOUCH_SLOP
        } * self.scale();
        match t.phase {
            TouchPhase::Started => {
                if let Some(area) = self.drag_at(t.location) {
                    self.dragging = Some((area, t.location, Some(t.id)));
                    return;
                }
                self.pressed = self.hit_at(t.location);
                self.touch = Some(TouchState {
                    id: t.id,
                    start: t.location,
                    last: t.location,
                    scrolling: false,
                });
                self.request_redraw();
            }
            TouchPhase::Moved => {
                if self.dragging.is_some_and(|(_, _, id)| id == Some(t.id)) {
                    self.drag_move(t.location);
                    return;
                }
                let Some(ts) = &mut self.touch else { return };
                if ts.id != t.id {
                    return;
                }
                let dy_total = (t.location.y - ts.start.y).abs() as f32;
                let dx_total = (t.location.x - ts.start.x).abs() as f32;
                if !ts.scrolling && dy_total.max(dx_total) > slop {
                    ts.scrolling = true;
                    self.pressed = None;
                }
                let dy = (ts.last.y - t.location.y) as f32;
                ts.last = t.location;
                if ts.scrolling {
                    self.scroll_by(dy);
                }
            }
            TouchPhase::Ended => {
                if self.dragging.is_some_and(|(_, _, id)| id == Some(t.id)) {
                    self.drag_end();
                    return;
                }
                let tapped = self
                    .touch
                    .take()
                    .filter(|ts| ts.id == t.id && !ts.scrolling)
                    .is_some();
                let pressed = self.pressed.take();
                if tapped {
                    self.click(t.location, pressed);
                }
                self.request_redraw();
            }
            TouchPhase::Cancelled => {
                self.touch = None;
                self.pressed = None;
                self.request_redraw();
            }
        }
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.watchdog.beat(LastEvent::Resumed);
        let _guard = self.watchdog.enter(Phase::Resumed);
        if self.destroy_requested() {
            self.teardown_host();
            event_loop.exit();
            return;
        }
        if self.gfx.is_some() {
            if !self.main_visible {
                self.show_main_window();
            }
            return;
        }
        self.runtime_cfg = self.host.runtime_config();
        let start_silent = self.runtime_cfg.start_silent
            && cfg!(any(target_os = "macos", target_os = "windows", target_os = "linux"));
        match Gfx::new(event_loop, start_silent) {
            Ok(g) => {
                self.watchdog.set_gpu_info(g.gpu_info.clone());
                // 默认跟随操作系统浅色/深色主题，侧栏左下角支持「跟随系统 / 深色 / 浅色」三态切换。
                self.system_dark = matches!(g.window.theme(), Some(WinitTheme::Dark));
                self.gfx = Some(g);
                if start_silent {
                    self.main_visible = false;
                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                    self.sync_window_theme();
                    if let Some(g) = &mut self.gfx {
                        g.occluded = true;
                        g.window.set_visible(false);
                    }
                } else {
                    self.main_visible = true;
                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                    {
                        // 先同步系统标题栏主题并预渲染首帧（预热字体与管线，并在 Windows 上直接提交首帧到交换链），
                        // 再把窗口置为可见，消除启动瞬间的白屏与底部黑条。
                        self.sync_window_theme();
                        self.redraw(event_loop, true);
                        #[cfg(target_os = "windows")]
                        if let Some(g) = &self.gfx {
                            // 有界等待 GPU 完成首帧光栅化（最多 250ms），绝不在驱动异常时永久锁死启动。
                            let _ = g.device.poll(wgpu::PollType::Wait {
                                submission_index: None,
                                timeout: Some(Duration::from_millis(250)),
                            });
                        }
                        if let Some(g) = &mut self.gfx {
                            g.occluded = false;
                            g.window.set_visible(true);
                            g.window.focus_window();
                            g.window.request_redraw();
                        }
                    }
                    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                    if let Some(g) = &self.gfx {
                        g.window.request_redraw();
                    }
                }
                self.sync_orb(event_loop);
            }
            Err(e) => {
                self.error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Wake) {
        self.watchdog.beat(LastEvent::UserEvent);
        let _guard = self.watchdog.enter(Phase::UserEvent);
        if event == Wake::Destroy || self.destroy_requested() {
            self.teardown_host();
            event_loop.exit();
            return;
        }
        self.wake_pending.store(false, Ordering::Release);
        self.tick_host(false);
        self.sync_overlay(event_loop);
        self.sync_orb(event_loop);
        if self.host.should_exit() {
            self.teardown_host();
            event_loop.exit();
            return;
        }
        if self.view_dirty {
            let next_view = self
                .last_view_sync
                .map_or_else(Instant::now, |t| t + VIEW_SYNC_INTERVAL);
            event_loop.set_control_flow(ControlFlow::WaitUntil(next_view));
        }
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, _cause: StartCause) {
        self.watchdog.beat(LastEvent::NewEvents);
        if self.destroy_requested() {
            self.teardown_host();
            event_loop.exit();
            return;
        }
        let now = Instant::now();
        self.check_video_long_press();
        let view_due = self.view_dirty
            && self
                .last_view_sync
                .is_none_or(|t| t.elapsed() >= VIEW_SYNC_INTERVAL);
        if now >= self.next_tick || view_due {
            self.tick_host(true);
            self.sync_overlay(event_loop);
            self.sync_orb(event_loop);
            if self.host.should_exit() {
                event_loop.exit();
                return;
            }
            if now >= self.next_tick {
                self.next_tick = now + TICK_INTERVAL;
            }
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            let monitor = self.gfx.as_ref().and_then(|g| g.window.current_monitor());
            if let Some(orb) = &mut self.desktop_orb {
                orb.tick_timers(now, monitor.as_ref());
            }
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if self.mobile_orb.tick_timers(now) {
            self.request_redraw();
        }
        if self.retry_at.is_some_and(|retry| now >= retry) {
            self.retry_at = None;
            if self.gfx.as_ref().is_some_and(Gfx::is_drawable) {
                self.request_redraw();
            }
        }
        let mut wake = self
            .retry_at
            .map(|retry| retry.min(self.next_tick))
            .unwrap_or(self.next_tick);
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if let Some(t) = self.desktop_orb.as_ref().and_then(DesktopOrb::next_wake) {
            wake = wake.min(t);
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if let Some(t) = self.mobile_orb.next_wake() {
            wake = wake.min(t);
        }
        if self.view_dirty {
            let next_view = self
                .last_view_sync
                .map_or(now, |t| t + VIEW_SYNC_INTERVAL);
            wake = wake.min(next_view);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(Focus::Video(page)) = self.focus {
            self.host.video_input(page, VideoInput::FocusLost);
        }
        self.video_buttons = 0;
        self.video_touch = None;
        self.touch = None;
        self.pressed = None;
        self.host.set_soft_keyboard(false);
        self.overlay_gfx = None;
        self.overlay = None;
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            self.desktop_orb = None;
        }
        self.gfx = None;
        if self.destroy_requested() {
            self.teardown_host();
            event_loop.exit();
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.teardown_host();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let ev_tag = match &event {
            WindowEvent::Resized(s) if s.width == 0 || s.height == 0 => LastEvent::ResizedZero,
            WindowEvent::Resized(_) => LastEvent::ResizedNonZero,
            WindowEvent::Focused(true) => LastEvent::FocusedTrue,
            WindowEvent::Focused(false) => LastEvent::FocusedFalse,
            WindowEvent::Moved(_) => LastEvent::Moved,
            WindowEvent::Occluded(true) => LastEvent::OccludedTrue,
            WindowEvent::Occluded(false) => LastEvent::OccludedFalse,
            WindowEvent::RedrawRequested => LastEvent::RedrawRequested,
            WindowEvent::CursorLeft { .. } => LastEvent::CursorLeft,
            WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_) => LastEvent::Pointer,
            WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::Ime(_) => LastEvent::Keyboard,
            WindowEvent::ScaleFactorChanged { .. } => LastEvent::ScaleChanged,
            _ => LastEvent::OtherWindow,
        };
        self.watchdog.beat(ev_tag);
        let _guard = self.watchdog.enter(Phase::WindowEvent);
        if self.overlay_gfx.as_ref().is_some_and(|og| og.window.id() == id) {
            match event {
                WindowEvent::Resized(size) => {
                    if let Some(og) = &mut self.overlay_gfx {
                        og.note_resize(size);
                        if og.visible {
                            og.window.request_redraw();
                        }
                    }
                }
                WindowEvent::RedrawRequested => {
                    let _ = self.render_overlay_now(false);
                }
                WindowEvent::CursorEntered { .. } | WindowEvent::CursorMoved { .. } => {
                    if let Some(og) = &self.overlay_gfx
                        && og.visible
                    {
                        og.window.set_cursor_visible(false);
                    }
                }
                WindowEvent::Occluded(true) => {
                    if self.overlay_gfx.as_ref().is_some_and(|og| og.visible)
                        && self
                            .overlay_reordered_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(100))
                    {
                        self.overlay_reordered_at = Some(Instant::now());
                        self.host.configure_overlay_window(OVERLAY_TITLE, true);
                        if let Some(og) = &self.overlay_gfx {
                            og.window.request_redraw();
                        }
                    }
                }
                WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Occluded(false) => {
                    if let Some(og) = &self.overlay_gfx
                        && og.visible
                    {
                        og.window.request_redraw();
                    }
                }
                _ => {}
            }
            return;
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if self.desktop_orb.as_ref().is_some_and(|o| o.window_id() == id) {
            let monitor = self.gfx.as_ref().and_then(|g| g.window.current_monitor());
            let (cmds, needs_redraw) = if let Some(orb) = &mut self.desktop_orb {
                orb.handle_event(event, monitor.as_ref())
            } else {
                (Vec::new(), false)
            };
            for cmd in cmds {
                self.apply_orb_command(cmd, event_loop);
            }
            if needs_redraw {
                let theme = Theme::pick(self.effective_dark());
                if let (Some(orb), Some(g)) = (&mut self.desktop_orb, &self.gfx)
                    && orb.is_visible()
                {
                    orb.render(
                        &g.device,
                        &g.queue,
                        &mut self.text,
                        theme,
                        self.orb_status,
                        self.main_visible,
                    );
                }
            }
            return;
        }
        // 收到任意直接交互事件（点击/移动/按键/滚轮/拖放）时，窗口必然未被完全遮挡。
        if matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::MouseInput { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::KeyboardInput { .. }
                | WindowEvent::Touch(_)
                | WindowEvent::DroppedFile(_)
                | WindowEvent::Focused(true)
        ) && let Some(g) = &mut self.gfx
        {
            g.occluded = false;
            if g.window.is_minimized() != Some(true) {
                g.minimized = false;
            }
        }
        match event {
            WindowEvent::CloseRequested => {
                if cfg!(any(target_os = "macos", target_os = "windows", target_os = "linux"))
                    && self.runtime_cfg.close_to_background
                    && self.runtime_cfg.floating_orb
                {
                    self.hide_main_window();
                    self.sync_orb(event_loop);
                } else {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                let (changed, drawable) = match &mut self.gfx {
                    Some(g) => (g.note_resize(size), g.is_drawable()),
                    None => (false, false),
                };
                if !drawable {
                    self.retry_at = None;
                } else if changed {
                    // 仅请求异步重绘，避免在 Windows WM_SIZE 回调内同步调用 wgpu swapchain 重入死锁。
                    self.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(g) = &mut self.gfx {
                    g.needs_configure = true;
                }
                self.request_redraw();
            }
            WindowEvent::Occluded(occluded) => {
                if let Some(g) = &mut self.gfx {
                    g.occluded = occluded && cfg!(not(target_os = "macos"));
                }
                if occluded && cfg!(not(target_os = "macos")) {
                    self.retry_at = None;
                } else if !occluded {
                    self.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                if !focused && matches!(self.focus, Some(Focus::Video(_))) {
                    self.set_focus(None);
                }
                if !focused
                    && let Some(g) = &mut self.gfx
                    && g.window.is_minimized() == Some(true)
                {
                    g.minimized = true;
                    self.retry_at = None;
                    return;
                }
                self.update_cursor_icon();
                if focused {
                    self.request_redraw();
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                // 仅在跟随系统模式时更新系统深浅记录，避免手动调用 set_theme 覆盖系统实际外观。
                if self.theme_mode == ThemeMode::System {
                    self.system_dark = theme == WinitTheme::Dark;
                    self.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop, false),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(position);
                #[cfg(any(target_os = "android", target_os = "ios"))]
                {
                    let (win_w, win_h) = self
                        .gfx
                        .as_ref()
                        .map(|g| (g.config.width as f32, g.config.height as f32))
                        .unwrap_or((1280.0, 720.0));
                    if self.mobile_orb.on_pointer_move(
                        position.x as f32,
                        position.y as f32,
                        win_w,
                        win_h,
                    ) {
                        self.request_redraw();
                        return;
                    }
                }
                if self.dragging.is_some() {
                    self.drag_move(position);
                    self.update_cursor_icon();
                    return;
                }
                if let Some(g) = &self.gfx {
                    let is_fs = window_is_fullscreen(&g.window);
                    if is_fs || self.float_window {
                        let scale = g.window.scale_factor() * f64::from(self.zoom);
                        let w = f64::from(g.config.width);
                        let next_open = if self.float_window {
                            if self.fs_drawer_open {
                                position.y <= 116.0 * scale
                            } else {
                                position.y <= 22.0 * scale
                            }
                        } else if self.fs_drawer_open {
                            position.y <= 76.0 * scale
                        } else {
                            position.y <= 6.0 * scale
                                && (position.x - w * 0.5).abs() <= 220.0 * scale
                        };
                        if next_open != self.fs_drawer_open {
                            self.fs_drawer_open = next_open;
                            self.request_redraw();
                        }
                    } else if self.fs_drawer_open {
                        self.fs_drawer_open = false;
                        self.request_redraw();
                    }
                }
                self.video_pointer(position);
                let hover = self.hit_at(position);
                if hover != self.hover {
                    self.hover = hover;
                    self.request_redraw();
                }
                self.update_cursor_icon();
            }
            WindowEvent::CursorLeft { .. } => {
                let had_visual_state =
                    self.hover.is_some() || self.pressed.is_some() || self.fs_drawer_open;
                self.cursor = None;
                self.hover = None;
                self.pressed = None;
                if self.fs_drawer_open {
                    self.fs_drawer_open = false;
                }
                self.update_cursor_icon();
                if had_visual_state {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if self.float_window
                && (self
                    .cursor
                    .and_then(|p| self.hit_at(p))
                    .is_some_and(|a| matches!(a, Action::Invoke(_, id) if id == rf_ui_core::DRAG_WINDOW))
                    || (self.modifiers.alt_key()
                        && !self.modifiers.control_key()
                        && !self.modifiers.super_key())) =>
            {
                if let Some(g) = &self.gfx {
                    let _ = g.window.drag_window();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if self.float_window
                && self
                    .cursor
                    .and_then(|p| self.float_resize_direction(p))
                    .is_some() =>
            {
                if let Some(dir) = self.cursor.and_then(|p| self.float_resize_direction(p))
                    && let Some(g) = &self.gfx
                {
                    let _ = g.window.drag_resize_window(dir);
                }
            }
            WindowEvent::MouseInput { state, button, .. }
                if button_number(button)
                    .is_some_and(|n| self.video_button(n, state == ElementState::Pressed)) => {}
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                #[cfg(any(target_os = "android", target_os = "ios"))]
                if let Some(p) = self.cursor {
                    let (cmd, consumed) = match state {
                        ElementState::Pressed => {
                            self.mobile_orb.on_pointer_down(p.x as f32, p.y as f32)
                        }
                        ElementState::Released => self.mobile_orb.on_pointer_up(),
                    };
                    if let Some(c) = cmd {
                        self.apply_orb_command(c, event_loop);
                    }
                    if consumed {
                        self.request_redraw();
                        return;
                    }
                }
                let at = self.cursor.and_then(|p| self.hit_at(p));
                match state {
                    ElementState::Pressed => {
                        if let Some(area) = self.cursor.and_then(|p| self.drag_at(p))
                            && let Some(p) = self.cursor
                        {
                            self.dragging = Some((area, p, None));
                        } else {
                            self.pressed = at;
                        }
                    }
                    ElementState::Released if self.dragging.is_some() => self.drag_end(),
                    ElementState::Released => {
                        let pressed = self.pressed.take();
                        if let Some(p) = self.cursor
                            && (at == pressed || pressed.is_none())
                        {
                            self.click(p, pressed);
                        }
                    }
                }
                self.update_cursor_icon();
                self.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. }
                if let Some(area) = self.cursor.and_then(|p| self.video_at(p)) =>
            {
                // 视频画面上的滚动发给对方（逻辑像素，正值为向上、向右）。
                let s = f64::from(self.scale().max(0.1));
                let ws = f64::from(self.runtime_cfg.wheel_scale);
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        (f64::from(x) * 40.0 * ws, f64::from(y) * 40.0 * ws)
                    }
                    MouseScrollDelta::PixelDelta(p) => ((p.x / s) * ws, (p.y / s) * ws),
                };
                self.host.video_input(
                    area.page,
                    VideoInput::Wheel {
                        dx: dx.round() as i32,
                        dy: dy.round() as i32,
                    },
                );
            }
            WindowEvent::MouseWheel { delta, .. }
                if let Some(Focus::Terminal(page)) = self.cursor.and_then(|p| self.focus_at(p)) =>
            {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => (y * 3.0).round() as i32,
                    MouseScrollDelta::PixelDelta(p) => {
                        let step = (p.y / f64::from((24.0 * self.scale()).max(1.0))).round() as i32;
                        if step == 0 && p.y.abs() > 2.0 {
                            if p.y > 0.0 { 1 } else { -1 }
                        } else {
                            step
                        }
                    }
                };
                if lines != 0 {
                    self.host.terminal_scroll(page, lines);
                    self.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y * WHEEL_LINE * self.scale(),
                    MouseScrollDelta::PixelDelta(p) => -p.y as f32,
                };
                self.scroll_by(dy);
            }
            WindowEvent::Touch(t) => self.touch(event_loop, t),
            WindowEvent::DroppedFile(path) => {
                if let Some(page) = self.state.current().map(|p| p.id) {
                    self.host.files_dropped(page, vec![path]);
                    self.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, .. } => self.keyboard(&event),
            WindowEvent::Ime(Ime::Commit(text)) => self.ime_commit(&text),
            _ => {}
        }
    }
}

fn to_modifiers(m: ModifiersState) -> Modifiers {
    Modifiers {
        ctrl: m.control_key(),
        alt: m.alt_key(),
        shift: m.shift_key(),
        meta: m.super_key(),
    }
}

/// winit 按键 → 通用键盘输入。
fn to_key_input(event: &KeyEvent, mods: Modifiers) -> Option<KeyInput> {
    let key = |k: Key| Some(KeyInput::Key { key: k, mods });
    match &event.logical_key {
        WinitKey::Named(named) => match named {
            NamedKey::Enter => key(Key::Enter),
            NamedKey::Backspace => key(Key::Backspace),
            NamedKey::Tab => key(Key::Tab),
            NamedKey::Escape => key(Key::Escape),
            NamedKey::ArrowUp => key(Key::Up),
            NamedKey::ArrowDown => key(Key::Down),
            NamedKey::ArrowLeft => key(Key::Left),
            NamedKey::ArrowRight => key(Key::Right),
            NamedKey::Home => key(Key::Home),
            NamedKey::End => key(Key::End),
            NamedKey::PageUp => key(Key::PageUp),
            NamedKey::PageDown => key(Key::PageDown),
            NamedKey::Delete => key(Key::Delete),
            NamedKey::Insert => key(Key::Insert),
            NamedKey::F1 => key(Key::F(1)),
            NamedKey::F2 => key(Key::F(2)),
            NamedKey::F3 => key(Key::F(3)),
            NamedKey::F4 => key(Key::F(4)),
            NamedKey::F5 => key(Key::F(5)),
            NamedKey::F6 => key(Key::F(6)),
            NamedKey::F7 => key(Key::F(7)),
            NamedKey::F8 => key(Key::F(8)),
            NamedKey::F9 => key(Key::F(9)),
            NamedKey::F10 => key(Key::F(10)),
            NamedKey::F11 => key(Key::F(11)),
            NamedKey::F12 => key(Key::F(12)),
            NamedKey::Space if mods.ctrl => key(Key::Char(' ')),
            _ => event.text.as_ref().map(|t| KeyInput::Text(t.to_string())),
        },
        WinitKey::Character(c) => {
            // macOS 的 Option 用于输入特殊字符，按文字处理；其他系统的 Alt 作为修饰键。
            let alt_as_modifier = mods.alt && !cfg!(target_os = "macos");
            if mods.ctrl || alt_as_modifier {
                c.chars().next().and_then(|ch| key(Key::Char(ch)))
            } else {
                Some(KeyInput::Text(
                    event
                        .text
                        .as_ref()
                        .map_or_else(|| c.to_string(), |t| t.to_string()),
                ))
            }
        }
        _ => event.text.as_ref().map(|t| KeyInput::Text(t.to_string())),
    }
}

/// 鼠标按钮的线上编号：1 左、2 右、3 中、4 后退、5 前进。
fn button_number(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Middle => Some(3),
        MouseButton::Back => Some(4),
        MouseButton::Forward => Some(5),
        MouseButton::Other(_) => None,
    }
}

fn focus_targets(page: PageId, view: &View) -> Vec<Focus> {
    view.blocks
        .iter()
        .filter_map(|b| match b {
            Block::Field { id, .. } => Some(Focus::Field(page, *id)),
            Block::Terminal(_) => Some(Focus::Terminal(page)),
            Block::Video(_) | Block::VideoGrid { .. } => Some(Focus::Video(page)),
            _ => None,
        })
        .collect()
}

fn field_value(view: &View, field: rf_ui_core::FieldId) -> Option<String> {
    field_value_and_secret(view, field).map(|(v, _)| v)
}

fn field_value_and_secret(view: &View, field: rf_ui_core::FieldId) -> Option<(String, bool)> {
    view.blocks.iter().find_map(|b| match b {
        Block::Field {
            id, value, secret, ..
        } if *id == field => Some((value.clone(), *secret)),
        _ => None,
    })
}

fn split_at_char(s: &str, char_idx: usize) -> (&str, &str) {
    let byte_idx = s
        .char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(i, _)| i);
    (&s[..byte_idx], &s[byte_idx..])
}

fn word_start_before(chars: &[char], pos: usize) -> usize {
    let mut i = pos;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

fn field_submit(view: &View, field: rf_ui_core::FieldId) -> Option<rf_ui_core::ActionId> {
    view.blocks.iter().find_map(|b| match b {
        Block::Field { id, submit, .. } if *id == field => *submit,
        _ => None,
    })
}

fn extract_single_video_dims(view: &View) -> Option<(u32, u32)> {
    view.blocks.iter().find_map(|b| match b {
        Block::Video(v) if v.width > 0 && v.height > 0 => {
            if (v.adjust.rotation_deg / 90) % 2 == 1 {
                Some((v.height, v.width))
            } else {
                Some((v.width, v.height))
            }
        }
        _ => None,
    })
}

/// 按远端屏幕真实宽高比计算无边框浮窗的理想逻辑尺寸（竖屏手机不加宽黑边，横屏 PC 不拉高黑边）。
fn compute_float_logical_size(vw: u32, vh: u32, mon_w: f64, mon_h: f64) -> (f64, f64) {
    let aspect = (f64::from(vw.max(1)) / f64::from(vh.max(1))).clamp(0.25, 4.0);
    let (max_w, max_h) = if vh > vw {
        ((mon_w * 0.72).max(260.0), (mon_h * 0.82).clamp(480.0, 860.0))
    } else {
        (
            (mon_w * 0.74).clamp(520.0, 1180.0),
            (mon_h * 0.78).clamp(320.0, 760.0),
        )
    };
    let mut tw = max_w;
    let mut th = tw / aspect;
    if th > max_h {
        th = max_h;
        tw = th * aspect;
    }
    (tw.max(220.0), th.max(220.0))
}

#[cfg(test)]
mod float_tests {
    use super::compute_float_logical_size;

    #[test]
    fn float_window_matches_portrait_phone_and_landscape_pc_aspect() {
        // REDMI Turbo 4 Pro (1280x2772) on 1680x1050 MacBook
        let (pw, ph) = compute_float_logical_size(1280, 2772, 1680.0, 1050.0);
        let phone_ratio = pw / ph;
        let expected_phone = 1280.0 / 2772.0;
        assert!((phone_ratio - expected_phone).abs() < 0.005);
        assert!(pw < 450.0 && (700.0..=865.0).contains(&ph));

        // 1920x1080 PC on 1680x1050 MacBook
        let (lw, lh) = compute_float_logical_size(1920, 1080, 1680.0, 1050.0);
        let pc_ratio = lw / lh;
        let expected_pc = 16.0 / 9.0;
        assert!((pc_ratio - expected_pc).abs() < 0.005);
        assert!(lw <= 1185.0 && lh <= 765.0);
    }
}
