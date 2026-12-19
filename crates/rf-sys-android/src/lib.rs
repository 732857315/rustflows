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
pub use jni::init_android_app;

#[cfg(target_os = "android")]
mod backend {
    use rf_platform_api::{
        AudioPlayback, BackendCapabilities, BackendInfo, DeviceProfile, DisplayDesc, FormFactor,
        InputInjector, Permission, PermissionState, PlatformError, PlatformImeEvent, ScreenRect,
        ScreenStream, VideoDecoder,
    };

    use crate::{audio, device, host, jni, video};

    /// 后端名称。
    pub const NAME: &str = "rf-sys-android";

    /// Android / Meta Quest 完整平台能力已实现（硬解 H.264、AAudio 播放、MediaProjection 录屏、无障碍触控与文本注入、剪贴板、APK 安装器）。
    pub const IMPLEMENTED: bool = true;

    /// 后端静态能力清单：运行时权限状态通过 `permission()` 查询，不再用能力开关隐藏被控入口。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            capture: true,
            hardware_decode: true,
            inject_gestures: true,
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
                Permission::Accessibility => {
                    // Meta Quest / Horizon OS 与多数 XR 头显未开放第三方无障碍服务设置入口，诚实回报 Unsupported。
                    if device::profile().form == FormFactor::Headset {
                        PermissionState::Unsupported
                    } else {
                        granted(host::is_accessibility_enabled())
                    }
                }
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
                return Err(PlatformError::PermissionDenied(Permission::ScreenCapture));
            }
            Ok(Box::new(host::AndroidScreenStream))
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

        fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
            Ok(Box::new(video::MediaCodecDecoder::new()))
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

        fn install_package(&self, path: &str) -> Result<(), PlatformError> {
            host::install_apk(path)
        }
    }
}
