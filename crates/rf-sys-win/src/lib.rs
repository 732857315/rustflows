//! Windows FFI 与平台能力
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//!
//! 已实现：显示器枚举（每显示器 DPI 感知，物理像素换算为逻辑点）、屏幕采集（优先 DXGI 1.2
//! Desktop Duplication，异常或隐私防窥时回退 GDI，支持安全桌面切换同步）、H.264 编解码（Media Foundation）、
//! 音频环回采集与低延迟播放（WASAPI）、系统音量控制、键鼠注入（SendInput，按扫描码，支持输入桌面切换重试）、
//! 全局键鼠捕获与拦截（低级钩子）、光标定位、剪贴板文字/图片、SYSTEM 系统服务（会话 worker 监管与
//! SAS 代理命名管道，支持锁屏/UAC 交互）。
//!
//! 与系统 API 无关的部分（键码表、坐标换算、换行与滚轮换算）在所有目标上编译并测试；
//! 调用系统 API 的部分只在 Windows 上编译。

pub mod convert;
pub mod keymap;
pub mod layout;

#[cfg(target_os = "windows")]
mod audio;
#[cfg(target_os = "windows")]
mod clipboard;
#[cfg(target_os = "windows")]
mod diag;
#[cfg(target_os = "windows")]
mod display;
#[cfg(target_os = "windows")]
mod dxgi;
#[cfg(target_os = "windows")]
mod input;
#[cfg(target_os = "windows")]
pub mod keychain;
#[cfg(target_os = "windows")]
mod mf_video;
#[cfg(target_os = "windows")]
mod privacy;
#[cfg(target_os = "windows")]
mod screen;
#[cfg(target_os = "windows")]
pub mod service;

#[cfg(target_os = "windows")]
pub use backend::*;
#[cfg(target_os = "windows")]
pub use service::WinServiceStatus;

/// 将远程无缝切屏叠加窗保持在所有普通置顶窗与任务栏之上（不抢焦点）。
#[cfg(target_os = "windows")]
pub fn configure_overlay_window(title: &str, order_front: bool) {
    privacy::configure_overlay_window(title, order_front);
}

/// 将 Windows 快捷悬浮球设为无任务栏置顶工具浮窗（不抢焦点）。
#[cfg(target_os = "windows")]
pub fn configure_orb_window(title: &str, order_front: bool) {
    privacy::configure_orb_window(title, order_front);
}

/// 在当前 GUI 主线程上构造无锁卡顿采样器，供 UI 看门狗在主线程停滞时记录精确指令与栈模块。
#[cfg(target_os = "windows")]
pub fn make_main_thread_stall_sampler()
-> Option<std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>> {
    diag::make_current_thread_stall_sampler()
}

/// 当 Windows GUI 子系统程序以 CLI 子命令运行时，尝试静默附着到已有的父终端（PowerShell / CMD）。
/// 双击启动或开机自启时父进程无控制台，本调用直接返回且绝不会弹出黑色控制台窗口。
#[cfg(target_os = "windows")]
pub fn attach_parent_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: GetStdHandle 读取当前进程标准输出句柄，不解引用内存，对所有调用者安全。
    let out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if !out.is_null() && out != INVALID_HANDLE_VALUE {
        return;
    }
    // SAFETY: AttachConsole(ATTACH_PARENT_PROCESS) 仅附着父进程已有控制台，不分配新窗口。
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// 触发 Windows UAC 以管理员身份重启当前程序（解决 UIPI 权限隔离导致无法控制高权限窗口的问题）。
#[cfg(target_os = "windows")]
pub fn relaunch_as_admin() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let verb_w: Vec<u16> = "runas\0".encode_utf16().collect();
    // SAFETY: verb_w 与 exe_w 均为以 NUL 结尾的有效 UTF-16 缓冲区，在调用期间保持存活。
    let ret = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb_w.as_ptr(),
            exe_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (ret as isize) > 32 {
        Ok(())
    } else {
        Err("已取消管理员授权或无法触发 UAC 提权".to_owned())
    }
}

#[cfg(target_os = "windows")]
pub(crate) struct LoadedModule(windows_sys::Win32::Foundation::HMODULE);

#[cfg(target_os = "windows")]
impl LoadedModule {
    pub(crate) fn load(name: &str) -> Result<Self, String> {
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

        let name_w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `name_w` 是以 NUL 结尾的有效 UTF-16 模块名，在调用期间保持存活。
        let handle = unsafe { LoadLibraryW(name_w.as_ptr()) };
        if handle.is_null() {
            Err(format!("无法加载 {name}：{}", std::io::Error::last_os_error()))
        } else {
            Ok(Self(handle))
        }
    }

    /// # Safety
    /// 调用方必须保证 `symbol` 对应的导出函数签名与 `T`（函数指针类型）及调用约定完全一致，
    /// 且返回的指针仅在本模块尚未卸载期间调用。
    pub(crate) unsafe fn get_symbol<T: Copy>(&self, symbol: &std::ffi::CStr) -> Result<T, String> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>()) };
        // SAFETY: `self.0` 为有效模块句柄，`symbol` 为以 NUL 结尾的 ASCII 字符串。
        let Some(raw) = (unsafe { GetProcAddress(self.0, symbol.as_ptr().cast::<u8>()) }) else {
            return Err(format!("未找到导出符号 {}", symbol.to_string_lossy()));
        };
        // SAFETY: `T` 与 `FARPROC` 等宽，且调用方保证了签名与调用约定一致。
        Ok(unsafe { std::mem::transmute_copy(&raw) })
    }

    /// 放弃卸载，保持系统 DLL 常驻进程以维持函数指针的 `'static` 有效性。
    pub(crate) fn leak(self) {
        std::mem::forget(self);
    }
}

#[cfg(target_os = "windows")]
impl Drop for LoadedModule {
    fn drop(&mut self) {
        // SAFETY: `self.0` 是由 `LoadLibraryW` 成功加载的模块句柄，仅在此释放一次。
        let _ = unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn invoke_send_sas() -> Result<(), String> {
    use windows_sys::core::BOOL;

    let module = LoadedModule::load("sas.dll")?;
    type SendSasFn = unsafe extern "system" fn(BOOL);
    // SAFETY: `SendSAS` 导出签名为 `void WINAPI SendSAS(BOOL AsUser)`，与 `FARPROC` 等宽。
    let send_sas: SendSasFn = unsafe { module.get_symbol(c"SendSAS") }?;
    // SAFETY: `send_sas` 来自仍处于加载状态的 `sas.dll`；传入 0 表示以服务身份触发 SAS。
    unsafe { send_sas(0) };
    drop(module);
    Ok(())
}

#[cfg(target_os = "windows")]
mod backend {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use rf_platform_api::{
        AudioCapture, AudioPlayback, AudioVolume, BackendCapabilities, BackendInfo, CaptureHandler,
        DisplayDesc, InputCapture, InputInjector, LocalKeymapSpec, Permission, PermissionState,
        PlatformError, ScreenStream, SystemAction, VideoDecoder, VideoEncoder,
    };
    use windows_sys::Win32::System::Power::SetSuspendState;
    use windows_sys::Win32::System::Shutdown::LockWorkStation;

    use crate::{audio, clipboard, display, input, mf_video, privacy, screen, service};

    /// 后端名称。
    pub const NAME: &str = "rf-sys-win";

    /// 平台层是否已完整实现（DXGI/MF H.264/WASAPI 与 SYSTEM 系统服务均已实现）。
    pub const IMPLEMENTED: bool = true;

    /// 后端信息与已实现的能力。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            capture: true,
            hardware_encode: true,
            hardware_decode: true,
            inject_keyboard: true,
            inject_pointer: true,
            global_input_capture: true,
            terminal: true,
            file_transfer: true,
            privacy_screen: true,
            audio_capture: true,
            audio_playback: true,
            ..BackendCapabilities::NONE
        },
    };

    /// Windows 后端。
    #[derive(Debug, Default)]
    pub struct Backend;

    impl rf_platform_api::PlatformBackend for Backend {
        fn info(&self) -> BackendInfo {
            INFO
        }

        fn permission(&self, permission: Permission) -> PermissionState {
            match permission {
                // Windows 不需要用户单独授权屏幕采集与键鼠注入/捕获。
                Permission::Accessibility
                | Permission::ScreenCapture
                | Permission::InputMonitoring => PermissionState::Granted,
                _ => PermissionState::Unsupported,
            }
        }

        fn clipboard_change_count(&self) -> Option<u64> {
            Some(clipboard::change_count())
        }

        fn clipboard_text(&self) -> Option<String> {
            clipboard::text()
        }

        fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
            clipboard::set_text(text)
        }

        fn clipboard_png(&self) -> Option<Vec<u8>> {
            clipboard::png()
        }

        fn set_clipboard_png(&self, png: &[u8]) -> Result<(), PlatformError> {
            clipboard::set_png(png)
        }

        fn h264_encoder(
            &self,
            width: u32,
            height: u32,
            fps: u32,
            bitrate: u32,
        ) -> Result<Box<dyn VideoEncoder>, PlatformError> {
            Ok(Box::new(mf_video::MfH264Encoder::new(
                width, height, fps, bitrate,
            )?))
        }

        fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
            Ok(Box::new(mf_video::MfH264Decoder::new()?))
        }

        fn screen_stream(
            &self,
            display: u32,
            max_width: u32,
        ) -> Result<Box<dyn ScreenStream>, PlatformError> {
            screen::start(display, max_width)
        }

        fn displays(&self) -> Vec<DisplayDesc> {
            display::layout().displays()
        }

        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            Ok(Box::new(input::WinInjector::new()))
        }

        fn capture_input(
            &self,
            handler: CaptureHandler,
        ) -> Result<Box<dyn InputCapture>, PlatformError> {
            Ok(Box::new(input::start_capture(handler)?))
        }

        fn warp_pointer(&self, x: f64, y: f64) -> Result<(), PlatformError> {
            input::warp(x, y)
        }

        /// 转发到其他设备时把本机光标隐身停泊在屏幕角落（触控板回退时停在中心）。
        fn freeze_pointer(&self, frozen: bool) -> Result<(), PlatformError> {
            input::set_frozen(frozen)
        }

        fn set_privacy_screen(&self, enabled: bool) -> Result<(), PlatformError> {
            privacy::set_privacy_screen(enabled)
        }

        fn privacy_screen_active(&self) -> bool {
            privacy::is_active()
        }

        fn sleep_display(&self) -> Result<(), PlatformError> {
            privacy::sleep_display()
        }

        fn wake_display(&self) -> Result<(), PlatformError> {
            privacy::wake_display()
        }

        fn set_local_keymap(&self, spec: LocalKeymapSpec) -> Result<(), PlatformError> {
            input::set_local_keymap(spec)
        }

        fn perform_system_action(&self, action: SystemAction) -> Result<(), PlatformError> {
            perform_system_action(action)
        }

        fn system_volume(&self) -> Option<AudioVolume> {
            audio::system_volume()
        }

        fn set_system_volume(
            &self,
            percent: Option<u8>,
            muted: Option<bool>,
        ) -> Result<AudioVolume, PlatformError> {
            audio::set_system_volume(percent, muted)
        }

        fn audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
            audio::start_capture()
        }

        fn audio_playback(&self) -> Result<Box<dyn AudioPlayback>, PlatformError> {
            audio::start_playback()
        }
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SAS_UNAVAILABLE: &str = "触发 Ctrl+Alt+Del 需要 Windows 系统服务（SYSTEM）并开启 SoftwareSASGeneration 组策略；请运行 rustflows service install 或在设置 → 常规中安装 Windows 系统服务";

    fn perform_system_action(action: SystemAction) -> Result<(), PlatformError> {
        match action {
            SystemAction::LockScreen => {
                // SAFETY: LockWorkStation 无参数，仅请求锁定当前交互式会话。
                if unsafe { LockWorkStation() } != 0 {
                    Ok(())
                } else {
                    Err(PlatformError::Failed(format!(
                        "锁屏失败：{}",
                        std::io::Error::last_os_error()
                    )))
                }
            }
            SystemAction::Sleep => {
                // SAFETY: SetSuspendState(false, false, false) 等价于 C 侧 (0, 0, 0)，请求进入睡眠状态。
                if unsafe { SetSuspendState(false, false, false) } {
                    Ok(())
                } else {
                    Err(PlatformError::Failed(format!(
                        "进入睡眠失败：{}",
                        std::io::Error::last_os_error()
                    )))
                }
            }
            SystemAction::Reboot => run_shutdown(&["/r", "/t", "0"], "重启"),
            SystemAction::Shutdown => run_shutdown(&["/s", "/t", "0"], "关机"),
            SystemAction::SendSas => send_sas(),
        }
    }

    fn run_shutdown(args: &[&str], label: &str) -> Result<(), PlatformError> {
        let status = Command::new("shutdown.exe")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| PlatformError::Failed(format!("{label}失败：{e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(PlatformError::Failed(format!(
                "{label}失败：shutdown.exe 退出状态 {status}"
            )))
        }
    }

    fn is_software_sas_enabled() -> bool {
        let Ok(output) = Command::new("reg.exe")
            .args([
                "query",
                r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
                "/v",
                "SoftwareSASGeneration",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.lines().any(|line| {
            let mut parts = line.split_whitespace();
            let (Some(name), Some(_kind), Some(raw_val)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return false;
            };
            if !name.eq_ignore_ascii_case("SoftwareSASGeneration") {
                return false;
            }
            let parsed = if let Some(hex) = raw_val
                .strip_prefix("0x")
                .or_else(|| raw_val.strip_prefix("0X"))
            {
                u32::from_str_radix(hex, 16).ok()
            } else {
                raw_val.parse::<u32>().ok()
            };
            matches!(parsed, Some(1 | 3))
        })
    }

    fn sas_data_dir_candidates() -> Vec<std::path::PathBuf> {
        let mut dirs = Vec::with_capacity(3);
        if let Some(dir) = std::env::var_os("RUSTFLOWS_DATA_DIR") {
            dirs.push(std::path::PathBuf::from(dir));
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let path = std::path::PathBuf::from(appdata).join("RustFlows");
            if !dirs.contains(&path) {
                dirs.push(path);
            }
        }
        let default = std::path::PathBuf::from(service::DEFAULT_DATA_DIR);
        if !dirs.contains(&default) {
            dirs.push(default);
        }
        dirs
    }

    fn send_sas() -> Result<(), PlatformError> {
        for dir in sas_data_dir_candidates() {
            if service::request_sas_via_broker(&dir).is_ok() {
                return Ok(());
            }
        }
        if !is_software_sas_enabled() {
            return Err(PlatformError::Failed(SAS_UNAVAILABLE.to_owned()));
        }
        crate::invoke_send_sas().map_err(|_| PlatformError::Failed(SAS_UNAVAILABLE.to_owned()))
    }
}
