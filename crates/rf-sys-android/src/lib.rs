//! Android FFI 与平台能力（JNI、MediaProjection、无障碍服务、MediaCodec）
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//! 已实现：设备识别（手机、平板或 Meta Quest 等运行 Horizon OS 的头显）。采集、注入与编解码
//! 尚未实现。非 android 目标上编译为空库。
#![cfg(target_os = "android")]

mod device;

/// 后端名称。
pub const NAME: &str = "rf-sys-android";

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

    fn device_profile(&self) -> Option<rf_platform_api::DeviceProfile> {
        Some(device::profile())
    }
}
