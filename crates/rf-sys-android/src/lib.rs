//! Android / Meta Quest（Horizon OS）/ PICO OS / Android XR 平台能力：
//!
//! - 设备外形与 XR 头显识别（手机、平板、Meta Quest 2/Pro/3/3S、PICO 4/Ultra、VIVE XR、Android XR）；
//! - 硬件 H.264 视频解码（NDK `libmediandk.so` `AMediaCodec`，60 FPS 低延迟远程桌面）；
//! - 系统剪贴板同步、系统浏览器拉起（一键 Git 登录）与虚拟软键盘控制（纯 C JNI，无 Java 依赖）。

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
        BackendCapabilities, BackendInfo, DeviceProfile, Permission, PermissionState,
        PlatformError, VideoDecoder,
    };

    use crate::{device, jni, video};

    /// 后端名称。
    pub const NAME: &str = "rf-sys-android";

    /// 控制端核心能力（硬解 H.264、剪贴板、浏览器、软键盘、XR 识别）已就绪；被控端录屏尚未接入，保持 false。
    pub const IMPLEMENTED: bool = false;

    /// 后端信息与已实现的能力。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            hardware_decode: true,
            ..BackendCapabilities::NONE
        },
    };

    #[derive(Debug, Default)]
    pub struct Backend;

    impl rf_platform_api::PlatformBackend for Backend {
        fn info(&self) -> BackendInfo {
            INFO
        }

        fn permission(&self, _permission: Permission) -> PermissionState {
            PermissionState::Unsupported
        }

        fn device_profile(&self) -> Option<DeviceProfile> {
            Some(device::profile())
        }

        fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
            Ok(Box::new(video::MediaCodecDecoder::new()))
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
    }
}
