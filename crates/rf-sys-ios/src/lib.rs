//! iOS / iPadOS FFI 与平台能力（VideoToolbox H.264 硬解、UIPasteboard 剪贴板）。
//!
//! 平台 unsafe 集中在本 crate；iOS 系统策略不允许第三方 App 注入全局键鼠，
//! 因此 iOS 作为控制端使用（查看并操作远端桌面、同步剪贴板与 SSH）。

pub mod video;

#[cfg(target_os = "ios")]
mod clipboard;

#[cfg(target_os = "ios")]
pub use backend::*;

#[cfg(target_os = "ios")]
mod backend {
    use rf_platform_api::{
        BackendCapabilities, BackendInfo, Permission, PermissionState, PlatformError, VideoDecoder,
    };

    use crate::{clipboard, video};

    /// 后端名称。
    pub const NAME: &str = "rf-sys-ios";

    /// ReplayKit 录屏扩展尚未接入，因此完整实现标记保持 false。
    pub const IMPLEMENTED: bool = false;

    /// 后端信息与已实现的能力。
    pub const INFO: BackendInfo = BackendInfo {
        name: NAME,
        implemented: IMPLEMENTED,
        capabilities: BackendCapabilities {
            hardware_decode: true,
            terminal: true,
            ..BackendCapabilities::NONE
        },
    };

    /// iOS 后端。
    #[derive(Debug, Default)]
    pub struct Backend;

    impl rf_platform_api::PlatformBackend for Backend {
        fn info(&self) -> BackendInfo {
            INFO
        }

        fn permission(&self, _permission: Permission) -> PermissionState {
            PermissionState::Unsupported
        }

        fn h264_decoder(&self) -> Result<Box<dyn VideoDecoder>, PlatformError> {
            Ok(Box::new(video::VtDecoder::new()))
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

        fn open_url(&self, url: &str) -> Result<(), PlatformError> {
            clipboard::open_url(url)
        }

        fn system_http_proxy(&self) -> Option<String> {
            clipboard::system_http_proxy()
        }
    }
}
