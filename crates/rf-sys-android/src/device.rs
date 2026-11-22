//! 设备识别：读取系统属性判断是手机、平板还是运行 Meta Horizon OS 的头显（Quest 等）。
//!
//! 同一个 Android 安装包可以运行在手机和 Quest 上，界面据此显示设备外形并调整控件大小。

use std::ffi::{CStr, c_char, c_int};

use rf_platform_api::DeviceProfile;

/// `PROP_VALUE_MAX`（`sys/system_properties.h`）。
const PROP_VALUE_MAX: usize = 92;

unsafe extern "C" {
    /// bionic 提供：把属性值写入 `value`（至少 `PROP_VALUE_MAX` 字节），返回长度。
    fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
}

fn property(name: &CStr) -> Option<String> {
    let mut buf = [0 as c_char; PROP_VALUE_MAX];
    // SAFETY: `name` 是以 NUL 结尾的 C 字符串；`buf` 有 PROP_VALUE_MAX 字节，符合接口要求，
    // 函数只在调用期间写入 `buf`，写入内容以 NUL 结尾。
    let len = unsafe { __system_property_get(name.as_ptr(), buf.as_mut_ptr()) };
    if len <= 0 {
        return None;
    }
    // SAFETY: 返回值为正时 `buf` 中是以 NUL 结尾的字符串，且长度不超过缓冲区。
    let value = unsafe { CStr::from_ptr(buf.as_ptr()) };
    Some(value.to_string_lossy().trim().to_owned()).filter(|v| !v.is_empty())
}

pub(crate) fn profile() -> DeviceProfile {
    let manufacturer = property(c"ro.product.manufacturer").unwrap_or_default();
    let model = property(c"ro.product.model").unwrap_or_default();
    let characteristics = property(c"ro.build.characteristics").unwrap_or_default();
    DeviceProfile::from_android(&manufacturer, &model, &characteristics)
}
