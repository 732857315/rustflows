//! Android FFI 与平台能力（JNI、MediaProjection、无障碍服务、MediaCodec）
//!
//! 平台 unsafe 集中在本 crate，需维护所有权、线程、回调和生命周期说明（README §3、§5.2）。
//! 本 crate 尚未实现；非 android 目标上编译为空库。
#![cfg(target_os = "android")]

/// 后端名称。
pub const NAME: &str = "rf-sys-android";

/// 平台层是否已实现。实现采集、注入、编解码等平台能力后改为 true。
pub const IMPLEMENTED: bool = false;
