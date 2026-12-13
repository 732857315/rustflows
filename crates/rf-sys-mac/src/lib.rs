//! macOS FFI 与平台能力
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//! 非 macos 目标上编译为空库。
//!
//! 已实现：键鼠注入（CGEventPost）、全局键鼠捕获与拦截（CGEventTap）、光标定位与冻结、
//! 屏幕采集（CGDisplayStream）、H.264 硬件编解码（VideoToolbox）、权限查询。
#![cfg(target_os = "macos")]

mod clipboard;
mod ffi;
mod icon;
mod input;
mod keymap;
mod privacy;
mod screen;
mod video;

use rf_platform_api::{
    BackendCapabilities, BackendInfo, CaptureHandler, DisplayDesc, InputCapture, InputInjector,
    Permission, PermissionState, PlatformError, ScreenRect, ScreenStream, VideoDecoder,
    VideoEncoder,
};

/// 后端名称。
pub const NAME: &str = "rf-sys-mac";

/// 将 PNG 数据设为当前 macOS 进程在 Dock 与应用切换器中的图标。
pub fn set_app_icon_png(png_bytes: &[u8]) {
    icon::set_dock_icon_png(png_bytes);
}

/// 平台层是否已完整实现（采集与编解码尚未接入，因此为 false）。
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
        privacy_screen: true,
        ..BackendCapabilities::NONE
    },
};

/// macOS 后端。
#[derive(Debug, Default)]
pub struct Backend;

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
        ffi::active_displays()
            .into_iter()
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
}
