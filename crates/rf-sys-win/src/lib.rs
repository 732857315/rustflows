//! Windows FFI 与平台能力
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//!
//! 已实现：显示器枚举（每显示器 DPI 感知，物理像素换算为逻辑点）、屏幕采集（GDI）、
//! 键鼠注入（SendInput，按扫描码）、全局键鼠捕获与拦截（低级钩子）、光标定位、剪贴板文字。
//! 尚未实现：H.264 硬件编解码（Media Foundation）；远程桌面在 Windows 上使用图块编码。
//!
//! 与系统 API 无关的部分（键码表、坐标换算、换行与滚轮换算）在所有目标上编译并测试；
//! 调用系统 API 的部分只在 Windows 上编译。

pub mod convert;
pub mod keymap;
pub mod layout;

#[cfg(target_os = "windows")]
mod clipboard;
#[cfg(target_os = "windows")]
mod display;
#[cfg(target_os = "windows")]
mod input;
#[cfg(target_os = "windows")]
mod privacy;
#[cfg(target_os = "windows")]
mod screen;

#[cfg(target_os = "windows")]
pub use backend::*;

/// 将远程无缝切屏叠加窗保持在所有普通置顶窗与任务栏之上（不抢焦点）。
#[cfg(target_os = "windows")]
pub fn configure_overlay_window(title: &str, order_front: bool) {
    privacy::configure_overlay_window(title, order_front);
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
mod backend {
    use rf_platform_api::{
        BackendCapabilities, BackendInfo, CaptureHandler, DisplayDesc, InputCapture, InputInjector,
        LocalKeymapSpec, Permission, PermissionState, PlatformError, ScreenStream,
    };

    use crate::{clipboard, display, input, privacy, screen};

    /// 后端名称。
    pub const NAME: &str = "rf-sys-win";

    /// 平台层是否已完整实现（H.264 编解码尚未接入，因此为 false）。
    pub const IMPLEMENTED: bool = false;

    /// 后端信息与已实现的能力。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            capture: true,
            inject_keyboard: true,
            inject_pointer: true,
            global_input_capture: true,
            terminal: true,
            file_transfer: true,
            privacy_screen: true,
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
    }
}
