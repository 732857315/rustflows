//! 统一 UI（README §4.1）：所有平台共用同一套窗口、输入、布局、控件和渲染代码。
//!
//! - 窗口与输入：winit（macOS、Windows、Linux X11/Wayland、Android、iOS）；
//! - 渲染：wgpu（Metal、DX12、Vulkan、GLES），圆角矩形由自有着色器绘制；
//! - 文字：glyphon / cosmic-text，使用系统中文字体；
//! - 布局：逻辑宽度 ≥ 720 时左侧导航，否则底部标签栏，同一套代码适配桌面与手机。
//!
//! 页面内容由插件宿主以声明式 `View` 提供（`rf-ui-core`），本 crate 只负责呈现和输入，
//! 不包含任何业务页面。

mod app;
mod hid;
mod orb;
mod render;
mod scene;
mod snapshot;
mod text;
mod theme;
mod watchdog;

pub use rf_ui_core::register_stall_sampler;
pub use snapshot::{Snapshot, SnapshotOptions, snapshot_png};

#[cfg(target_os = "android")]
pub use winit::platform::android::activity::AndroidApp;

use rf_ui_core::UiHost;
use winit::event_loop::EventLoop;

/// UI 错误。
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    /// 事件循环。
    #[error("事件循环错误：{0}")]
    EventLoop(#[from] winit::error::EventLoopError),
    /// 创建窗口。
    #[error("无法创建窗口：{0}")]
    Window(#[from] winit::error::OsError),
    /// 创建绘制表面。
    #[error("无法创建绘制表面：{0}")]
    CreateSurface(#[from] wgpu::CreateSurfaceError),
    /// 绘制表面错误。
    #[error("绘制表面错误：{0}")]
    Surface(String),
    /// 没有可用的 GPU 适配器。
    #[error("没有可用的 GPU 适配器：{0}")]
    Adapter(#[from] wgpu::RequestAdapterError),
    /// 创建 GPU 设备。
    #[error("无法创建 GPU 设备：{0}")]
    Device(#[from] wgpu::RequestDeviceError),
    /// 表面不支持任何格式。
    #[error("绘制表面不支持任何像素格式")]
    NoSurfaceFormat,
    /// 文字排版。
    #[error("文字准备失败：{0}")]
    TextPrepare(#[from] glyphon::PrepareError),
    /// 文字绘制。
    #[error("文字绘制失败：{0}")]
    TextRender(#[from] glyphon::RenderError),
    /// 读回像素。
    #[error("读回像素失败：{0}")]
    Readback(String),
    /// PNG 编码。
    #[error("PNG 编码失败：{0}")]
    Png(#[from] png::EncodingError),
    /// 截图参数不正确。
    #[error("截图参数不正确：{0}")]
    Snapshot(String),
}

/// 在桌面平台和 iOS 上运行界面，直到窗口关闭。iOS 上本函数不会返回。
pub fn run(host: Box<dyn UiHost>) -> Result<(), UiError> {
    let event_loop = EventLoop::<app::Wake>::with_user_event().build()?;
    run_loop(event_loop, host)
}

/// 把唤醒器交给宿主后运行事件循环。插件在任意线程调用唤醒器都会让界面尽快刷新。
fn run_loop(event_loop: EventLoop<app::Wake>, host: Box<dyn UiHost>) -> Result<(), UiError> {
    run_loop_zoomed(event_loop, host, 1.0)
}

fn run_loop_zoomed(
    event_loop: EventLoop<app::Wake>,
    host: Box<dyn UiHost>,
    zoom: f32,
) -> Result<(), UiError> {
    run_loop_with_lifecycle(event_loop, host, zoom, None, None)
}

type ExitWaker = std::sync::Arc<dyn Fn() + Send + Sync>;
type RegisterExit = Box<dyn FnOnce(ExitWaker)>;
type DestroyCheck = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

fn run_loop_with_lifecycle(
    event_loop: EventLoop<app::Wake>,
    mut host: Box<dyn UiHost>,
    zoom: f32,
    register_exit: Option<RegisterExit>,
    destroy_check: Option<DestroyCheck>,
) -> Result<(), UiError> {
    let proxy = std::sync::Arc::new(std::sync::Mutex::new(event_loop.create_proxy()));
    if let Some(register) = register_exit {
        let exit_proxy = proxy.clone();
        // 退出唤醒绝不参与 wake_pending 合并，确保 Android onDestroy 无论队列是否繁忙都能立即唤醒退出。
        register(std::sync::Arc::new(move || {
            if let Ok(p) = exit_proxy.lock() {
                let _ = p.send_event(app::Wake::Destroy);
            }
        }));
    }
    // 合并高频网络包与键鼠切换唤醒：事件队列中同时最多只排队一条 Wake::Host，避免消息队列洪泛卡死 UI。
    let wake_pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pending_tx = wake_pending.clone();
    host.set_waker(std::sync::Arc::new(move || {
        if !pending_tx.swap(true, std::sync::atomic::Ordering::AcqRel)
            && let Ok(p) = proxy.lock()
            && p.send_event(app::Wake::Host).is_err()
        {
            pending_tx.store(false, std::sync::atomic::Ordering::Release);
        }
    }));
    let _watchdog = watchdog::Watchdog::start(host.version());
    let mut app = app::App::new(host, wake_pending, _watchdog.handle());
    app.set_base_zoom(zoom);
    app.set_destroy_check(destroy_check);
    let res = event_loop.run_app(&mut app);
    // 无论事件循环因何路径返回，均立刻停止宿主插件与监听端口，避免 Android 重建 Activity 时端口冲突或旧句柄残留。
    app.teardown_host();
    res?;
    app.error.map_or(Ok(()), Err)
}

/// 在 Android 上运行界面。由 NativeActivity 的 `android_main` 调用。
/// `zoom` 为额外放大倍数：头显（Meta Quest 等）用手柄射线或手势点击，需要更大的目标。
#[cfg(target_os = "android")]
pub fn run_android(android: AndroidApp, host: Box<dyn UiHost>, zoom: f32) -> Result<(), UiError> {
    use winit::platform::android::EventLoopBuilderExtAndroid;
    let event_loop = EventLoop::<app::Wake>::with_user_event()
        .with_android_app(android)
        .build()?;
    run_loop_zoomed(event_loop, host, zoom)
}

/// 在 Android 上运行界面并绑定 `onDestroy` 即时退出唤醒与代际检测，彻底消除 Activity 重建 ANR。
#[cfg(target_os = "android")]
pub fn run_android_with_lifecycle(
    android: AndroidApp,
    host: Box<dyn UiHost>,
    zoom: f32,
    register_exit: impl FnOnce(std::sync::Arc<dyn Fn() + Send + Sync>) + 'static,
    destroy_check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<(), UiError> {
    use winit::platform::android::EventLoopBuilderExtAndroid;
    let event_loop = EventLoop::<app::Wake>::with_user_event()
        .with_android_app(android)
        .build()?;
    run_loop_with_lifecycle(
        event_loop,
        host,
        zoom,
        Some(Box::new(register_exit)),
        Some(destroy_check),
    )
}
