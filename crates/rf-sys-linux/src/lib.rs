//! Linux FFI 与平台能力（X11、Wayland Portal `ScreenCast`/`RemoteDesktop`、VA-API 硬件编解码与音频）。
//!
//! 平台 unsafe 集中于 `x11` 模块，按运行时动态加载 X11 库；其余模块（Wayland Portal、VA-API、音频、剪贴板）
//! 全部零 `unsafe`，通过 `Command` 参数数组调用系统工具：
//! - 有 X11 桌面的 Linux（`$DISPLAY` 且存在 `libX11.so.6`）自动启用多显示器、屏幕采集、键鼠注入与捕获；
//! - Wayland 会话（`$WAYLAND_DISPLAY`）通过 `xdg-desktop-portal` 触发原生授权并提供屏幕采集与按需输入注入；
//! - 具备 `/dev/dri/renderD128..=135` 与 `ffmpeg` `h264_vaapi` 时启用 VA-API H.264 硬件编解码；
//! - 无图形 Linux（服务器 / musl 静态构建）零依赖优雅降级，不报错不崩溃；
//! - 与系统调用无关的键码表、按钮与坐标换算在所有目标上编译并单元测试。

pub mod convert;
pub mod keymap;

#[cfg(target_os = "linux")]
mod audio;
#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(target_os = "linux")]
mod vaapi;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
mod x11;

#[cfg(target_os = "linux")]
pub use backend::*;

#[cfg(target_os = "linux")]
mod backend {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};

    use rf_platform_api::{
        AudioCapture, AudioPlayback, AudioVolume, BackendCapabilities, BackendInfo, CaptureHandler,
        DisplayDesc, InputCapture, InputInjector, LocalKeymapSpec, Permission, PermissionState,
        PlatformError, ScreenStream, SystemAction, VideoDecoder, VideoEncoder,
    };

    use crate::{audio, clipboard, vaapi, wayland};

    static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
    static LOCAL_KEYMAP_APPLIED: AtomicBool = AtomicBool::new(false);

    /// 后端名称。
    pub const NAME: &str = "rf-sys-linux";

    /// 平台层是否已完整实现（X11、Wayland Portal `ScreenCast`/`RemoteDesktop`、VA-API 硬件编解码
    /// 与音频均已接入，但仍依赖运行时桌面会话、Portal 与 VA-API 驱动实机验证，因此静态标记保持 `false`）。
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
            terminal: cfg!(not(target_env = "musl")),
            file_transfer: true,
            privacy_screen: cfg!(not(target_env = "musl")),
            ..BackendCapabilities::NONE
        },
    };

    /// Linux 后端。
    #[derive(Debug, Default)]
    pub struct Backend;

    fn run_action(program: &str, args: &[&str], action: &str) -> Result<(), PlatformError> {
        let out = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| PlatformError::Failed(format!("无法调用 {program} 执行{action}：{e}")))?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(PlatformError::Failed(if err.is_empty() {
                format!("{action}失败（{program} 返回非零状态）")
            } else {
                format!("{action}失败：{err}")
            }))
        }
    }

    fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn run_ok(program: &str, args: &[&str]) -> bool {
        Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn parse_first_percent(s: &str) -> Option<u8> {
        let (before, _) = s.split_once('%')?;
        let digits = before.rsplit(|c: char| !c.is_ascii_digit()).next()?;
        let val: u32 = digits.parse().ok()?;
        Some(val.min(100) as u8)
    }

    fn wpctl_get() -> Option<AudioVolume> {
        let out = run_stdout("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
        let rest = out.trim().strip_prefix("Volume:")?;
        let val: f64 = rest.split_whitespace().next()?.parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        let percent = (val * 100.0).round().clamp(0.0, 100.0) as u8;
        let muted = rest.contains("[MUTED]");
        Some(AudioVolume { percent, muted })
    }

    fn wpctl_set(percent: Option<u8>, muted: Option<bool>) -> bool {
        if let Some(p) = percent {
            let arg = format!("{p}%");
            if !run_ok("wpctl", &["set-volume", "@DEFAULT_AUDIO_SINK@", &arg]) {
                return false;
            }
        }
        if let Some(m) = muted
            && !run_ok(
                "wpctl",
                &[
                    "set-mute",
                    "@DEFAULT_AUDIO_SINK@",
                    if m { "1" } else { "0" },
                ],
            )
        {
            return false;
        }
        true
    }

    fn pactl_get() -> Option<AudioVolume> {
        let out = run_stdout("pactl", &["get-sink-volume", "@DEFAULT_SINK@"])?;
        let percent = parse_first_percent(&out)?;
        let muted = run_stdout("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])
            .and_then(|s| s.trim().strip_prefix("Mute:").map(|v| v.trim() == "yes"))
            .unwrap_or(false);
        Some(AudioVolume { percent, muted })
    }

    fn pactl_set(percent: Option<u8>, muted: Option<bool>) -> bool {
        if let Some(p) = percent {
            let arg = format!("{p}%");
            if !run_ok("pactl", &["set-sink-volume", "@DEFAULT_SINK@", &arg]) {
                return false;
            }
        }
        if let Some(m) = muted
            && !run_ok(
                "pactl",
                &["set-sink-mute", "@DEFAULT_SINK@", if m { "1" } else { "0" }],
            )
        {
            return false;
        }
        true
    }

    fn amixer_get() -> Option<AudioVolume> {
        let out = run_stdout("amixer", &["get", "Master"])?;
        let percent = parse_first_percent(&out)?;
        let muted = out.contains("[off]") && !out.contains("[on]");
        Some(AudioVolume { percent, muted })
    }

    fn amixer_set(percent: Option<u8>, muted: Option<bool>) -> bool {
        if let Some(p) = percent {
            let arg = format!("{p}%");
            if !run_ok("amixer", &["set", "Master", &arg]) {
                return false;
            }
        }
        if let Some(m) = muted
            && !run_ok(
                "amixer",
                &["set", "Master", if m { "mute" } else { "unmute" }],
            )
        {
            return false;
        }
        true
    }

    impl rf_platform_api::PlatformBackend for Backend {
        fn info(&self) -> BackendInfo {
            let (has_x11, has_xtest, has_terminal) = {
                #[cfg(not(target_env = "musl"))]
                {
                    let (x11, xtest) = crate::x11::available();
                    (x11, xtest, true)
                }
                #[cfg(target_env = "musl")]
                {
                    (false, false, false)
                }
            };
            let has_vaapi = vaapi::available();
            BackendInfo {
                name: NAME,
                implemented: IMPLEMENTED,
                capabilities: BackendCapabilities {
                    capture: has_x11 || wayland::capture_available(),
                    hardware_encode: has_vaapi,
                    hardware_decode: has_vaapi,
                    // 纯 Wayland 下 RemoteDesktop 注入需用户交互授权，打开会话前保持 false。
                    inject_keyboard: has_x11 && has_xtest,
                    inject_pointer: has_x11 && has_xtest,
                    global_input_capture: has_x11,
                    terminal: has_terminal,
                    file_transfer: true,
                    privacy_screen: has_x11,
                    audio_capture: audio::capture_available(),
                    audio_playback: audio::playback_available(),
                    ..BackendCapabilities::NONE
                },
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
                if crate::x11::available().0 {
                    return Ok(Box::new(crate::x11::X11ScreenStream::start(
                        display, max_width,
                    )?));
                }
            }
            let _ = display;
            wayland::start_screen_stream(max_width)
        }

        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            #[cfg(not(target_env = "musl"))]
            {
                if crate::x11::available().0 {
                    return Ok(Box::new(crate::x11::X11Injector::open()?));
                }
            }
            if wayland::is_wayland_session() {
                return wayland::start_input_injector();
            }
            Err(PlatformError::Unsupported)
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

        fn clipboard_png(&self) -> Option<Vec<u8>> {
            clipboard::png()
        }

        fn set_clipboard_png(&self, png: &[u8]) -> Result<(), PlatformError> {
            clipboard::set_png(png)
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

        fn perform_system_action(&self, action: SystemAction) -> Result<(), PlatformError> {
            match action {
                SystemAction::LockScreen => run_action("loginctl", &["lock-session"], "锁屏")
                    .or_else(|_| run_action("xdg-screensaver", &["lock"], "锁屏")),
                SystemAction::Sleep => run_action("systemctl", &["suspend"], "休眠"),
                SystemAction::Reboot => run_action("systemctl", &["reboot"], "重启"),
                SystemAction::Shutdown => run_action("systemctl", &["poweroff"], "关机"),
                SystemAction::SendSas => Err(PlatformError::Unsupported),
            }
        }

        fn system_volume(&self) -> Option<AudioVolume> {
            wpctl_get().or_else(pactl_get).or_else(amixer_get)
        }

        fn set_system_volume(
            &self,
            percent: Option<u8>,
            muted: Option<bool>,
        ) -> Result<AudioVolume, PlatformError> {
            if percent.is_none() && muted.is_none() {
                return self.system_volume().ok_or_else(|| {
                    PlatformError::Failed(
                        "无法读取系统音量（未检测到可用的 wpctl、pactl 或 amixer）".to_owned(),
                    )
                });
            }
            let clamped = percent.map(|p| p.min(100));
            let ok = wpctl_set(clamped, muted)
                || pactl_set(clamped, muted)
                || amixer_set(clamped, muted);
            if !ok {
                return Err(PlatformError::Failed(
                    "无法设置系统音量（未检测到可用的 wpctl、pactl 或 amixer）".to_owned(),
                ));
            }
            Ok(self.system_volume().unwrap_or(AudioVolume {
                percent: clamped.unwrap_or(0),
                muted: muted.unwrap_or(false),
            }))
        }

        fn audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
            Ok(Box::new(audio::LinuxAudioCapture::start()?))
        }

        fn audio_playback(&self) -> Result<Box<dyn AudioPlayback>, PlatformError> {
            Ok(Box::new(audio::LinuxAudioPlayback::start()?))
        }

        fn h264_encoder(
            &self,
            width: u32,
            height: u32,
            fps: u32,
            bitrate: u32,
        ) -> Result<Box<dyn VideoEncoder>, PlatformError> {
            Ok(Box::new(vaapi::VaapiH264Encoder::new(
                width, height, fps, bitrate,
            )?))
        }

        fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
            Ok(Box::new(vaapi::VaapiH264Decoder::new()?))
        }
    }
}
