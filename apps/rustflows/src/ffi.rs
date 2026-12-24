//! 移动端入口。桌面平台不编译本模块。
//!
//! - Android：NativeActivity 加载 `librustflows.so` 后调用 [`android_main`]（android-activity 约定的符号名）；
//! - iOS：App 外壳的 `main()` 调用 [`rustflows_ios_main`]，由它启动 UIKit 事件循环，不返回。
//!
//! 两者都装配与桌面版相同的插件宿主并运行统一 UI。
//! 这是 `rf-sys-*` 之外唯一允许 unsafe 的位置：导出符号需要 `#[unsafe(no_mangle)]`。

#![allow(unsafe_code)]

/// Android 入口。
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: rf_ui::AndroidApp) {
    struct SessionGuard {
        session_gen: u64,
        activity: *mut std::ffi::c_void,
    }
    impl Drop for SessionGuard {
        fn drop(&mut self) {
            rf_platform::end_android_session(self.session_gen, self.activity);
        }
    }

    let activity_ptr = app.activity_as_ptr();
    let session_gen = rf_platform::begin_android_session(app.vm_as_ptr(), activity_ptr);
    let _session_guard = SessionGuard {
        session_gen,
        activity: activity_ptr,
    };
    if let Some(dir) = app.internal_data_path() {
        crate::set_android_data_dir(dir);
    }
    // NativeActivity 没有可显示错误的地方；装配或运行失败时结束 Activity。
    if let Ok(host) = crate::host() {
        // 头显（Meta Quest 3 / PICO 4 / Android XR）用手柄射线或捏合点击，放大至接近 48dp 目标；
        // 手机与平板保持 1.0 原始 DPI 缩放以容纳更多内容。
        let zoom = match rf_platform::device_profile().form {
            rf_platform::FormFactor::Headset => 1.25,
            _ => 1.0,
        };
        let _ = rf_ui::run_android_with_lifecycle(
            app,
            Box::new(host),
            zoom,
            rf_platform::register_android_exit_waker,
            std::sync::Arc::new(rf_platform::is_android_destroy_requested),
        );
    }
}

/// iOS 入口，由外壳的 `main()` 调用。
#[cfg(target_os = "ios")]
#[unsafe(no_mangle)]
pub extern "C" fn rustflows_ios_main() {
    if let Ok(host) = crate::host() {
        let _ = rf_ui::run(Box::new(host));
    }
}
