//! 移动端入口：供 iOS（C ABI）和 Android（JNI）的 App 外壳调用。
//!
//! 这是 `rf-sys-*` 之外唯一允许 unsafe 的位置，只负责字符串跨语言边界的转换。
//! C 头文件见 `packaging/ios/rustflows.h`。

#![allow(unsafe_code)]

use std::ffi::{CString, c_char};
use std::panic;
use std::ptr;

use crate::{build_info, selftest::run_selftest};

/// 调用 `f`，把 panic 转成错误文本，避免 panic 跨越 FFI 边界。
fn guarded(f: fn() -> String) -> String {
    panic::catch_unwind(f).unwrap_or_else(|_| "RustFlows 内部错误".to_owned())
}

fn info_text() -> String {
    build_info().to_string()
}

fn selftest_text() -> String {
    run_selftest().to_string()
}

fn into_c(s: String) -> *mut c_char {
    // 内部不会产生 NUL；保险起见替换掉，保证 CString 构造成功。
    CString::new(s.replace('\0', " "))
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// 构建信息，UTF-8 文本。返回值必须用 [`rustflows_string_free`] 释放；失败时返回空指针。
#[unsafe(no_mangle)]
pub extern "C" fn rustflows_info() -> *mut c_char {
    into_c(guarded(info_text))
}

/// 运行设备自检并返回报告，UTF-8 文本。返回值必须用 [`rustflows_string_free`] 释放。
#[unsafe(no_mangle)]
pub extern "C" fn rustflows_selftest() -> *mut c_char {
    into_c(guarded(selftest_text))
}

/// 释放本库返回的字符串。空指针被忽略。
///
/// # Safety
///
/// `s` 必须是本库函数返回的指针，且只能释放一次。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rustflows_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: 调用方保证 s 来自 CString::into_raw，且尚未释放。
        drop(unsafe { CString::from_raw(s) });
    }
}

/// Android JNI 入口，对应 `packaging/android` 中的 `MainActivity`。
#[cfg(target_os = "android")]
pub mod jni {
    use std::ffi::CString;
    use std::ptr;

    use jni_sys::{JNIEnv, jclass, jstring};

    use super::{guarded, info_text, selftest_text};

    /// 构造 Java 字符串。文本只含基本多文种平面字符且不含 NUL，
    /// 因此标准 UTF-8 与 JNI 的 modified UTF-8 编码相同。
    ///
    /// # Safety
    ///
    /// `env` 必须是 JVM 为当前线程传入的有效 `JNIEnv` 指针。
    unsafe fn new_string(env: *mut JNIEnv, s: &str) -> jstring {
        let Ok(c) = CString::new(s.replace('\0', " ")) else {
            return ptr::null_mut();
        };
        // SAFETY: env 由 JVM 传入，在本次本地方法调用期间有效；
        // 函数表由 JVM 提供，NewStringUTF 不会保留 c 的指针。
        unsafe {
            match (**env).NewStringUTF {
                Some(new_string_utf) => new_string_utf(env, c.as_ptr()),
                None => ptr::null_mut(),
            }
        }
    }

    /// `MainActivity.nativeInfo()`。
    ///
    /// # Safety
    ///
    /// 只能由 JVM 作为本地方法调用。
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_dev_rustflows_MainActivity_nativeInfo(
        env: *mut JNIEnv,
        _class: jclass,
    ) -> jstring {
        // SAFETY: 由 JVM 调用，env 有效。
        unsafe { new_string(env, &guarded(info_text)) }
    }

    /// `MainActivity.nativeSelfTest()`。
    ///
    /// # Safety
    ///
    /// 只能由 JVM 作为本地方法调用。
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_dev_rustflows_MainActivity_nativeSelfTest(
        env: *mut JNIEnv,
        _class: jclass,
    ) -> jstring {
        // SAFETY: 由 JVM 调用，env 有效。
        unsafe { new_string(env, &guarded(selftest_text)) }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::*;

    #[test]
    fn c_abi_roundtrip() {
        for f in [rustflows_info, rustflows_selftest] {
            let p = f();
            assert!(!p.is_null());
            // SAFETY: p 来自本库，非空，以 NUL 结尾。
            let text = unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_owned();
            assert!(text.contains("RustFlows") || text.contains("自检"));
            // SAFETY: p 来自本库且只释放一次。
            unsafe { rustflows_string_free(p) };
        }
        // SAFETY: 空指针被忽略。
        unsafe { rustflows_string_free(ptr::null_mut()) };
    }
}
