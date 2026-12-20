//! macOS FFI 与平台能力
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//! 非 macos 目标上编译为空库。
//!
//! 已实现：键鼠注入（CGEventPost）、全局键鼠捕获与拦截（CGEventTap）、光标定位与冻结、
//! 屏幕采集（CGDisplayStream）、H.264 硬件编解码（VideoToolbox）、音频播放（AudioToolbox AudioQueue）、权限查询。
#![cfg(target_os = "macos")]

mod audio;
mod clipboard;
mod ffi;
mod icon;
mod input;
mod keymap;
mod privacy;
mod screen;
mod video;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use rf_platform_api::{
    AudioPlayback, AudioVolume, BackendCapabilities, BackendInfo, CaptureHandler, DisplayDesc,
    InputCapture, InputInjector, LocalKeymapSpec, Permission, PermissionState, PlatformError,
    ScreenRect, ScreenStream, SystemAction, VideoDecoder, VideoEncoder,
};

static LOCAL_KEYMAP_APPLIED: AtomicBool = AtomicBool::new(false);

/// 后端名称。
pub const NAME: &str = "rf-sys-mac";

/// 将 PNG 数据设为当前 macOS 进程在 Dock 与应用切换器中的图标。
pub fn set_app_icon_png(png_bytes: &[u8]) {
    icon::set_dock_icon_png(png_bytes);
}

/// 将指定标题的远程无缝切屏叠加窗提升到菜单栏、Dock 与原生全屏 Space 之上（必须在主线程调用）。
pub fn configure_overlay_window(title: &str, order_front: bool) {
    icon::configure_overlay_window(title, order_front);
}

/// 将指定标题的快捷小悬浮球窗口配置为透明无阴影、全 Space 悬浮且后台常驻（必须在主线程调用）。
pub fn configure_orb_window(title: &str, order_front: bool) {
    icon::configure_orb_window(title, order_front);
}

/// 平台层是否已完整实现（系统音频环回采集需 CoreAudio Process Tap / ScreenCaptureKit 音频，且手势注入尚未接入，因此为 false）。
pub const IMPLEMENTED: bool = false;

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
        audio_capture: false,
        audio_playback: true,
        ..BackendCapabilities::NONE
    },
};

/// macOS 后端。
#[derive(Debug, Default)]
pub struct Backend;

fn run_cmd(program: &str, args: &[&str], action: &str) -> Result<(), PlatformError> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| PlatformError::Failed(format!("无法执行{action}：{e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(PlatformError::Failed(if err.is_empty() {
            format!("{action}失败")
        } else {
            format!("{action}失败：{err}")
        }))
    }
}

fn granted(ok: bool) -> PermissionState {
    if ok {
        PermissionState::Granted
    } else {
        PermissionState::Denied
    }
}

impl rf_platform_api::PlatformBackend for Backend {
    fn info(&self) -> BackendInfo {
        INFO
    }

    fn permission(&self, permission: Permission) -> PermissionState {
        match permission {
            Permission::Accessibility => granted(ffi::accessibility_trusted()),
            Permission::ScreenCapture => granted(ffi::screen_capture_allowed()),
            Permission::InputMonitoring => granted(ffi::input_monitoring_allowed()),
            _ => PermissionState::Unsupported,
        }
    }

    fn request_permission(&self, permission: Permission) -> bool {
        match permission {
            Permission::Accessibility => ffi::request_accessibility_access(),
            Permission::ScreenCapture => ffi::request_screen_capture_access(),
            Permission::InputMonitoring => ffi::request_input_monitoring_access(),
            _ => false,
        }
    }

    fn displays(&self) -> Vec<DisplayDesc> {
        let raw = ffi::active_displays();
        let _ = input::update_park_point_from_displays(&raw);
        raw.into_iter()
            .filter(|(_, r, _)| r.size.width > 0.0 && r.size.height > 0.0)
            .map(|(id, r, primary)| DisplayDesc {
                id,
                rect: ScreenRect {
                    x: r.origin.x,
                    y: r.origin.y,
                    width: r.size.width,
                    height: r.size.height,
                },
                primary,
            })
            .collect()
    }

    fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
        if !ffi::accessibility_trusted() {
            return Err(PlatformError::PermissionDenied(Permission::Accessibility));
        }
        Ok(Box::new(input::MacInjector::default()))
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

    fn freeze_pointer(&self, frozen: bool) -> Result<(), PlatformError> {
        input::freeze(frozen)
    }

    fn screen_stream(
        &self,
        display: u32,
        max_width: u32,
    ) -> Result<Box<dyn ScreenStream>, PlatformError> {
        Ok(Box::new(screen::start(display, max_width)?))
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

    fn h264_encoder(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Box<dyn VideoEncoder>, PlatformError> {
        Ok(Box::new(video::VtEncoder::new(
            width, height, fps, bitrate,
        )?))
    }

    fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
        Ok(Box::new(video::VtDecoder::new()))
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
        if spec.is_native() {
            if !LOCAL_KEYMAP_APPLIED.swap(false, Ordering::AcqRel) {
                // 从未改写过本机映射，绝不覆盖用户自己的 hidutil / Karabiner 配置。
                return Ok(());
            }
            let status = std::process::Command::new("/usr/bin/hidutil")
                .args(["property", "--set", r#"{"UserKeyMapping":[]}"#])
                .output()
                .map_err(|e| PlatformError::Failed(format!("无法调用 hidutil：{e}")))?;
            return if status.status.success() {
                Ok(())
            } else {
                Err(PlatformError::Failed("hidutil 还原原生键位失败".to_owned()))
            };
        }
        let mut pairs = Vec::new();
        for src in [0x39u16, 0xE0, 0xE2, 0xE3, 0xE4, 0xE6, 0xE7] {
            let dst = spec.map_hid(src);
            if dst != src {
                let s_hid = 0x7_0000_0000u64 | u64::from(src);
                let d_hid = 0x7_0000_0000u64 | u64::from(dst);
                pairs.push(format!(
                    r#"{{"HIDKeyboardModifierMappingSrc":{s_hid},"HIDKeyboardModifierMappingDst":{d_hid}}}"#
                ));
            }
        }
        let json = format!(r#"{{"UserKeyMapping":[{}]}}"#, pairs.join(","));
        let status = std::process::Command::new("/usr/bin/hidutil")
            .args(["property", "--set", &json])
            .output()
            .map_err(|e| PlatformError::Failed(format!("无法调用 hidutil：{e}")))?;
        if status.status.success() {
            LOCAL_KEYMAP_APPLIED.store(true, Ordering::Release);
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&status.stderr).trim().to_owned();
            Err(PlatformError::Failed(if err.is_empty() {
                "hidutil 应用本机键位失败".to_owned()
            } else {
                format!("hidutil 失败：{err}")
            }))
        }
    }

    fn perform_system_action(&self, action: SystemAction) -> Result<(), PlatformError> {
        const CG_SESSION: &str =
            "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession";
        match action {
            SystemAction::LockScreen => {
                if Path::new(CG_SESSION).exists() {
                    run_cmd(CG_SESSION, &["-suspend"], "锁屏")
                } else {
                    run_cmd(
                        "/usr/bin/osascript",
                        &[
                            "-e",
                            r#"tell application "System Events" to keystroke "q" using {control down, command down}"#,
                        ],
                        "锁屏",
                    )
                }
            }
            SystemAction::Sleep => run_cmd("/usr/bin/pmset", &["sleepnow"], "休眠"),
            SystemAction::Reboot => run_cmd(
                "/usr/bin/osascript",
                &["-e", r#"tell application "System Events" to restart"#],
                "重启",
            ),
            SystemAction::Shutdown => run_cmd(
                "/usr/bin/osascript",
                &["-e", r#"tell application "System Events" to shut down"#],
                "关机",
            ),
            SystemAction::SendSas => Err(PlatformError::Unsupported),
        }
    }

    fn system_volume(&self) -> Option<AudioVolume> {
        let out = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "set s to get volume settings",
                "-e",
                "set v to output volume of s",
                "-e",
                "if v is missing value then return \"missing\"",
                "-e",
                "set m to output muted of s",
                "-e",
                "if m is missing value then return (v as text) & \",false\"",
                "-e",
                "return (v as text) & \",\" & (m as text)",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8(out.stdout).ok()?;
        let (vol_s, mute_s) = text.trim().split_once(',')?;
        let percent = vol_s.trim().parse::<u8>().ok()?.min(100);
        let muted = match mute_s.trim() {
            "true" => true,
            "false" => false,
            _ => return None,
        };
        Some(AudioVolume { percent, muted })
    }

    fn set_system_volume(
        &self,
        percent: Option<u8>,
        muted: Option<bool>,
    ) -> Result<AudioVolume, PlatformError> {
        let clamped = percent.map(|p| p.min(100));
        let mut scripts: Vec<String> = Vec::new();
        if let Some(p) = clamped {
            scripts.push(format!("set volume output volume {p}"));
        }
        if let Some(m) = muted {
            scripts.push(if m {
                "set volume output muted true".to_owned()
            } else {
                "set volume output muted false".to_owned()
            });
        }
        if !scripts.is_empty() {
            let mut cmd = Command::new("/usr/bin/osascript");
            cmd.stdin(Stdio::null());
            for s in &scripts {
                cmd.args(["-e", s]);
            }
            let out = cmd
                .output()
                .map_err(|e| PlatformError::Failed(format!("无法调用 osascript：{e}")))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Err(PlatformError::Failed(if err.is_empty() {
                    "设置系统音量失败".to_owned()
                } else {
                    format!("设置系统音量失败：{err}")
                }));
            }
        }
        Ok(self.system_volume().unwrap_or(AudioVolume {
            percent: clamped.unwrap_or(0),
            muted: muted.unwrap_or(false),
        }))
    }

    fn audio_playback(&self) -> Result<Box<dyn AudioPlayback>, PlatformError> {
        Ok(Box::new(audio::MacAudioPlayback::new()?))
    }
}
