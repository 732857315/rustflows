//! Android / Meta Quest（Horizon OS）/ PICO OS / Android XR 平台能力：
//!
//! - 设备外形与 XR 头显识别（手机、平板、Meta Quest 2/Pro/3/3S、PICO 4/Ultra、VIVE XR、Android XR）；
//! - 硬件 H.264 视频解码（NDK `libmediandk.so` `AMediaCodec`，60 FPS 低延迟远程桌面）；
//! - 低延迟远程音频播放（NDK `libaaudio.so` `AAudio`，48 kHz 立体声）；
//! - 系统剪贴板同步、系统浏览器拉起（一键 Git 登录）、系统代理识别与虚拟软键盘控制（纯 C JNI）；
//! - `MediaProjection` 录屏采集、`AccessibilityService` 触控/滚轮/文本注入与应用内 APK 安装器调起。

pub mod audio;
pub mod host;
pub mod video;

#[cfg(target_os = "android")]
mod device;
#[cfg(target_os = "android")]
mod jni;

#[cfg(target_os = "android")]
pub use backend::*;
#[cfg(target_os = "android")]
pub use host::{is_android_destroy_requested, register_android_exit_waker};
#[cfg(target_os = "android")]
pub use jni::{begin_android_session, end_android_session, init_android_app};

#[cfg(target_os = "android")]
mod backend {
    use rf_platform_api::{
        AccessibilityOpenResult, AccessibilityStatus, AudioCapture, AudioPlayback, AudioVolume,
        BackendCapabilities, BackendInfo, DeviceProfile, DisplayDesc, InputInjector, Permission,
        PermissionState, PlatformError, PlatformImeEvent, PlatformInputEvent, ScreenRect,
        ScreenStream, SpatialPanelEvent, SpatialPanelProps, SystemAction, VideoDecoder,
        VideoEncoder,
    };

    use crate::{audio, device, host, jni, video};

    /// 后端名称。
    pub const NAME: &str = "rf-sys-android";

    /// Android / Meta Quest 完整平台能力已实现（硬编/硬解 H.264、AAudio 播放与系统音频捕获、
    /// MediaProjection 录屏、无障碍触控与快捷键注入、剪贴板图文、原生文件选择器、独立 3D 空间多屏窗口与 APK 安装器）。
    pub const IMPLEMENTED: bool = true;

    /// 后端静态能力清单：Android 手机、平板与 Meta Quest 全面支持投屏采集、硬编硬解、键鼠/触控注入、
    /// 隐私调暗防窥、双向音频、终端与文件管理，不因设备形态阉割功能。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            capture: true,
            hardware_encode: true,
            hardware_decode: true,
            inject_keyboard: true,
            inject_pointer: true,
            inject_gestures: true,
            privacy_screen: true,
            audio_capture: true,
            audio_playback: true,
            terminal: true,
            file_transfer: true,
            ..BackendCapabilities::NONE
        },
    };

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
                Permission::ScreenCapture => granted(host::is_capturing()),
                Permission::Accessibility => host::accessibility_status().to_permission_state(),
                _ => PermissionState::Unsupported,
            }
        }

        fn request_permission(&self, permission: Permission) -> bool {
            match permission {
                Permission::ScreenCapture => host::request_screen_capture(),
                Permission::Accessibility => host::open_accessibility_settings(),
                _ => false,
            }
        }

        fn accessibility_status(&self) -> AccessibilityStatus {
            host::accessibility_status()
        }

        fn open_accessibility_settings(&self) -> AccessibilityOpenResult {
            host::open_accessibility_settings_detailed()
        }

        fn permission_generation(&self) -> u64 {
            host::permission_generation()
        }

        fn display_refresh_hz(&self) -> Option<u32> {
            host::display_refresh_hz()
        }

        fn displays(&self) -> Vec<DisplayDesc> {
            let (w, h) = host::display_size();
            vec![DisplayDesc {
                id: 0,
                rect: ScreenRect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(w),
                    height: f64::from(h),
                },
                primary: true,
            }]
        }

        fn screen_stream(
            &self,
            _display: u32,
            _max_width: u32,
        ) -> Result<Box<dyn ScreenStream>, PlatformError> {
            if !host::is_capturing() {
                if let Some(err) = host::capture_last_error() {
                    return Err(PlatformError::Failed(err));
                }
                return Err(PlatformError::PermissionDenied(Permission::ScreenCapture));
            }
            Ok(Box::new(host::AndroidScreenStream::default()))
        }

        fn stop_screen_capture(&self) {
            host::stop_screen_capture();
        }

        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            if !host::is_accessibility_enabled() {
                return Err(PlatformError::PermissionDenied(Permission::Accessibility));
            }
            Ok(Box::new(host::AndroidGestureInjector::default()))
        }

        fn device_profile(&self) -> Option<DeviceProfile> {
            Some(device::profile())
        }

        fn h264_encoder(
            &self,
            width: u32,
            height: u32,
            fps: u32,
            bitrate: u32,
        ) -> Result<Box<dyn VideoEncoder>, PlatformError> {
            Ok(Box::new(video::MediaCodecEncoder::new(
                width, height, fps, bitrate,
            )?))
        }

        fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
            Ok(Box::new(video::MediaCodecDecoder::new()))
        }

        fn audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
            audio::open_capture()
        }

        fn audio_playback(&self) -> Result<Box<dyn AudioPlayback>, PlatformError> {
            audio::open_playback()
        }

        fn clipboard_change_count(&self) -> Option<u64> {
            jni::clipboard_change_count()
        }

        fn clipboard_text(&self) -> Option<String> {
            jni::clipboard_text()
        }

        fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
            jni::set_clipboard_text(text)
        }

        fn clipboard_png(&self) -> Option<Vec<u8>> {
            host::clipboard_png()
        }

        fn set_clipboard_png(&self, png: &[u8]) -> Result<(), PlatformError> {
            host::set_clipboard_png(png)
        }

        fn open_url(&self, url: &str) -> Result<(), PlatformError> {
            jni::open_url(url)
        }

        fn system_http_proxy(&self) -> Option<String> {
            jni::system_http_proxy()
        }

        fn set_soft_keyboard(&self, visible: bool) {
            jni::set_soft_keyboard(visible);
        }

        fn set_ime_waker(&self, waker: std::sync::Arc<dyn Fn() + Send + Sync>) {
            host::set_ime_waker(waker);
        }

        fn drain_ime_events(&self) -> Vec<PlatformImeEvent> {
            host::drain_ime_events()
        }

        fn drain_platform_input_events(&self) -> Vec<PlatformInputEvent> {
            host::drain_platform_input_events()
        }

        fn set_keep_screen_on(&self, enabled: bool) {
            host::set_keep_screen_on(enabled);
        }

        fn wake_display(&self) -> Result<(), PlatformError> {
            host::wake_display()
        }

        fn sleep_display(&self) -> Result<(), PlatformError> {
            host::lock_screen()
        }

        fn set_privacy_screen(&self, enabled: bool) -> Result<(), PlatformError> {
            host::set_privacy_screen(enabled)
        }

        fn privacy_screen_active(&self) -> bool {
            host::is_privacy_screen_active()
        }

        fn perform_system_action(&self, action: SystemAction) -> Result<(), PlatformError> {
            match action {
                SystemAction::LockScreen | SystemAction::Sleep => host::lock_screen(),
                _ => Err(PlatformError::Unsupported),
            }
        }

        fn system_volume(&self) -> Option<AudioVolume> {
            host::system_volume()
        }

        fn set_system_volume(
            &self,
            percent: Option<u8>,
            muted: Option<bool>,
        ) -> Result<AudioVolume, PlatformError> {
            host::set_system_volume(percent, muted)
        }

        fn install_package(&self, path: &str) -> Result<(), PlatformError> {
            host::install_apk(path)
        }

        fn supports_file_picker(&self) -> bool {
            true
        }

        fn open_file_picker(&self) -> Result<(), PlatformError> {
            host::open_file_picker()
        }

        fn drain_picked_files(&self) -> Vec<std::path::PathBuf> {
            host::drain_picked_files()
        }

        fn open_local_file(&self, path: &str) -> Result<(), PlatformError> {
            host::open_local_file(path)
        }

        fn supports_spatial_panels(&self) -> bool {
            true
        }

        fn open_spatial_panel(&self, slot: usize, title: &str) -> Result<(), PlatformError> {
            host::open_spatial_panel(slot, title)
        }

        fn close_spatial_panel(&self, slot: usize) {
            host::close_spatial_panel(slot);
        }

        fn close_all_spatial_panels(&self) {
            host::close_all_spatial_panels();
        }

        fn is_spatial_panel_open(&self, slot: usize) -> bool {
            host::is_spatial_panel_open(slot)
        }

        fn update_spatial_panel_meta(
            &self,
            slot: usize,
            title: &str,
            subtitle: &str,
            props: SpatialPanelProps,
        ) {
            host::update_spatial_panel_meta(slot, title, subtitle, props);
        }

        fn push_spatial_panel_frame(
            &self,
            slot: usize,
            width: u32,
            height: u32,
            bgra: &[u8],
        ) -> bool {
            host::push_spatial_panel_frame(slot, width, height, bgra)
        }

        fn push_spatial_panel_frame_rects(
            &self,
            slot: usize,
            width: u32,
            height: u32,
            bgra: &[u8],
            dirty_rects: &[(u32, u32, u32, u32)],
        ) -> bool {
            host::push_spatial_panel_frame_rects(slot, width, height, bgra, dirty_rects)
        }

        fn drain_spatial_panel_events(&self) -> Vec<SpatialPanelEvent> {
            host::drain_spatial_panel_events()
        }
    }

    /// 控制 Android / Meta Quest 系统级跨应用悬浮球与前台保活服务。
    pub fn set_system_floating_orb(enabled: bool, auto_hide: bool) {
        host::set_system_floating_orb(enabled, auto_hide);
    }

    /// 检查 Android / Meta Quest 是否已授予“显示在其他应用上层”权限。
    pub fn has_system_overlay_permission() -> bool {
        host::has_system_overlay_permission()
    }

    /// 打开 Android / Meta Quest 系统悬浮窗权限设置页。
    pub fn request_system_overlay_permission() -> bool {
        host::request_system_overlay_permission()
    }

    /// 设置 Android / Meta Quest 开机静默后台自启开关（持久化至 SharedPreferences）。
    pub fn set_mobile_boot_autostart(enabled: bool) {
        host::set_mobile_boot_autostart(enabled);
    }

    /// 读取 Android / Meta Quest 开机静默后台自启开关状态。
    pub fn mobile_boot_autostart() -> bool {
        host::mobile_boot_autostart()
    }

    /// 将当前 Android / Meta Quest 应用静默退至后台（保持被控共享、RFLR 驻留与悬浮球在线）。
    pub fn move_app_to_background() {
        host::move_app_to_background();
    }
}
