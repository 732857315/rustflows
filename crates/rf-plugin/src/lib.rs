//! 插件接口与插件宿主（README §3.3）。
//!
//! 产品功能以插件形式接入同一程序：远程桌面、软件 KVM、SSH 终端、剪贴板与文件、
//! 远程音频、诊断等各是一个插件。插件在编译期静态链接，由 cargo feature 选择，
//! 各平台的编译预设决定包含哪些插件；不在运行时加载外部代码。
//!
//! 插件可以提供：
//!
//! - 清单（[`Manifest`]）：标识、名称、实现状态、使用的会话能力、支持的平台；
//! - 页面：用声明式 [`View`] 描述，统一 UI 负责渲染，所有平台外观一致；
//! - 命令行子命令（桌面平台）。
//!
//! 身份、配对、网络、授权与审计属于核心，不是插件；插件只能通过核心提供的接口工作。

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

pub use rf_platform::Os;
pub use rf_proto::{Capability, CapabilitySet};
pub use rf_ui_core::{
    ActionId, ArrangeScreen, ArrangeView, Badge, Block, DRAG_WINDOW, DeviceKind, FieldId,
    GridLayout, Item, Key, KeyInput, ListRow, MetricCard, Modifiers, OrbStatus, PageIcon, PageId,
    PageSpec, PlatformExtraEvent, RemoteOverlay, SHOW_SOFT_KEYBOARD, TOGGLE_FLOAT_PIN,
    TOGGLE_FLOAT_WINDOW, TOGGLE_FULLSCREEN, TabItem, TermRun, TerminalView, Tile, Tone,
    ToolbarAction, ToolbarTone, UiHost, UiRuntimeConfig, UiShortcut, VideoAdjust, VideoGridStyle,
    VideoGridTile, VideoInput, VideoSurface, View, Waker, set_hang_breadcrumb,
};

type DesktopLaunch = (Option<String>, Option<String>);

/// 内置插件稳定标识（用于跨插件能力探测，不依赖编译期 crate 耦合）。
pub const PLUGIN_DESKTOP: &str = "rustflows.desktop";
/// 内置终端插件稳定标识。
pub const PLUGIN_TERMINAL: &str = "rustflows.terminal";
/// 内置软件 KVM 插件稳定标识。
pub const PLUGIN_KVM: &str = "rustflows.kvm";

/// 远程控制活跃位标志：软件 KVM 当前正把输入路由到远端设备。
pub const BUSY_KVM_CONTROL: u32 = 1 << 0;
/// 远程控制活跃位标志：本机软件 KVM 被控端近期刚收到远端输入。
pub const BUSY_KVM_AGENT: u32 = 1 << 1;
/// 远程控制活跃位标志：远程桌面窗口正在查看/控制远端设备。
pub const BUSY_DESKTOP_VIEWER: u32 = 1 << 2;
/// 远程控制活跃位标志：本机远程桌面被控端有活跃会话（含远程查看、终端或文件传输）。
pub const BUSY_DESKTOP_AGENT: u32 = 1 << 3;
/// 远程控制活跃位标志：内置远程终端有运行中的会话。
pub const BUSY_TERMINAL: u32 = 1 << 4;

fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX - 1)) as u64
        + 1
}

/// 远程桌面活动流的真实协商与实显遥测摘要（供系统设置/头显状态页展示，取代固定写死的 60/90 FPS 文案）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamTelemetrySummary {
    /// 传输路由（例如 `"直连"` / `"P2P"` / `"中继"` / `"Git 兜底"`）。
    pub route: &'static str,
    /// 当前解码方式（例如 `"H.264 硬件"` / `"H.264 软件"` / `"RFT2 图块"` / `"等待首帧"`）。
    pub codec: &'static str,
    /// 协商目标帧率（FPS）。
    pub negotiated_fps: u32,
    /// 实际新帧显示帧率（FPS）。
    pub actual_fps: u32,
    /// 实测网络 RTT（毫秒）。
    pub rtt_ms: Option<u32>,
    /// 实显帧间隔 P50 / P95（毫秒）。
    pub frame_interval_p50_ms: Option<u32>,
    pub frame_interval_p95_ms: Option<u32>,
    /// 当前是否运行在独立 3D 空间面板模式（统计活动独立面板数）。
    pub spatial_panels: usize,
    /// 当前分辨率。
    pub width: u32,
    pub height: u32,
}

/// 跨插件启动总线与浮动提示（Toast）通道，在宿主与各插件之间共享。
#[derive(Clone, Default)]
pub struct AppBus {
    desktop_launches: Arc<Mutex<VecDeque<DesktopLaunch>>>,
    terminal_launches: Arc<Mutex<VecDeque<String>>>,
    toasts: Arc<Mutex<VecDeque<String>>>,
    page_focus: Arc<Mutex<Option<PageId>>>,
    active_page: Arc<Mutex<Option<&'static str>>>,
    restart_requested: Arc<AtomicBool>,
    restart_exe: Arc<Mutex<Option<PathBuf>>>,
    focus_requested: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
    device_online: Arc<Mutex<HashMap<String, bool>>>,
    update_available: Arc<Mutex<Option<(String, String)>>>,
    open_settings_tab: Arc<Mutex<Option<&'static str>>>,
    remote_busy_mask: Arc<AtomicU32>,
    last_remote_busy_ms: Arc<AtomicU64>,
    runtime_config: Arc<Mutex<UiRuntimeConfig>>,
    desktop_start_sharing: Arc<AtomicBool>,
    start_silent: Arc<AtomicBool>,
    exit_requested: Arc<AtomicBool>,
    pending_orb_pos: Arc<Mutex<Option<(u8, u8)>>>,
    installed_plugins: Arc<Mutex<BTreeSet<&'static str>>>,
    stream_telemetry: Arc<Mutex<Option<StreamTelemetrySummary>>>,
}

impl std::fmt::Debug for AppBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppBus")
            .field("restart_requested", &self.restart_requested.load(Ordering::Relaxed))
            .field("focus_requested", &self.focus_requested.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl AppBus {
    /// 创建新的应用总线。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录当前宿主已装配的插件标识集合（由 `HostBuilder::build` 自动注入）。
    pub fn set_installed_plugins(&self, ids: impl IntoIterator<Item = &'static str>) {
        let mut set = self
            .installed_plugins
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        set.clear();
        set.extend(ids);
    }

    /// 查询当前构建的宿主是否已装配指定插件（用于跨插件入口裁剪与优雅降级）。
    pub fn has_plugin(&self, id: &str) -> bool {
        self.installed_plugins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    /// 更新当前活动远程桌面流的真实协商与实显遥测（无活动流时传入 `None`）。
    pub fn set_stream_telemetry(&self, telemetry: Option<StreamTelemetrySummary>) {
        *self
            .stream_telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = telemetry;
    }

    /// 读取当前活动远程桌面流的真实协商与实显遥测。
    pub fn stream_telemetry(&self) -> Option<StreamTelemetrySummary> {
        self.stream_telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 请求跳转到远程桌面并连接目标设备（按指纹或地址）。
    pub fn launch_desktop(&self, fingerprint: Option<String>, addr: Option<String>) {
        self.desktop_launches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back((fingerprint, addr));
    }

    /// 取出一条待处理的远程桌面连接请求。
    pub fn take_desktop_launch(&self) -> Option<(Option<String>, Option<String>)> {
        self.desktop_launches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    /// 请求远程桌面插件确保本机已开启被控共享监听（用于 Android / Quest 一键授权屏幕共享后联动广播）。
    pub fn request_desktop_start_sharing(&self) {
        self.desktop_start_sharing.store(true, Ordering::SeqCst);
        let w = self.waker.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(waker) = w {
            waker();
        }
    }

    /// 取出并清除“确保开启桌面被控共享”请求。
    pub fn take_desktop_start_sharing(&self) -> bool {
        self.desktop_start_sharing.swap(false, Ordering::SeqCst)
    }

    /// 请求跳转到 SSH 终端并连接目标（如 `user@host` 或 `user@rf://...`）。
    pub fn launch_terminal(&self, target: impl Into<String>) {
        self.terminal_launches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(target.into());
    }

    /// 取出一条待处理的 SSH 终端连接请求。
    pub fn take_terminal_launch(&self) -> Option<String> {
        self.terminal_launches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    /// 发出一条短暂浮动提示（Toast）。
    pub fn toast(&self, message: impl Into<String>) {
        let mut q = self.toasts.lock().unwrap_or_else(PoisonError::into_inner);
        if q.len() >= 8 {
            q.pop_front();
        }
        q.push_back(message.into());
    }

    /// 取出下一条浮动提示。
    pub fn take_toast(&self) -> Option<String> {
        self.toasts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    /// 请求界面切换到指定页面。
    pub fn select_page(&self, page: PageId) {
        *self
            .page_focus
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(page);
    }

    /// 取出待切换的目标页面。
    pub fn take_page_focus(&self) -> Option<PageId> {
        self.page_focus
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// 记录当前正停留在哪个页面（供自动更新重启前保存现场）。
    pub fn set_active_page(&self, page: PageId) {
        *self
            .active_page
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(page.0);
    }

    /// 获取最近一次展示的页面标识。
    pub fn active_page(&self) -> Option<&'static str> {
        *self
            .active_page
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// 通知宿主与所有插件：即将执行自动更新重启，请优雅保存会话并释放端口，然后由启动层拉起 `exe`。
    pub fn request_update_restart(&self, exe: PathBuf) {
        *self
            .restart_exe
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(exe);
        self.restart_requested.store(true, Ordering::SeqCst);
    }

    /// 当前是否正处于自动更新重启流程中（供各插件在 `stop()` 中决定是否落盘会话恢复快照）。
    pub fn is_update_restarting(&self) -> bool {
        self.restart_requested.load(Ordering::SeqCst)
    }

    /// 取出待拉起的新版本可执行文件路径（在 UI 事件循环退出且全部端口释放后调用）。
    pub fn take_restart_exe(&self) -> Option<PathBuf> {
        self.restart_exe
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// 绑定界面唤醒器（由宿主在 `set_waker` 时注入），便于跨线程请求立刻唤醒事件循环。
    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker);
    }

    /// 请求将当前主窗口恢复并置前（用于桌面端单实例防重复启动）。
    pub fn request_window_focus(&self) {
        self.focus_requested.store(true, Ordering::SeqCst);
        let w = self.waker.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(waker) = w {
            waker();
        }
    }

    /// 取出并清除“恢复并置前窗口”请求。
    pub fn take_window_focus(&self) -> bool {
        self.focus_requested.swap(false, Ordering::SeqCst)
    }

    /// 无锁更新某类远程控制活跃位（`BUSY_*`）；用于阻止自动更新在操控中途强行重启。
    pub fn set_remote_busy(&self, bit: u32, active: bool) {
        if active {
            self.remote_busy_mask.fetch_or(bit, Ordering::AcqRel);
            self.last_remote_busy_ms
                .store(monotonic_ms(), Ordering::Release);
        } else {
            let prev = self.remote_busy_mask.fetch_and(!bit, Ordering::AcqRel);
            if prev & bit != 0 {
                self.last_remote_busy_ms
                    .store(monotonic_ms(), Ordering::Release);
            }
        }
    }

    /// 当前是否正处于远程控制活跃态，或刚结束尚未超过 `cooldown` 冷却期。
    pub fn is_remote_busy(&self, cooldown: Duration) -> bool {
        if self.remote_busy_mask.load(Ordering::Acquire) != 0 {
            return true;
        }
        let last = self.last_remote_busy_ms.load(Ordering::Acquire);
        if last == 0 || cooldown.is_zero() {
            return false;
        }
        let limit = cooldown.as_millis().min(u128::from(u64::MAX)) as u64;
        monotonic_ms().saturating_sub(last) < limit
    }

    /// 更新局域网/直连设备在线状态表（由 KVM 后台探测器同步，供远程桌面等插件复用）。
    pub fn set_device_online_map(&self, map: HashMap<String, bool>) {
        *self
            .device_online
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = map;
    }

    /// 查询某台设备的最近一次局域网探测结果；未探测或跨网设备返回 `None`。
    pub fn device_online(&self, fingerprint: &str) -> Option<bool> {
        self.device_online
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(fingerprint)
            .copied()
    }

    /// 设置或清除需要在首页提示的待处理更新（移动端/头显及桌面端自动替换失败时展示）。
    pub fn set_update_available(&self, info: Option<(String, String)>) {
        *self
            .update_available
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = info;
    }

    /// 读取当前待处理更新提示 `(tag, detail)`。
    pub fn update_available(&self) -> Option<(String, String)> {
        self.update_available
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 请求跳转到「设置」中的指定标签页（如 `"关于"`、`"键位"`）。
    pub fn open_settings_tab(&self, title: &'static str) {
        *self
            .open_settings_tab
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(title);
        self.select_page(SETTINGS);
    }

    /// 请求跳转到「设置 → 关于」查看或下载更新。
    pub fn open_update_page(&self) {
        self.open_settings_tab("关于");
    }

    /// 取出并清除待激活的设置标签页标题。
    pub fn take_open_settings_tab(&self) -> Option<&'static str> {
        self.open_settings_tab
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// 更新实时 UI / XR 运行时操控与缩放参数（即时生效，无需重启；保留本次启动的静默标记）。
    pub fn set_runtime_config(&self, mut cfg: UiRuntimeConfig) {
        cfg.start_silent = self.start_silent.load(Ordering::Acquire);
        *self
            .runtime_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cfg;
    }

    /// 读取当前 UI / XR 运行时操控与缩放参数。
    pub fn runtime_config(&self) -> UiRuntimeConfig {
        let mut cfg = *self
            .runtime_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cfg.start_silent = self.start_silent.load(Ordering::Acquire);
        cfg
    }

    /// 标记本次启动为“后台静默开启”（例如通过 `--silent` 或开机静默启动传入）。
    pub fn set_start_silent(&self, silent: bool) {
        self.start_silent.store(silent, Ordering::Release);
    }

    /// 请求彻底退出应用程序（绕过“关闭窗口退到后台”拦截，供悬浮球菜单与设置页使用）。
    pub fn request_exit(&self) {
        self.exit_requested.store(true, Ordering::SeqCst);
        let w = self.waker.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(waker) = w {
            waker();
        }
    }

    /// 是否已收到用户主动彻底退出请求。
    pub fn is_exit_requested(&self) -> bool {
        self.exit_requested.load(Ordering::Acquire)
    }

    /// 记录用户拖动悬浮球后的最新停靠边与纵向百分比，供系统插件落盘。
    pub fn note_orb_pos(&self, edge: u8, y_pct: u8) {
        let edge = edge.min(1);
        let y_pct = y_pct.clamp(5, 95);
        {
            let mut cfg = self
                .runtime_config
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            cfg.orb_edge = edge;
            cfg.orb_y_pct = y_pct;
        }
        *self
            .pending_orb_pos
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((edge, y_pct));
    }

    /// 取出并清除待落盘的悬浮球停靠位置 `(edge, y_pct)`。
    pub fn take_orb_pos(&self) -> Option<(u8, u8)> {
        self.pending_orb_pos
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// 统计当前已知局域网/直连在线设备数量。
    pub fn online_device_count(&self) -> u16 {
        let n = self
            .device_online
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|&&up| up)
            .count();
        n.min(usize::from(u16::MAX)) as u16
    }

    /// 复制文本到系统剪贴板并自动弹出浮动提示。
    pub fn copy_text(&self, text: &str, label: &str) -> bool {
        use rf_platform::PlatformBackend;
        let ok = rf_platform::platform_backend()
            .set_clipboard_text(text)
            .is_ok();
        if ok {
            self.toast(format!("已复制{label}"));
        } else {
            self.toast(format!("无法访问剪贴板，未能复制{label}"));
        }
        ok
    }
}

/// 插件的实现状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maturity {
    /// 可用。
    Ready,
    /// 已登记接口，功能尚未实现。
    NotImplemented,
}

impl Maturity {
    /// 显示文字。
    pub const fn label(self) -> &'static str {
        match self {
            Maturity::Ready => "可用",
            Maturity::NotImplemented => "尚未实现",
        }
    }
}

/// 插件清单。
#[derive(Debug, Clone)]
pub struct Manifest {
    /// 全局唯一标识，例如 `rustflows.desktop`。
    pub id: &'static str,
    /// 显示名称。
    pub name: &'static str,
    /// 一句话说明。
    pub summary: &'static str,
    /// 实现状态。
    pub maturity: Maturity,
    /// 插件的会话使用的能力（README §11.2），用于授权与审计展示。
    pub capabilities: CapabilitySet,
    /// 支持的操作系统。宿主拒绝在不支持的系统上加载。
    pub platforms: &'static [Os],
}

/// 全部平台。
pub const ALL_PLATFORMS: &[Os] = &Os::ALL;

/// 桌面平台。
pub const DESKTOP_PLATFORMS: &[Os] = &[Os::MacOs, Os::Windows, Os::Linux];

/// 插件提供的命令行子命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// 子命令名。
    pub name: &'static str,
    /// 说明。
    pub summary: &'static str,
}

/// 命令执行结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    /// 成功。
    Success,
    /// 执行了但结果为失败。
    Failure,
}

/// 插件接口。除 [`Plugin::manifest`] 外都有默认实现，插件只需实现自己用到的部分。
pub trait Plugin {
    /// 清单。
    fn manifest(&self) -> &Manifest;

    /// 插件提供的页面。
    fn pages(&self) -> Vec<PageSpec> {
        Vec::new()
    }

    /// 页面内容。
    fn view(&mut self, _page: PageId) -> View {
        View::new()
    }

    /// 处理页面内的操作。
    fn act(&mut self, _page: PageId, _action: ActionId) {}

    /// 插件提供的命令行子命令。
    fn commands(&self) -> Vec<CommandSpec> {
        Vec::new()
    }

    /// 执行子命令，输出写到 `out`。
    fn run_command(
        &mut self,
        _name: &str,
        _args: &[String],
        _out: &mut dyn Write,
    ) -> io::Result<CommandOutcome> {
        Ok(CommandOutcome::Failure)
    }

    /// 启动。宿主按注册顺序调用。
    fn start(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// 定期驱动。
    fn tick(&mut self, _now_ms: u64) {}

    /// 停止。宿主逆序调用。
    fn stop(&mut self) {}

    /// 页面中的输入框被编辑。
    fn field_changed(&mut self, _page: PageId, _field: FieldId, _value: String) {}

    /// 页面中的终端收到键盘输入。
    fn key_input(&mut self, _page: PageId, _input: KeyInput) {}

    /// 页面中的终端可显示的行列数变化。
    fn terminal_resize(&mut self, _page: PageId, _cols: u16, _rows: u16) {}

    /// 宿主转交的唤醒器：插件有新内容（例如远端输出）时调用，界面会尽快重绘。
    fn set_waker(&mut self, _waker: Waker) {}

    /// 屏幕排列中拖动一组屏幕。
    fn arrange_drag(&mut self, _page: PageId, _group: u32, _dx: f64, _dy: f64) {}

    /// 屏幕排列中松开拖动的组。
    fn arrange_drop(&mut self, _page: PageId, _group: u32) {}

    /// 页面中视频画面上的输入。
    fn video_input(&mut self, _page: PageId, _input: VideoInput) {}

    /// 页面中的终端滚动回看历史（正值向上看更早内容，负值向下）。
    fn terminal_scroll(&mut self, _page: PageId, _delta_lines: i32) {}

    /// 文件被拖放到窗口中，当前页面属于本插件。
    fn files_dropped(&mut self, _page: PageId, _paths: Vec<std::path::PathBuf>) {}

    /// 是否需要用户立即处理（例如同意请求）。返回 true 时界面切换到本插件的第一个页面。
    /// 应只在新情况出现时返回一次 true。
    fn wants_attention(&mut self) -> bool {
        false
    }

    /// 宿主“设置”页中本插件的一节：标题与内容。没有可设置的内容时返回 None。
    fn settings(&mut self) -> Option<(String, View)> {
        None
    }

    /// 宿主“设置”页中本插件可提供的多组分类设置（默认退化为单节 [`Plugin::settings`]）。
    fn settings_sections(&mut self) -> Vec<(String, View)> {
        self.settings().into_iter().collect()
    }

    /// 设置页中本插件那一节的操作。
    fn settings_act(&mut self, _action: ActionId) {}

    /// 设置页中本插件那一节的输入框被编辑。
    fn settings_field(&mut self, _field: FieldId, _value: String) {}

    /// 远程无缝切屏模式当前需要全屏置顶展示的远端画面叠加层。
    fn remote_overlay(&mut self) -> Option<RemoteOverlay> {
        None
    }

    /// 处理移动/头显外设触发的快捷操作（切屏、键盘、属性面板、布局、右键）。
    fn platform_shortcut(&mut self, _page: PageId, _shortcut: UiShortcut) {}
}

/// 构建宿主失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// 插件标识重复。
    #[error("插件标识重复：{0}")]
    DuplicatePlugin(&'static str),
    /// 页面标识重复。
    #[error("页面标识重复：{0}")]
    DuplicatePage(&'static str),
    /// 子命令重复或与保留命令冲突。
    #[error("子命令重复或与保留命令冲突：{0}")]
    DuplicateCommand(&'static str),
    /// 插件不支持当前操作系统。
    #[error("插件 {plugin} 不支持 {os}")]
    Unsupported {
        /// 插件标识。
        plugin: &'static str,
        /// 当前系统。
        os: &'static str,
    },
    #[error("插件 {plugin} 启动失败：{message}")]
    Lifecycle {
        plugin: &'static str,
        message: String,
    },
}

/// 宿主内置页面：概览。
pub const SETTINGS: PageId = PageId("settings");
/// 宿主内置页面：设备。
pub const DEVICES: PageId = PageId("devices");

/// 宿主构建器。
pub struct HostBuilder {
    product: String,
    version: String,
    os: Os,
    info: Vec<(String, String)>,
    about_info: Vec<(String, String)>,
    reserved: Vec<&'static str>,
    plugins: Vec<Box<dyn Plugin>>,
    bus: AppBus,
}

impl std::fmt::Debug for HostBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostBuilder")
            .field("product", &self.product)
            .field("plugins", &self.plugins.len())
            .finish_non_exhaustive()
    }
}

impl HostBuilder {
    /// 绑定与插件共享的应用总线（用于跨插件跳转与浮动提示）。
    #[must_use]
    pub fn bus(mut self, bus: AppBus) -> Self {
        self.bus = bus;
        self
    }
    /// 本机技术环境信息（显示在“诊断”页；无诊断插件时回退到“关于”页）。
    #[must_use]
    pub fn info(mut self, rows: Vec<(String, String)>) -> Self {
        self.info = rows;
        self
    }

    /// 面向用户的简洁本机概览（显示在“关于”页）。
    #[must_use]
    pub fn about_info(mut self, rows: Vec<(String, String)>) -> Self {
        self.about_info = rows;
        self
    }

    /// 程序自身占用的子命令名，插件不能使用。
    #[must_use]
    pub fn reserved_commands(mut self, names: &[&'static str]) -> Self {
        self.reserved.extend_from_slice(names);
        self
    }

    /// 加入一个插件。
    #[must_use]
    pub fn plugin(mut self, plugin: Box<dyn Plugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// 校验并构建宿主。
    pub fn build(self) -> Result<Host, HostError> {
        let mut ids = BTreeSet::new();
        let mut pages: BTreeSet<&'static str> = [SETTINGS.0, DEVICES.0].into_iter().collect();
        let mut commands: BTreeSet<&'static str> = self.reserved.iter().copied().collect();
        for p in &self.plugins {
            let m = p.manifest();
            if !ids.insert(m.id) {
                return Err(HostError::DuplicatePlugin(m.id));
            }
            if !m.platforms.contains(&self.os) {
                return Err(HostError::Unsupported {
                    plugin: m.id,
                    os: self.os.name(),
                });
            }
            for page in p.pages() {
                if !pages.insert(page.id.0) {
                    return Err(HostError::DuplicatePage(page.id.0));
                }
            }
            for c in p.commands() {
                if !commands.insert(c.name) {
                    return Err(HostError::DuplicateCommand(c.name));
                }
            }
        }
        self.bus
            .set_installed_plugins(self.plugins.iter().map(|p| p.manifest().id));
        Ok(Host {
            product: self.product,
            version: self.version,
            info: self.info,
            about_info: self.about_info,
            plugins: self.plugins,
            bus: self.bus,
            started: false,
            settings_tab: 0,
            settings_owner: std::collections::BTreeMap::new(),
        })
    }
}

const SETTINGS_TABS: [ActionId; 12] = [
    ActionId("host-settings-tab-0"),
    ActionId("host-settings-tab-1"),
    ActionId("host-settings-tab-2"),
    ActionId("host-settings-tab-3"),
    ActionId("host-settings-tab-4"),
    ActionId("host-settings-tab-5"),
    ActionId("host-settings-tab-6"),
    ActionId("host-settings-tab-7"),
    ActionId("host-settings-tab-8"),
    ActionId("host-settings-tab-9"),
    ActionId("host-settings-tab-10"),
    ActionId("host-settings-tab-11"),
];

fn register_settings_owner(
    blocks: &[Block],
    plugin_idx: usize,
    owner: &mut std::collections::BTreeMap<&'static str, usize>,
) {
    for block in blocks {
        match block {
            Block::Button { action, .. } | Block::Toggle { action, .. } => {
                owner.insert(action.0, plugin_idx);
            }
            Block::Notice { actions, .. } => {
                for (_, a, _) in actions {
                    owner.insert(a.0, plugin_idx);
                }
            }
            Block::Field { id, submit, .. } => {
                owner.insert(id.0, plugin_idx);
                if let Some(a) = submit {
                    owner.insert(a.0, plugin_idx);
                }
            }
            Block::Empty {
                button: Some((_, Some(a))),
                ..
            } => {
                owner.insert(a.0, plugin_idx);
            }
            Block::Tiles(tiles) => {
                for t in tiles {
                    if let Some((_, a)) = &t.action {
                        owner.insert(a.0, plugin_idx);
                    }
                    for (_, a) in &t.secondary_actions {
                        owner.insert(a.0, plugin_idx);
                    }
                }
            }
            Block::Tabs(tabs) => {
                for t in tabs {
                    owner.insert(t.action.0, plugin_idx);
                    if let Some(c) = t.close {
                        owner.insert(c.0, plugin_idx);
                    }
                }
            }
            Block::Toolbar { actions, .. } => {
                for a in actions {
                    owner.insert(a.action.0, plugin_idx);
                }
            }
            Block::Metrics(cards) => {
                for c in cards {
                    if let Some(a) = c.action {
                        owner.insert(a.0, plugin_idx);
                    }
                }
            }
            Block::ListRows(rows) => {
                for r in rows {
                    for (_, a, _) in &r.actions {
                        owner.insert(a.0, plugin_idx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// 插件宿主：汇总插件的页面与命令，并实现 [`UiHost`] 供统一 UI 使用。
pub struct Host {
    product: String,
    version: String,
    info: Vec<(String, String)>,
    about_info: Vec<(String, String)>,
    plugins: Vec<Box<dyn Plugin>>,
    bus: AppBus,
    started: bool,
    settings_tab: usize,
    /// 设置页中各操作与输入框属于哪个插件（构建设置页时记录）。
    settings_owner: std::collections::BTreeMap<&'static str, usize>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("product", &self.product)
            .field(
                "plugins",
                &self
                    .plugins
                    .iter()
                    .map(|p| p.manifest().id)
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

fn maturity_badge(m: Maturity) -> Badge {
    let tone = match m {
        Maturity::Ready => Tone::Positive,
        Maturity::NotImplemented => Tone::Neutral,
    };
    Badge::new(m.label(), tone)
}

impl Host {
    /// 开始构建宿主。
    pub fn builder(product: impl Into<String>, version: impl Into<String>, os: Os) -> HostBuilder {
        HostBuilder {
            product: product.into(),
            version: version.into(),
            os,
            info: Vec::new(),
            about_info: Vec::new(),
            reserved: Vec::new(),
            plugins: Vec::new(),
            bus: AppBus::new(),
        }
    }

    /// 获取宿主共享的跨插件总线（用于主循环退出后检查自动更新重启请求）。
    pub fn bus(&self) -> AppBus {
        self.bus.clone()
    }

    /// 已加载插件的清单。
    pub fn manifests(&self) -> impl Iterator<Item = &Manifest> {
        self.plugins.iter().map(|p| p.manifest())
    }

    /// 插件提供的全部子命令。
    pub fn commands(&self) -> Vec<CommandSpec> {
        self.plugins.iter().flat_map(|p| p.commands()).collect()
    }

    pub fn start(&mut self) -> Result<(), HostError> {
        if self.started {
            return Ok(());
        }
        for index in 0..self.plugins.len() {
            if let Err(error) = self.plugins[index].start() {
                let plugin = self.plugins[index].manifest().id;
                for loaded in self.plugins[..index].iter_mut().rev() {
                    loaded.stop();
                }
                return Err(HostError::Lifecycle {
                    plugin,
                    message: error.to_string(),
                });
            }
        }
        self.started = true;
        Ok(())
    }

    pub fn tick(&mut self, now_ms: u64) {
        if self.started {
            for (idx, plugin) in self.plugins.iter_mut().enumerate() {
                rf_ui_core::set_hang_breadcrumb(u8::try_from(idx + 1).unwrap_or(u8::MAX));
                plugin.tick(now_ms);
            }
            rf_ui_core::set_hang_breadcrumb(0);
        }
    }

    pub fn stop(&mut self) {
        if self.started {
            for (idx, plugin) in self.plugins.iter_mut().enumerate().rev() {
                rf_ui_core::set_hang_breadcrumb(u8::try_from(100 + idx + 1).unwrap_or(u8::MAX));
                plugin.stop();
            }
            rf_ui_core::set_hang_breadcrumb(0);
            self.started = false;
        }
    }

    /// 执行插件子命令。没有插件提供该命令时返回 None。
    pub fn run_command(
        &mut self,
        name: &str,
        args: &[String],
        out: &mut dyn Write,
    ) -> Option<io::Result<CommandOutcome>> {
        let plugin = self
            .plugins
            .iter_mut()
            .find(|p| p.commands().iter().any(|c| c.name == name))?;
        Some(plugin.run_command(name, args, out))
    }

    fn owner(&mut self, page: PageId) -> Option<&mut Box<dyn Plugin>> {
        self.plugins
            .iter_mut()
            .find(|p| p.pages().iter().any(|s| s.id == page))
    }

    /// 分类设置页：顶部标签栏按模块分组，同名分组自动合并，避免超长单列滚动。
    fn settings(&mut self) -> View {
        let mut owner = std::collections::BTreeMap::new();
        let mut groups: Vec<(String, Vec<Block>)> = Vec::new();
        for (i, p) in self.plugins.iter_mut().enumerate() {
            for (title, section) in p.settings_sections() {
                register_settings_owner(&section.blocks, i, &mut owner);
                if let Some((_, existing)) = groups.iter_mut().find(|(t, _)| *t == title) {
                    existing.extend(section.blocks);
                } else {
                    groups.push((title, section.blocks));
                }
            }
        }
        self.settings_owner = owner;

        let to_fields = |rows: &[(String, String)]| -> Vec<Item> {
            rows.iter()
                .map(|(label, value)| Item::Field {
                    label: label.clone(),
                    value: value.clone(),
                })
                .collect()
        };
        let tech_fields = to_fields(&self.info);
        let plugins: Vec<Item> = self
            .manifests()
            .map(|m| Item::Status {
                title: m.name.to_owned(),
                badge: maturity_badge(m.maturity),
                detail: m.summary.to_owned(),
            })
            .collect();

        // 若存在「诊断」标签页，将协议自检折叠到「关于」页底部，避免设置顶栏出现过多碎标签。
        let diag_blocks = groups
            .iter()
            .position(|(t, _)| t == "诊断")
            .map(|pos| groups.remove(pos).1);
        let has_diag = diag_blocks.is_some();

        let mut about = View::new();
        let about_rows = if !self.about_info.is_empty() {
            to_fields(&self.about_info)
        } else {
            tech_fields
        };
        if !about_rows.is_empty() {
            about = about.card(Some("关于本机"), about_rows);
        }
        if let Some(blocks) = diag_blocks {
            about = about.section("诊断与自检");
            about.blocks.extend(blocks);
        }
        if !has_diag && !plugins.is_empty() {
            about = about.card(Some("功能模块"), plugins);
        }
        // 若插件贡献了“关于”内容（例如版本更新），合并后固定放在最后一个标签页。
        let mut extra_about = Vec::new();
        if let Some(pos) = groups.iter().position(|(t, _)| t == "关于") {
            let (_, blocks) = groups.remove(pos);
            extra_about = blocks;
        }
        extra_about.extend(about.blocks);

        // 按清晰的产品职责排序，确保标签顺序不随插件注册顺序漂移。
        const ORDER: &[&str] = &["常规", "键位", "协同", "账号", "网络"];
        groups.sort_by_key(|(title, _)| {
            ORDER
                .iter()
                .position(|t| *t == title.as_str())
                .unwrap_or(ORDER.len())
        });
        groups.push(("关于".to_owned(), extra_about));

        if let Some(wanted) = self.bus.take_open_settings_tab()
            && let Some(pos) = groups.iter().position(|(t, _)| t == wanted)
        {
            self.settings_tab = pos;
        }
        if self.settings_tab >= groups.len() {
            self.settings_tab = 0;
        }

        let mut view = View::new();
        if groups.len() > 1 {
            let tab_items: Vec<TabItem> = groups
                .iter()
                .take(SETTINGS_TABS.len())
                .enumerate()
                .map(|(idx, (title, _))| TabItem {
                    label: title.clone(),
                    active: idx == self.settings_tab,
                    action: SETTINGS_TABS[idx],
                    badge: None,
                    close: None,
                })
                .collect();
            view = view.tabs(tab_items);
        }
        if let Some((_, blocks)) = groups.into_iter().nth(self.settings_tab) {
            view.blocks.extend(blocks);
        }
        view
    }

    fn devices(&self) -> View {
        View::new().empty(
            "还没有其他设备",
            "在本机用 git 或 gh 登录 GitHub / Gitee 后，同一账号的设备会出现在这里。",
            None,
        )
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

impl UiHost for Host {
    fn product(&self) -> String {
        self.product.clone()
    }

    fn version(&self) -> String {
        self.version.clone()
    }

    fn pages(&self) -> Vec<PageSpec> {
        let mut pages: Vec<PageSpec> = self.plugins.iter().flat_map(|p| p.pages()).collect();
        // 没有插件提供设备页时显示内置的设备页。
        if !pages.iter().any(|p| p.icon == PageIcon::Devices) {
            pages.push(PageSpec {
                id: DEVICES,
                title: "设备".to_owned(),
                order: 0,
                icon: PageIcon::Devices,
            });
        }
        pages.push(PageSpec {
            id: SETTINGS,
            title: "设置".to_owned(),
            order: 1000,
            icon: PageIcon::Settings,
        });
        pages.sort_by_key(|p| p.order);
        pages
    }

    fn view(&mut self, page: PageId) -> View {
        self.bus.set_active_page(page);
        match page {
            SETTINGS => self.settings(),
            DEVICES => self.devices(),
            other => match self.owner(other) {
                Some(p) => p.view(other),
                None => View::new().text("页面不存在。"),
            },
        }
    }

    fn act(&mut self, page: PageId, action: ActionId) {
        if page == SETTINGS {
            if let Some(tab) = SETTINGS_TABS.iter().position(|a| *a == action) {
                self.settings_tab = tab;
                return;
            }
            if self.settings_owner.is_empty() {
                let _ = self.settings();
            }
            if let Some(&i) = self.settings_owner.get(action.0)
                && let Some(p) = self.plugins.get_mut(i)
            {
                p.settings_act(action);
            }
            return;
        }
        if let Some(p) = self.owner(page) {
            p.act(page, action);
        }
    }

    fn tick(&mut self, now_ms: u64) {
        Host::tick(self, now_ms);
    }

    fn stop(&mut self) {
        Host::stop(self);
    }

    fn field_changed(&mut self, page: PageId, field: FieldId, value: String) {
        if page == SETTINGS {
            if self.settings_owner.is_empty() {
                let _ = self.settings();
            }
            if let Some(&i) = self.settings_owner.get(field.0)
                && let Some(p) = self.plugins.get_mut(i)
            {
                p.settings_field(field, value);
            }
            return;
        }
        if let Some(p) = self.owner(page) {
            p.field_changed(page, field, value);
        }
    }

    fn key_input(&mut self, page: PageId, input: KeyInput) {
        if let Some(p) = self.owner(page) {
            p.key_input(page, input);
        }
    }

    fn terminal_resize(&mut self, page: PageId, cols: u16, rows: u16) {
        if let Some(p) = self.owner(page) {
            p.terminal_resize(page, cols, rows);
        }
    }

    fn set_waker(&mut self, waker: Waker) {
        rf_platform::PlatformBackend::set_ime_waker(&rf_platform::platform_backend(), waker.clone());
        self.bus.set_waker(waker.clone());
        for p in &mut self.plugins {
            p.set_waker(waker.clone());
        }
    }

    fn arrange_drag(&mut self, page: PageId, group: u32, dx: f64, dy: f64) {
        if let Some(p) = self.owner(page) {
            p.arrange_drag(page, group, dx, dy);
        }
    }

    fn arrange_drop(&mut self, page: PageId, group: u32) {
        if let Some(p) = self.owner(page) {
            p.arrange_drop(page, group);
        }
    }

    fn video_input(&mut self, page: PageId, input: VideoInput) {
        if let Some(p) = self.owner(page) {
            p.video_input(page, input);
        }
    }

    fn files_dropped(&mut self, page: PageId, paths: Vec<std::path::PathBuf>) {
        if let Some(p) = self.owner(page) {
            p.files_dropped(page, paths);
        }
    }

    fn terminal_scroll(&mut self, page: PageId, delta_lines: i32) {
        if let Some(p) = self.owner(page) {
            p.terminal_scroll(page, delta_lines);
        }
    }

    fn clipboard_read(&mut self) -> Option<String> {
        use rf_platform::PlatformBackend;
        rf_platform::platform_backend().clipboard_text()
    }

    fn clipboard_write(&mut self, text: &str) -> bool {
        use rf_platform::PlatformBackend;
        rf_platform::platform_backend()
            .set_clipboard_text(text)
            .is_ok()
    }

    fn take_toast(&mut self) -> Option<String> {
        self.bus.take_toast()
    }

    fn attention(&mut self) -> Option<PageId> {
        if let Some(page) = self.bus.take_page_focus() {
            return Some(page);
        }
        self.plugins.iter_mut().find_map(|p| {
            if p.wants_attention() {
                p.pages().first().map(|s| s.id)
            } else {
                None
            }
        })
    }

    fn take_focus_request(&mut self) -> bool {
        self.bus.take_window_focus()
    }

    fn should_exit(&self) -> bool {
        self.bus.is_update_restarting() || self.bus.is_exit_requested()
    }

    fn remote_overlay(&mut self) -> Option<RemoteOverlay> {
        self.plugins.iter_mut().find_map(|p| p.remote_overlay())
    }

    fn configure_overlay_window(&mut self, title: &str, order_front: bool) {
        rf_platform::configure_overlay_window(title, order_front);
    }

    fn configure_orb_window(&mut self, title: &str, order_front: bool) {
        rf_platform::configure_orb_window(title, order_front);
    }

    fn orb_status(&self) -> OrbStatus {
        use rf_platform::PlatformBackend;
        OrbStatus {
            online_peers: self.bus.online_device_count(),
            remote_active: self.bus.is_remote_busy(Duration::ZERO),
            privacy_active: rf_platform::platform_backend().privacy_screen_active(),
        }
    }

    fn request_exit(&mut self) {
        self.bus.request_exit();
    }

    fn persist_orb_pos(&mut self, edge: u8, y_pct: u8) {
        self.bus.note_orb_pos(edge, y_pct);
    }

    fn move_to_background(&mut self) {
        rf_platform::move_app_to_background();
    }

    fn set_soft_keyboard(&mut self, visible: bool) {
        rf_platform::PlatformBackend::set_soft_keyboard(&rf_platform::platform_backend(), visible);
    }

    fn drain_platform_input(&mut self) -> Vec<KeyInput> {
        use rf_platform::{PlatformBackend, PlatformImeEvent, PlatformImeKey};
        rf_platform::platform_backend()
            .drain_ime_events()
            .into_iter()
            .map(|ev| match ev {
                PlatformImeEvent::Commit(text) => KeyInput::Text(text),
                PlatformImeEvent::Key(k) => KeyInput::Key {
                    key: match k {
                        PlatformImeKey::Backspace => Key::Backspace,
                        PlatformImeKey::Enter => Key::Enter,
                        PlatformImeKey::Tab => Key::Tab,
                        PlatformImeKey::Escape => Key::Escape,
                        PlatformImeKey::Delete => Key::Delete,
                        PlatformImeKey::Left => Key::Left,
                        PlatformImeKey::Right => Key::Right,
                        PlatformImeKey::Up => Key::Up,
                        PlatformImeKey::Down => Key::Down,
                    },
                    mods: Modifiers::default(),
                },
            })
            .collect()
    }

    fn drain_platform_extra_events(&mut self) -> Vec<PlatformExtraEvent> {
        use rf_platform::{PlatformBackend, PlatformInputEvent, PlatformShortcut};
        rf_platform::platform_backend()
            .drain_platform_input_events()
            .into_iter()
            .map(|ev| match ev {
                PlatformInputEvent::Scroll { dx, dy } => PlatformExtraEvent::Scroll { dx, dy },
                PlatformInputEvent::MouseButton { button, pressed } => {
                    PlatformExtraEvent::MouseButton { button, pressed }
                }
                PlatformInputEvent::Thumbstick {
                    x,
                    y,
                    right_stick,
                } => PlatformExtraEvent::Thumbstick {
                    x,
                    y,
                    right_stick,
                },
                PlatformInputEvent::Shortcut(s) => PlatformExtraEvent::Shortcut(match s {
                    PlatformShortcut::PrevScreen => UiShortcut::PrevScreen,
                    PlatformShortcut::NextScreen => UiShortcut::NextScreen,
                    PlatformShortcut::ToggleKeyboard => UiShortcut::ToggleKeyboard,
                    PlatformShortcut::TogglePropsPanel => UiShortcut::TogglePropsPanel,
                    PlatformShortcut::ToggleLayout => UiShortcut::ToggleLayout,
                    PlatformShortcut::RightClick => UiShortcut::RightClick,
                }),
            })
            .collect()
    }

    fn runtime_config(&self) -> UiRuntimeConfig {
        self.bus.runtime_config()
    }

    fn platform_shortcut(&mut self, page: PageId, shortcut: UiShortcut) {
        if let Some(p) = self.owner(page) {
            p.platform_shortcut(page, shortcut);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Demo {
        manifest: Manifest,
        clicks: u32,
        toggles: u32,
    }

    /// 只有设置、没有页面的插件。
    struct SettingsOnly(Demo);

    impl Plugin for SettingsOnly {
        fn manifest(&self) -> &Manifest {
            &self.0.manifest
        }
        fn settings(&mut self) -> Option<(String, View)> {
            self.0.settings()
        }
        fn settings_act(&mut self, action: ActionId) {
            self.0.settings_act(action);
        }
    }

    /// 提供设备页的插件。
    struct DevicesDemo(Demo);

    impl Plugin for DevicesDemo {
        fn manifest(&self) -> &Manifest {
            &self.0.manifest
        }
        fn pages(&self) -> Vec<PageSpec> {
            vec![PageSpec {
                id: PageId("my-devices"),
                title: "设备".into(),
                order: 0,
                icon: PageIcon::Devices,
            }]
        }
    }

    const PAGE: PageId = PageId("demo");
    const CLICK: ActionId = ActionId("click");

    fn demo(id: &'static str, platforms: &'static [Os]) -> Box<dyn Plugin> {
        Box::new(Demo {
            manifest: Manifest {
                id,
                name: "演示",
                summary: "测试用插件",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY.with(Capability::View),
                platforms,
            },
            clicks: 0,
            toggles: 0,
        })
    }

    impl Plugin for Demo {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
        fn pages(&self) -> Vec<PageSpec> {
            vec![PageSpec {
                id: PAGE,
                title: "演示".into(),
                order: 50,
                icon: PageIcon::Generic,
            }]
        }
        fn view(&mut self, _page: PageId) -> View {
            View::new().text(format!("点击 {} 次", self.clicks))
        }
        fn act(&mut self, _page: PageId, action: ActionId) {
            if action == CLICK {
                self.clicks += 1;
            }
        }
        fn settings(&mut self) -> Option<(String, View)> {
            let action = if self.manifest.id == "demo" {
                ActionId("toggle-demo")
            } else {
                ActionId("toggle-other")
            };
            Some((
                self.manifest.name.to_owned(),
                View::new().toggle(
                    format!("开关 {}：{}", self.manifest.id, self.toggles),
                    "",
                    self.toggles % 2 == 1,
                    action,
                ),
            ))
        }
        fn settings_act(&mut self, _action: ActionId) {
            self.toggles += 1;
        }
        fn commands(&self) -> Vec<CommandSpec> {
            vec![CommandSpec {
                name: "demo",
                summary: "演示命令",
            }]
        }
        fn run_command(
            &mut self,
            _name: &str,
            args: &[String],
            out: &mut dyn Write,
        ) -> io::Result<CommandOutcome> {
            writeln!(out, "参数 {}", args.len())?;
            Ok(CommandOutcome::Success)
        }
    }

    fn host(plugins: Vec<Box<dyn Plugin>>) -> Result<Host, HostError> {
        plugins
            .into_iter()
            .fold(
                Host::builder("RustFlows", "0.0.0", Os::current()),
                |b, p| b.plugin(p),
            )
            .reserved_commands(&["info"])
            .build()
    }

    #[test]
    fn plugin_pages_actions_and_commands_are_routed() {
        let mut h = host(vec![demo("demo", ALL_PLATFORMS)]).unwrap();
        let ids: Vec<_> = h.pages().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![DEVICES, PAGE, SETTINGS]);
        h.act(PAGE, CLICK);
        assert_eq!(h.view(PAGE), View::new().text("点击 1 次"));

        let mut out = Vec::new();
        let r = h
            .run_command("demo", &["x".into()], &mut out)
            .unwrap()
            .unwrap();
        assert_eq!(r, CommandOutcome::Success);
        assert_eq!(String::from_utf8(out).unwrap(), "参数 1\n");
        assert!(h.run_command("nope", &[], &mut Vec::new()).is_none());
    }

    #[test]
    fn settings_collects_plugin_sections_and_routes_their_actions() {
        let other = Demo {
            manifest: Manifest {
                id: "other",
                name: "另一个",
                summary: "",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY,
                platforms: ALL_PLATFORMS,
            },
            clicks: 0,
            toggles: 0,
        };
        let mut h = host(vec![
            demo("demo", ALL_PLATFORMS),
            Box::new(SettingsOnly(other)),
        ])
        .unwrap();
        let v = h.view(SETTINGS);
        let text = format!("{v:?}");
        assert!(text.contains("演示") && text.contains("另一个") && text.contains("关于"));
        // 第一个插件的设置开关只交给第一个插件；支持分类标签切换。
        h.act(SETTINGS, ActionId("toggle-demo"));
        h.act(SETTINGS, ActionId("toggle-demo"));
        h.act(SETTINGS, ActionId("toggle-other"));
        let v0 = format!("{:?}", h.view(SETTINGS));
        assert!(v0.contains("开关 demo：2"), "{v0}");
        h.act(SETTINGS, SETTINGS_TABS[1]);
        let v1 = format!("{:?}", h.view(SETTINGS));
        assert!(v1.contains("开关 other：1"), "{v1}");
        h.act(SETTINGS, SETTINGS_TABS[2]);
        let v2 = format!("{:?}", h.view(SETTINGS));
        assert!(v2.contains("可用"), "{v2}");
    }

    #[test]
    fn builtin_devices_page_yields_to_a_plugin_devices_page() {
        let mut d = Demo {
            manifest: Manifest {
                id: "dev",
                name: "设备",
                summary: "",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY,
                platforms: ALL_PLATFORMS,
            },
            clicks: 0,
            toggles: 0,
        };
        d.manifest.id = "dev";
        let h = host(vec![Box::new(DevicesDemo(d))]).unwrap();
        let ids: Vec<_> = h.pages().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![PageId("my-devices"), SETTINGS]);
    }

    #[test]
    fn conflicts_are_rejected() {
        assert_eq!(
            host(vec![demo("a", ALL_PLATFORMS), demo("a", ALL_PLATFORMS)]).unwrap_err(),
            HostError::DuplicatePlugin("a")
        );
        assert_eq!(
            host(vec![demo("a", ALL_PLATFORMS), demo("b", ALL_PLATFORMS)]).unwrap_err(),
            HostError::DuplicatePage("demo")
        );
        let other_os: &'static [Os] = if Os::current() == Os::Ios {
            &[Os::Android]
        } else {
            &[Os::Ios]
        };
        assert!(matches!(
            host(vec![demo("a", other_os)]).unwrap_err(),
            HostError::Unsupported { plugin: "a", .. }
        ));
    }

    #[test]
    fn reserved_commands_cannot_be_taken() {
        struct Taker(Manifest);
        impl Plugin for Taker {
            fn manifest(&self) -> &Manifest {
                &self.0
            }
            fn commands(&self) -> Vec<CommandSpec> {
                vec![CommandSpec {
                    name: "info",
                    summary: "",
                }]
            }
        }
        let p = Taker(Manifest {
            id: "taker",
            name: "",
            summary: "",
            maturity: Maturity::Ready,
            capabilities: CapabilitySet::EMPTY,
            platforms: ALL_PLATFORMS,
        });
        assert_eq!(
            host(vec![Box::new(p)]).unwrap_err(),
            HostError::DuplicateCommand("info")
        );
    }

    struct Lifecycle {
        manifest: Manifest,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail: bool,
    }

    impl Plugin for Lifecycle {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }

        fn start(&mut self) -> io::Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("start:{}", self.manifest.id));
            if self.fail {
                return Err(io::Error::other("injected start failure"));
            }
            Ok(())
        }

        fn tick(&mut self, _now_ms: u64) {
            self.log
                .lock()
                .unwrap()
                .push(format!("tick:{}", self.manifest.id));
        }

        fn stop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push(format!("stop:{}", self.manifest.id));
        }
    }

    fn lifecycle(
        id: &'static str,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        fail: bool,
    ) -> Box<dyn Plugin> {
        Box::new(Lifecycle {
            manifest: Manifest {
                id,
                name: id,
                summary: "",
                maturity: Maturity::Ready,
                capabilities: CapabilitySet::EMPTY,
                platforms: ALL_PLATFORMS,
            },
            log,
            fail,
        })
    }

    #[test]
    fn lifecycle_starts_ticks_and_stops_in_reverse_order() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = host(vec![
            lifecycle("a", log.clone(), false),
            lifecycle("b", log.clone(), false),
        ])
        .unwrap();
        host.start().unwrap();
        host.start().unwrap();
        host.tick(10);
        host.stop();
        host.stop();
        assert_eq!(
            *log.lock().unwrap(),
            ["start:a", "start:b", "tick:a", "tick:b", "stop:b", "stop:a"]
        );
    }

    #[test]
    fn failed_start_rolls_back_started_plugins() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = host(vec![
            lifecycle("a", log.clone(), false),
            lifecycle("b", log.clone(), true),
        ])
        .unwrap();
        assert!(matches!(
            host.start(),
            Err(HostError::Lifecycle { plugin: "b", .. })
        ));
        assert_eq!(*log.lock().unwrap(), ["start:a", "start:b", "stop:a"]);
        host.tick(1);
        host.stop();
        assert_eq!(log.lock().unwrap().len(), 3);
    }

    #[test]
    fn remote_busy_flags_and_cooldown() {
        let bus = AppBus::new();
        assert!(!bus.is_remote_busy(Duration::from_secs(8)));
        bus.set_remote_busy(BUSY_KVM_CONTROL, true);
        bus.set_remote_busy(BUSY_TERMINAL, true);
        assert!(bus.is_remote_busy(Duration::ZERO));
        bus.set_remote_busy(BUSY_KVM_CONTROL, false);
        assert!(bus.is_remote_busy(Duration::ZERO));
        bus.set_remote_busy(BUSY_TERMINAL, false);
        assert!(!bus.is_remote_busy(Duration::ZERO));
        assert!(bus.is_remote_busy(Duration::from_secs(8)));
    }

    #[test]
    fn host_builder_populates_bus_installed_plugins() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let host = host(vec![lifecycle(PLUGIN_KVM, log, false)]).unwrap();
        assert!(host.bus().has_plugin(PLUGIN_KVM));
        assert!(!host.bus().has_plugin(PLUGIN_DESKTOP));
        assert!(!host.bus().has_plugin(PLUGIN_TERMINAL));
    }
}
