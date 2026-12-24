//! 平台选择（README §3.1、§5.2）。
//!
//! 同一份代码按编译目标自动选用对应的 `rf-sys-*` 后端，上层代码只依赖本 crate，
//! 不直接写平台判断。
//!
//! [`OsLimits`] 描述的是**操作系统本身允许什么**，例如 iOS 不允许第三方 App
//! 向其他 App 注入输入。这些限制来自公开资料，尚未在本项目中逐项验证。
//! 平台层是否已经实现，见 [`backend_implemented`]。

pub use rf_platform_api::{
    AUDIO_CHANNELS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, AccessibilityOpenResult,
    AccessibilityStatus, AudioCapture, AudioFormat, AudioPlayback, AudioVolume,
    BackendCapabilities, BackendInfo, CaptureHandler, CaptureVerdict, CapturedInput, DeviceProfile,
    DisplayDesc, EncodedVideo, FormFactor, InputCapture, InputInjector, LocalKeymapSpec,
    Permission, PermissionState, PlatformBackend, PlatformError, PlatformImeEvent, PlatformImeKey,
    PlatformInputEvent, PlatformShortcut, ScreenFrame, ScreenRect, ScreenStream, SpatialPanelEvent,
    SpatialPanelPropKind, SpatialPanelProps, SystemAction, VideoDecoder, VideoEncoder,
};
use rf_proto::{Capability, CapabilitySet};

#[cfg(target_os = "macos")]
use rf_sys_mac as backend;

#[cfg(target_os = "windows")]
use rf_sys_win as backend;

#[cfg(target_os = "linux")]
use rf_sys_linux as backend;

#[cfg(target_os = "android")]
use rf_sys_android as backend;

#[cfg(target_os = "ios")]
use rf_sys_ios as backend;

#[cfg(not(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    target_os = "android",
    target_os = "ios"
)))]
compile_error!("RustFlows 支持的目标操作系统为 macOS、Windows、Linux、Android、iOS");

/// 目标操作系统。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Os {
    /// macOS。
    MacOs,
    /// Windows。
    Windows,
    /// Linux（不含 Android）。
    Linux,
    /// Android。
    Android,
    /// iOS / iPadOS。
    Ios,
}

/// 被控端可以注入的输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentInput {
    /// 键盘（HID 物理键）和指针都可以注入。
    KeyboardAndPointer,
    /// 只能通过系统无障碍接口模拟触摸手势，不能注入物理键。
    GesturesOnly,
    /// 系统不提供注入接口，只能被观看。
    None,
}

/// 操作系统对各角色的限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsLimits {
    /// 被控端的输入注入能力。
    pub agent_input: AgentInput,
    /// 能否全局捕获本地键鼠（软件 KVM 的源端）。
    pub global_input_capture: bool,
    /// 能否作为常驻服务运行（Relay / Rendezvous 服务器）。
    pub long_running_service: bool,
    /// 是否有命令行入口（移动平台由 App 外壳调用库入口）。
    pub command_line: bool,
}

impl Os {
    /// 全部支持的操作系统。
    pub const ALL: [Os; 5] = [Os::MacOs, Os::Windows, Os::Linux, Os::Android, Os::Ios];

    /// 当前编译目标的操作系统。
    pub const fn current() -> Os {
        #[cfg(target_os = "macos")]
        let os = Os::MacOs;
        #[cfg(target_os = "windows")]
        let os = Os::Windows;
        #[cfg(target_os = "linux")]
        let os = Os::Linux;
        #[cfg(target_os = "android")]
        let os = Os::Android;
        #[cfg(target_os = "ios")]
        let os = Os::Ios;
        os
    }

    /// 显示名称。
    pub const fn name(self) -> &'static str {
        match self {
            Os::MacOs => "macOS",
            Os::Windows => "Windows",
            Os::Linux => "Linux",
            Os::Android => "Android",
            Os::Ios => "iOS",
        }
    }

    /// 线上标识，与 `std::env::consts::OS` 相同（握手中的 `platform` 字段）。
    pub const fn id(self) -> &'static str {
        match self {
            Os::MacOs => "macos",
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::Android => "android",
            Os::Ios => "ios",
        }
    }

    /// 由线上标识识别系统；未知或为空时为 None。
    pub fn from_id(id: &str) -> Option<Os> {
        Os::ALL.into_iter().find(|os| os.id() == id)
    }

    /// 是否为 Apple 系统：快捷键用 Command，而不是 Ctrl。
    pub const fn is_apple(self) -> bool {
        matches!(self, Os::MacOs | Os::Ios)
    }

    /// 是否为移动平台。
    pub const fn is_mobile(self) -> bool {
        matches!(self, Os::Android | Os::Ios)
    }

    /// 操作系统限制（README §5.2 平台角色矩阵）。
    pub const fn limits(self) -> OsLimits {
        match self {
            Os::MacOs | Os::Windows | Os::Linux => OsLimits {
                agent_input: AgentInput::KeyboardAndPointer,
                global_input_capture: true,
                long_running_service: true,
                command_line: true,
            },
            Os::Android => OsLimits {
                agent_input: AgentInput::GesturesOnly,
                global_input_capture: false,
                long_running_service: false,
                command_line: false,
            },
            Os::Ios => OsLimits {
                agent_input: AgentInput::None,
                global_input_capture: false,
                long_running_service: false,
                command_line: false,
            },
        }
    }

    /// 该系统上的被控端最多能授予的能力。同意框授予的能力必须与之取交集。
    ///
    /// 目前只排除操作系统明确不提供的能力；其他能力是否可用由平台后端在运行时报告。
    pub const fn agent_capability_ceiling(self) -> CapabilitySet {
        let mut all = CapabilitySet::EMPTY;
        let mut i = 0;
        while i < Capability::ALL.len() {
            all = all.with(Capability::ALL[i]);
            i += 1;
        }
        match self.limits().agent_input {
            AgentInput::None => all.without(Capability::Input),
            AgentInput::KeyboardAndPointer | AgentInput::GesturesOnly => all,
        }
    }
}

/// 左 Ctrl、左 Command/Win、右 Ctrl、右 Command/Win 的 HID usage。
const LEFT_CTRL: u16 = 0xE0;
const LEFT_GUI: u16 = 0xE3;
const RIGHT_CTRL: u16 = 0xE4;
const RIGHT_GUI: u16 = 0xE7;

/// 控制另一种系统时的快捷键修饰键：Apple 系统用 Command 做复制粘贴等快捷键，Windows、Linux
/// 和 Android 用 Ctrl。两端一边是 Apple、一边不是时互换 Ctrl 与 Command/Win，这样在 Mac 上按
/// ⌘C 控制 Windows 时对方收到 Ctrl+C，反过来在 Windows 上按 Ctrl+C 控制 Mac 时对方收到 ⌘C。
/// 对方系统未知（旧版本）时不改变。
pub fn shortcut_key(local: Os, peer: Option<Os>, usage: u16) -> u16 {
    match peer {
        Some(peer) if local.is_apple() != peer.is_apple() => match usage {
            LEFT_CTRL => LEFT_GUI,
            LEFT_GUI => LEFT_CTRL,
            RIGHT_CTRL => RIGHT_GUI,
            RIGHT_GUI => RIGHT_CTRL,
            other => other,
        },
        _ => usage,
    }
}

/// Windows GUI 子系统进程执行 CLI 子命令时静默附着父终端；双击或开机自启不弹黑窗。
pub fn attach_parent_console() {
    #[cfg(target_os = "windows")]
    backend::attach_parent_console();
}

/// 为当前桌面应用进程设置图标（macOS 裸二进制启动时写入 Dock 图标）。
pub fn set_app_icon_png(png_bytes: &[u8]) {
    #[cfg(target_os = "macos")]
    backend::set_app_icon_png(png_bytes);
    #[cfg(not(target_os = "macos"))]
    let _ = png_bytes;
}

/// 将远程无缝切屏叠加窗提升到系统栏与全屏应用之上（macOS 使用 `NSScreenSaverWindowLevel` +
/// `FullScreenAuxiliary`；Windows 强化 `HWND_TOPMOST`；其他平台由 winit 默认处理）。
pub fn configure_overlay_window(title: &str, order_front: bool) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    backend::configure_overlay_window(title, order_front);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (title, order_front);
}

/// 将快捷小悬浮球窗口配置为透明无阴影、不占任务栏且跨全屏悬浮（macOS / Windows 原生强化）。
pub fn configure_orb_window(title: &str, order_front: bool) {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    backend::configure_orb_window(title, order_front);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (title, order_front);
}

/// 控制 Android / Meta Quest 系统级跨应用悬浮球与后台常驻服务（桌面与 iOS 端由统一 UI 渲染，此处为空操作）。
pub fn set_system_floating_orb(enabled: bool, auto_hide: bool) {
    #[cfg(target_os = "android")]
    backend::set_system_floating_orb(enabled, auto_hide);
    #[cfg(not(target_os = "android"))]
    let _ = (enabled, auto_hide);
}

/// 检查当前平台是否已具备系统级跨应用悬浮窗权限（桌面端与 iOS 无需额外权限，Android/Quest 查 `canDrawOverlays`）。
pub fn has_system_overlay_permission() -> bool {
    #[cfg(target_os = "android")]
    {
        backend::has_system_overlay_permission()
    }
    #[cfg(not(target_os = "android"))]
    {
        true
    }
}

/// 在 Android / Meta Quest 上打开系统“显示在其他应用上层”授权页面。
pub fn request_system_overlay_permission() -> bool {
    #[cfg(target_os = "android")]
    {
        backend::request_system_overlay_permission()
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

/// 设置 Android / Meta Quest 开机静默后台自启（供 `BootReceiver` 读取）。
pub fn set_mobile_boot_autostart(enabled: bool) {
    #[cfg(target_os = "android")]
    backend::set_mobile_boot_autostart(enabled);
    #[cfg(not(target_os = "android"))]
    let _ = enabled;
}

/// 读取 Android / Meta Quest 开机静默后台自启是否开启。
pub fn mobile_boot_autostart() -> bool {
    #[cfg(target_os = "android")]
    {
        backend::mobile_boot_autostart()
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

/// 将当前移动/头显应用静默退到后台运行（保持监听、反向驻留与系统悬浮球在线）。
pub fn move_app_to_background() {
    #[cfg(target_os = "android")]
    backend::move_app_to_background();
}

/// 在桌面 GUI 主线程上构造平台级卡顿采样器（目前 Windows 支持无锁采集 `Rip` 与栈模块，其他平台返回 `None`）。
pub fn make_main_thread_stall_sampler()
-> Option<std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>> {
    #[cfg(target_os = "windows")]
    {
        backend::make_main_thread_stall_sampler()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Windows 上请求以管理员身份重新启动本程序（解决 UIPI 拦截高权限窗口键鼠注入）；其他平台不支持。
pub fn relaunch_as_admin() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        backend::relaunch_as_admin()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("仅 Windows 平台支持 UAC 管理员提权重启".to_owned())
    }
}

/// Windows 系统服务运行状态（其他平台 `supported = false`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServiceStatus {
    /// 当前平台是否支持内置 SYSTEM 服务管理。
    pub supported: bool,
    /// 服务是否已安装到系统服务管理器（SCM）。
    pub installed: bool,
    /// 服务当前是否正在运行。
    pub running: bool,
    /// 当前进程是否具备管理员权限。
    pub elevated: bool,
}

/// 查询系统服务状态。
pub fn service_status() -> ServiceStatus {
    #[cfg(target_os = "windows")]
    {
        let st = backend::service::status();
        ServiceStatus {
            supported: true,
            installed: st.installed,
            running: st.running,
            elevated: st.elevated,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        ServiceStatus::default()
    }
}

/// 安装并启动 Windows SYSTEM 系统服务（需管理员权限）。
pub fn install_service(data_dir: Option<&std::path::Path>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        backend::service::install(data_dir)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = data_dir;
        Err("仅 Windows 平台支持内置系统服务（macOS/Linux 请使用开机自启 / systemd）".to_owned())
    }
}

/// 停止并卸载 Windows SYSTEM 系统服务（需管理员权限）。
pub fn uninstall_service() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        backend::service::uninstall()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("仅 Windows 平台支持内置系统服务".to_owned())
    }
}

/// 通过 Windows UAC 提权执行 `rustflows service ...` 命令（用于 GUI 一键安装/卸载）。
pub fn launch_elevated_service_cmd(args: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        backend::service::launch_elevated_service_cmd(args)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = args;
        Err("仅 Windows 平台支持 UAC 提权执行服务命令".to_owned())
    }
}

/// 运行 Windows SCM 服务主调度器（由 `rustflows service run` 调用）。
pub fn run_service(data_dir: Option<std::path::PathBuf>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        backend::service::run_dispatcher(data_dir)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = data_dir;
        Err("仅 Windows 平台支持运行 SCM 服务调度器".to_owned())
    }
}

/// 当前平台后端的名称。
pub fn backend_name() -> &'static str {
    backend::INFO.name
}

/// 当前平台后端是否已实现。
pub fn backend_implemented() -> bool {
    backend::INFO.implemented
}

pub fn backend_info() -> BackendInfo {
    backend::INFO
}

/// 运行时识别到的本机设备；后端无法识别时按编译目标给出默认值。
pub fn device_profile() -> DeviceProfile {
    platform_backend().device_profile().unwrap_or_else(|| {
        let os = Os::current();
        DeviceProfile {
            os_label: os.name().to_owned(),
            model: None,
            form: match os {
                Os::Android | Os::Ios => FormFactor::Phone,
                _ => FormFactor::Computer,
            },
        }
    })
}

pub fn platform_backend() -> impl PlatformBackend {
    backend::Backend
}

/// Android / Quest / PICO 启动时由 `android_main` 注册 `JavaVM *` 与 NativeActivity `jobject`。
#[cfg(target_os = "android")]
pub fn init_android_app(vm: *mut std::ffi::c_void, activity: *mut std::ffi::c_void) {
    backend::init_android_app(vm, activity);
}

/// Android `android_main` 开启新 Activity 生命周期代际并绑定 JNI 引用，返回当前代际编号。
#[cfg(target_os = "android")]
pub fn begin_android_session(vm: *mut std::ffi::c_void, activity: *mut std::ffi::c_void) -> u64 {
    backend::begin_android_session(vm, activity)
}

/// Android `android_main` 退出前解绑旧 Activity 引用并标记该生命周期代际已停止。
#[cfg(target_os = "android")]
pub fn end_android_session(session_gen: u64, activity: *mut std::ffi::c_void) {
    backend::end_android_session(session_gen, activity);
}

/// 为当前 Android `EventLoop` 注册退出唤醒器：收到 `onDestroy` 时立刻发唤醒事件退出循环，防止 ANR。
pub fn register_android_exit_waker(waker: std::sync::Arc<dyn Fn() + Send + Sync>) {
    #[cfg(target_os = "android")]
    backend::register_android_exit_waker(waker);
    #[cfg(not(target_os = "android"))]
    let _ = waker;
}

/// 当前 Android Activity 是否已触发 `onDestroy` 请求退出事件循环。
pub fn is_android_destroy_requested() -> bool {
    #[cfg(target_os = "android")]
    {
        backend::is_android_destroy_requested()
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

pub fn permission(permission: Permission) -> PermissionState {
    platform_backend().permission(permission)
}

/// 使用平台本地密钥保护机制封装敏感字节（Windows 上使用 DPAPI；其他平台返回 `None`）。
pub fn protect_local_secret(data: &[u8]) -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        backend::keychain::dpapi_protect(data).ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = data;
        None
    }
}

/// 解封由 [`protect_local_secret`] 保护的本地敏感字节（Windows 上使用 DPAPI；其他平台返回 `None`）。
pub fn unprotect_local_secret(data: &[u8]) -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        backend::keychain::dpapi_unprotect(data).ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = data;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_limits() {
        for os in Os::ALL {
            let l = os.limits();
            if os.is_mobile() {
                assert!(!l.command_line && !l.long_running_service && !l.global_input_capture);
            } else {
                assert_eq!(l.agent_input, AgentInput::KeyboardAndPointer);
            }
        }
    }

    #[test]
    fn ids_roundtrip_and_shortcut_modifiers_swap_across_families() {
        for os in Os::ALL {
            assert_eq!(Os::from_id(os.id()), Some(os));
        }
        assert_eq!(Os::current().id(), std::env::consts::OS);
        assert_eq!(Os::from_id(""), None);
        let mac = Os::MacOs;
        assert_eq!(shortcut_key(mac, Some(Os::Windows), 0xE3), 0xE0, "⌘ → Ctrl");
        assert_eq!(shortcut_key(Os::Windows, Some(mac), 0xE0), 0xE3, "Ctrl → ⌘");
        assert_eq!(shortcut_key(mac, Some(Os::Linux), 0xE7), 0xE4);
        assert_eq!(shortcut_key(mac, Some(Os::Windows), 0x06), 0x06, "C 不变");
        assert_eq!(
            shortcut_key(mac, Some(Os::Ios), 0xE3),
            0xE3,
            "同为 Apple 不变"
        );
        assert_eq!(shortcut_key(Os::Linux, Some(Os::Windows), 0xE0), 0xE0);
        assert_eq!(shortcut_key(mac, None, 0xE3), 0xE3, "对方未知不变");
    }

    #[test]
    fn ios_agent_cannot_grant_input() {
        assert!(
            !Os::Ios
                .agent_capability_ceiling()
                .contains(Capability::Input)
        );
        assert!(
            Os::Ios
                .agent_capability_ceiling()
                .contains(Capability::View)
        );
        assert!(
            Os::Android
                .agent_capability_ceiling()
                .contains(Capability::Input)
        );
    }

    #[test]
    fn current_backend_is_selected() {
        assert!(backend_name().starts_with("rf-sys-"));
        assert_eq!(backend_info().name, backend_name());
        assert_eq!(backend_implemented(), backend_info().implemented);
        assert!(!Os::current().name().is_empty());
        // 完全没有接入任何能力的后端不应声称有权限。
        if backend_info().capabilities == rf_platform_api::BackendCapabilities::NONE {
            assert_eq!(
                permission(Permission::ScreenCapture),
                PermissionState::Unsupported
            );
        }
    }
}
