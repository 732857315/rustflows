//! Linux FFI 与平台能力（X11 采集/多屏/XTest 注入/全局捕获与 X11/Wayland 剪贴板）。
//!
//! 平台 unsafe 集中于本 crate，按运行时动态加载 X11 库：
//! - 有图形桌面的 Linux（`$DISPLAY` 且存在 `libX11.so.6`）自动启用多显示器、屏幕采集、键鼠注入与捕获；
//! - 无图形 Linux（服务器 / musl 静态构建）零依赖优雅降级，不报错不崩溃；
//! - 与系统调用无关的键码表、按钮与坐标换算在所有目标上编译并单元测试。

pub mod convert;
pub mod keymap;

#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
mod x11;

#[cfg(target_os = "linux")]
pub use backend::*;

#[cfg(target_os = "linux")]
mod backend {
    use std::sync::atomic::{AtomicBool, Ordering};

    use rf_platform_api::{
        BackendCapabilities, BackendInfo, CaptureHandler, DisplayDesc, InputCapture, InputInjector,
        LocalKeymapSpec, Permission, PermissionState, PlatformError, ScreenStream,
    };

    use crate::clipboard;

    static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
    static LOCAL_KEYMAP_APPLIED: AtomicBool = AtomicBool::new(false);

    /// 后端名称。
    pub const NAME: &str = "rf-sys-linux";

    /// 平台层是否已完整实现（Wayland 采集/输入 Portal 与 VA-API 硬件编解码尚未接入，因此为 false）。
    pub const IMPLEMENTED: bool = false;

    /// 静态能力描述（实际可用性在运行时按 `$DISPLAY` 检测，无图形环境返回 `NONE`）。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            capture: cfg!(not(target_env = "musl")),
            inject_keyboard: cfg!(not(target_env = "musl")),
            inject_pointer: cfg!(not(target_env = "musl")),
            global_input_capture: cfg!(not(target_env = "musl")),
            privacy_screen: cfg!(not(target_env = "musl")),
            ..BackendCapabilities::NONE
        },
    };

    /// Linux 后端。
    #[derive(Debug, Default)]
    pub struct Backend;

    impl rf_platform_api::PlatformBackend for Backend {
        fn info(&self) -> BackendInfo {
            #[cfg(not(target_env = "musl"))]
            {
                let (has_x11, has_xtest) = crate::x11::available();
                BackendInfo {
                    name: NAME,
                    implemented: IMPLEMENTED,
                    capabilities: BackendCapabilities {
                        capture: has_x11,
                        inject_keyboard: has_x11 && has_xtest,
                        inject_pointer: has_x11 && has_xtest,
                        global_input_capture: has_x11,
                        privacy_screen: has_x11,
                        ..BackendCapabilities::NONE
                    },
                }
            }
            #[cfg(target_env = "musl")]
            {
                BackendInfo::unimplemented(NAME)
            }
        }

        fn permission(&self, permission: Permission) -> PermissionState {
            let caps = self.info().capabilities;
            match permission {
                Permission::ScreenCapture if caps.capture => PermissionState::Granted,
                Permission::Accessibility | Permission::InputMonitoring
                    if caps.global_input_capture =>
                {
                    PermissionState::Granted
                }
                _ => PermissionState::Unsupported,
            }
        }

        fn displays(&self) -> Vec<DisplayDesc> {
            #[cfg(not(target_env = "musl"))]
            {
                crate::x11::displays()
            }
            #[cfg(target_env = "musl")]
            {
                Vec::new()
            }
        }

        fn screen_stream(
            &self,
            display: u32,
            max_width: u32,
        ) -> Result<Box<dyn ScreenStream>, PlatformError> {
            #[cfg(not(target_env = "musl"))]
            {
                Ok(Box::new(crate::x11::X11ScreenStream::start(
                    display, max_width,
                )?))
            }
            #[cfg(target_env = "musl")]
            {
                let _ = (display, max_width);
                Err(PlatformError::Unsupported)
            }
        }

        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            #[cfg(not(target_env = "musl"))]
            {
                Ok(Box::new(crate::x11::X11Injector::open()?))
            }
            #[cfg(target_env = "musl")]
            {
                Err(PlatformError::Unsupported)
            }
        }

        fn capture_input(
            &self,
            handler: CaptureHandler,
        ) -> Result<Box<dyn InputCapture>, PlatformError> {
            #[cfg(not(target_env = "musl"))]
            {
                Ok(Box::new(crate::x11::X11InputCapture::start(handler)?))
            }
            #[cfg(target_env = "musl")]
            {
                let _ = handler;
                Err(PlatformError::Unsupported)
            }
        }

        fn warp_pointer(&self, x: f64, y: f64) -> Result<(), PlatformError> {
            #[cfg(not(target_env = "musl"))]
            {
                crate::x11::warp(x, y)
            }
            #[cfg(target_env = "musl")]
            {
                let _ = (x, y);
                Err(PlatformError::Unsupported)
            }
        }

        fn freeze_pointer(&self, _frozen: bool) -> Result<(), PlatformError> {
            Ok(())
        }

        fn clipboard_change_count(&self) -> Option<u64> {
            clipboard::change_count()
        }

        fn clipboard_text(&self) -> Option<String> {
            clipboard::text()
        }

        fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
            clipboard::set_text(text)
        }

        fn set_privacy_screen(&self, enabled: bool) -> Result<(), PlatformError> {
            use std::process::Command;
            if std::env::var_os("DISPLAY").is_none() {
                return Err(PlatformError::Unsupported);
            }
            let out = Command::new("xrandr")
                .arg("--query")
                .output()
                .map_err(|_| PlatformError::Unsupported)?;
            if !out.status.success() {
                return Err(PlatformError::Unsupported);
            }
            let brightness = if enabled { "0" } else { "1" };
            let mut applied = false;
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some((name, rest)) = line.split_once(' ')
                    && rest.starts_with("connected")
                    && Command::new("xrandr")
                        .args(["--output", name, "--brightness", brightness])
                        .status()
                        .is_ok_and(|s| s.success())
                {
                    applied = true;
                }
            }
            if applied {
                PRIVACY_ACTIVE.store(enabled, Ordering::Release);
                Ok(())
            } else {
                Err(PlatformError::Failed("无法通过 xrandr 调整显示器亮度".to_owned()))
            }
        }

        fn privacy_screen_active(&self) -> bool {
            PRIVACY_ACTIVE.load(Ordering::Acquire)
        }

        fn sleep_display(&self) -> Result<(), PlatformError> {
            use std::process::Command;
            if std::env::var_os("DISPLAY").is_none() {
                return Err(PlatformError::Unsupported);
            }
            let ok = Command::new("xset")
                .args(["dpms", "force", "off"])
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                Ok(())
            } else {
                Err(PlatformError::Failed("无法通过 xset 关闭显示器".to_owned()))
            }
        }

        fn wake_display(&self) -> Result<(), PlatformError> {
            use std::process::Command;
            if std::env::var_os("DISPLAY").is_none() {
                return Err(PlatformError::Unsupported);
            }
            let ok = Command::new("xset")
                .args(["dpms", "force", "on"])
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                Ok(())
            } else {
                Err(PlatformError::Failed("无法通过 xset 唤醒显示器".to_owned()))
            }
        }

        fn set_local_keymap(&self, spec: LocalKeymapSpec) -> Result<(), PlatformError> {
            use std::process::Command;
            if std::env::var_os("DISPLAY").is_none() {
                return Err(PlatformError::Unsupported);
            }
            if spec.is_native() {
                if !LOCAL_KEYMAP_APPLIED.swap(false, Ordering::AcqRel) {
                    return Ok(());
                }
                let ok = Command::new("setxkbmap")
                    .args(["-option", ""])
                    .status()
                    .is_ok_and(|s| s.success());
                return if ok {
                    Ok(())
                } else {
                    Err(PlatformError::Failed("无法通过 setxkbmap 还原键位".to_owned()))
                };
            }
            let mut opts: Vec<&str> = Vec::new();
            match spec.caps_lock {
                1 => opts.push("caps:ctrl_modifier"),
                2 => opts.push("caps:escape"),
                _ => {}
            }
            if spec.swap_alt_gui {
                opts.push("altwin:swap_alt_win");
            }
            if spec.swap_ctrl_alt {
                opts.push("ctrl:swap_lalt_lctl");
            }
            if spec.swap_ctrl_gui {
                opts.push("ctrl:swap_lwin_lctl");
            }
            let joined = opts.join(",");
            let _ = Command::new("setxkbmap").args(["-option", ""]).status();
            let ok = Command::new("setxkbmap")
                .args(["-option", &joined])
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                LOCAL_KEYMAP_APPLIED.store(true, Ordering::Release);
                Ok(())
            } else {
                Err(PlatformError::Failed(
                    "无法通过 setxkbmap 应用本机键位（仅支持 X11 会话）".to_owned(),
                ))
            }
        }
    }
}
