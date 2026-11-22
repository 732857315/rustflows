//! iOS FFI 与平台能力（ReplayKit、VideoToolbox、UIKit 输入）
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//! 本 crate 尚未实现；非 ios 目标上编译为空库。
#![cfg(target_os = "ios")]

/// 后端名称。
pub const NAME: &str = "rf-sys-ios";

/// 平台层是否已实现。实现采集、注入、编解码等平台能力后改为 true。
pub const IMPLEMENTED: bool = false;

pub const INFO: rf_platform_api::BackendInfo = rf_platform_api::BackendInfo::unimplemented(NAME);

#[derive(Debug, Default)]
pub struct Backend;

impl rf_platform_api::PlatformBackend for Backend {
    fn info(&self) -> rf_platform_api::BackendInfo {
        INFO
    }

    fn permission(
        &self,
        _permission: rf_platform_api::Permission,
    ) -> rf_platform_api::PermissionState {
        rf_platform_api::PermissionState::Unsupported
    }
}
