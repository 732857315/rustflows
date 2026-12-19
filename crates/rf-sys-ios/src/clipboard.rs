//! iOS 剪贴板（UIPasteboard，经 Objective-C 运行时调用）。
//!
//! 每次调用都在自己的自动释放池中进行，避免 Objective-C 临时对象泄漏。

use std::ffi::{CStr, c_char, c_void};

use rf_platform_api::PlatformError;

type Id = *mut c_void;
type Sel = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        len: isize,
        encoding: u32,
        external: u8,
    ) -> Id;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CFNetwork", kind = "framework")]
unsafe extern "C" {
    fn CFNetworkCopySystemProxySettings() -> Id;
}

const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8

type MsgId = unsafe extern "C" fn(Id, Sel) -> Id;
type MsgIdId = unsafe extern "C" fn(Id, Sel, Id) -> Id;
type MsgI64 = unsafe extern "C" fn(Id, Sel) -> i64;
type MsgPtr = unsafe extern "C" fn(Id, Sel) -> *const c_char;
type MsgVoidId = unsafe extern "C" fn(Id, Sel, Id);
type MsgOpenUrl = unsafe extern "C" fn(Id, Sel, Id, Id, Id);

fn msg<F: Copy>() -> F {
    let f = objc_msgSend as unsafe extern "C" fn();
    // SAFETY: F 是与被调用方法签名一致的 extern "C" 函数指针类型。
    unsafe { std::mem::transmute_copy(&f) }
}

fn sel(name: &CStr) -> Sel {
    // SAFETY: name 为静态以 NUL 结尾的 Objective-C 选择子。
    unsafe { sel_registerName(name.as_ptr()) }
}

fn pooled<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: 与下方的 objc_autoreleasePoolPop 成对调用。
    let pool = unsafe { objc_autoreleasePoolPush() };
    let out = f();
    // SAFETY: pool 来自上方 Push。
    unsafe { objc_autoreleasePoolPop(pool) };
    out
}

fn general_pasteboard() -> Option<Id> {
    // SAFETY: 类名为静态以 NUL 结尾的字符串。
    let class = unsafe { objc_getClass(c"UIPasteboard".as_ptr()) };
    if class.is_null() {
        return None;
    }
    let send: MsgId = msg();
    // SAFETY: +[UIPasteboard generalPasteboard] 返回 UIPasteboard *。
    let pb = unsafe { send(class, sel(c"generalPasteboard")) };
    (!pb.is_null()).then_some(pb)
}

pub(crate) fn change_count() -> Option<u64> {
    pooled(|| {
        let pb = general_pasteboard()?;
        let send: MsgI64 = msg();
        // SAFETY: -[UIPasteboard changeCount] 返回 NSInteger。
        let n = unsafe { send(pb, sel(c"changeCount")) };
        u64::try_from(n).ok()
    })
}

pub(crate) fn text() -> Option<String> {
    pooled(|| {
        let pb = general_pasteboard()?;
        let send_id: MsgId = msg();
        // SAFETY: -[UIPasteboard string] 返回 NSString * 或 nil。
        let ns = unsafe { send_id(pb, sel(c"string")) };
        if ns.is_null() {
            return None;
        }
        let send_ptr: MsgPtr = msg();
        // SAFETY: -[NSString UTF8String] 返回指向当前自动释放池内的 UTF-8 C 字符串。
        let ptr = unsafe { send_ptr(ns, sel(c"UTF8String")) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: ptr 由 UTF8String 返回，在当前自动释放池内有效且以 NUL 结尾。
        let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
        String::from_utf8(bytes.to_vec()).ok()
    })
}

pub(crate) fn set_text(value: &str) -> Result<(), PlatformError> {
    pooled(|| {
        let pb = general_pasteboard()
            .ok_or_else(|| PlatformError::Failed("无法取得 UIPasteboard".to_owned()))?;
        // SAFETY: 由 UTF-8 字节创建不可变 CFString，并在下方释放。
        let s = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                value.as_ptr(),
                value.len() as isize,
                UTF8,
                0,
            )
        };
        if s.is_null() {
            return Err(PlatformError::Failed("无法构造剪贴板字符串".to_owned()));
        }
        let send: MsgVoidId = msg();
        // SAFETY: -[UIPasteboard setString:] 接受可 toll-free 桥接的 CFStringRef。
        unsafe { send(pb, sel(c"setString:"), s) };
        // SAFETY: 释放上面创建的 CFString。
        unsafe { CFRelease(s.cast_const()) };
        Ok(())
    })
}

/// 通过 `UIApplication.sharedApplication openURL:options:completionHandler:` 在 Safari 中打开登录网址。
pub(crate) fn open_url(url: &str) -> Result<(), PlatformError> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(PlatformError::Failed("无效的网址".to_owned()));
    }
    pooled(|| {
        // SAFETY: 类名为静态 NUL 字符串。
        let url_cls = unsafe { objc_getClass(c"NSURL".as_ptr()) };
        // SAFETY: 同上。
        let app_cls = unsafe { objc_getClass(c"UIApplication".as_ptr()) };
        if url_cls.is_null() || app_cls.is_null() {
            return Err(PlatformError::Failed("无法取得 UIApplication/NSURL".to_owned()));
        }
        // SAFETY: 由 UTF-8 字节创建不可变 CFString，并在下方释放。
        let cf_str = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                trimmed.as_ptr(),
                trimmed.len() as isize,
                UTF8,
                0,
            )
        };
        if cf_str.is_null() {
            return Err(PlatformError::Failed("无法构造网址字符串".to_owned()));
        }
        let make_url: MsgIdId = msg();
        // SAFETY: +[NSURL URLWithString:] 接受 NSString * 并返回 autoreleased NSURL *。
        let ns_url = unsafe { make_url(url_cls, sel(c"URLWithString:"), cf_str) };
        // SAFETY: 释放上方创建的 CFString。
        unsafe { CFRelease(cf_str.cast_const()) };
        if ns_url.is_null() {
            return Err(PlatformError::Failed("无法解析网址".to_owned()));
        }
        let shared_fn: MsgId = msg();
        // SAFETY: +[UIApplication sharedApplication] 返回当前应用实例。
        let app = unsafe { shared_fn(app_cls, sel(c"sharedApplication")) };
        if app.is_null() {
            return Err(PlatformError::Failed("无法取得 UIApplication 实例".to_owned()));
        }
        let open_fn: MsgOpenUrl = msg();
        // SAFETY: -[UIApplication openURL:options:completionHandler:]，options 与 completionHandler 允许传 nil。
        unsafe {
            open_fn(
                app,
                sel(c"openURL:options:completionHandler:"),
                ns_url,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        Ok(())
    })
}

fn dict_object_for_key(dict: Id, key: &str) -> Option<Id> {
    // SAFETY: key 为有效 UTF-8 字节，返回的对象在下方由 CFRelease 释放。
    let cf_key = unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            key.as_ptr(),
            key.len() as isize,
            UTF8,
            0,
        )
    };
    if cf_key.is_null() {
        return None;
    }
    let get: MsgIdId = msg();
    // SAFETY: CFDictionaryRef 与 NSDictionary toll-free 桥接，objectForKey: 返回非拥有引用或 nil。
    let val = unsafe { get(dict, sel(c"objectForKey:"), cf_key) };
    // SAFETY: 释放上方创建的 CFString 键。
    unsafe { CFRelease(cf_key.cast_const()) };
    (!val.is_null()).then_some(val)
}

/// 读取 iOS / iPadOS 系统网络代理配置（`CFNetworkCopySystemProxySettings`）。
pub(crate) fn system_http_proxy() -> Option<String> {
    pooled(|| {
        // SAFETY: 无参数 CoreFoundation 工厂函数，返回由调用方持有的 CFDictionaryRef 或 NULL。
        let dict = unsafe { CFNetworkCopySystemProxySettings() };
        if dict.is_null() {
            return None;
        }
        let get_i64: MsgI64 = msg();
        let get_ptr: MsgPtr = msg();
        let mut found = None;
        for (en_k, host_k, port_k) in [
            ("HTTPSEnable", "HTTPSProxy", "HTTPSPort"),
            ("HTTPEnable", "HTTPProxy", "HTTPPort"),
        ] {
            let Some(en_obj) = dict_object_for_key(dict, en_k) else {
                continue;
            };
            // SAFETY: NSNumber 支持 integerValue。
            let enabled = unsafe { get_i64(en_obj, sel(c"integerValue")) };
            if enabled == 0 {
                continue;
            }
            let (Some(host_obj), Some(port_obj)) = (
                dict_object_for_key(dict, host_k),
                dict_object_for_key(dict, port_k),
            ) else {
                continue;
            };
            // SAFETY: NSString UTF8String 返回当前自动释放池内有效的 NUL 结尾指针或 NULL。
            let host_ptr = unsafe { get_ptr(host_obj, sel(c"UTF8String")) };
            if host_ptr.is_null() {
                continue;
            }
            // SAFETY: host_ptr 非空且以 NUL 结尾。
            let host = unsafe { CStr::from_ptr(host_ptr) }
                .to_string_lossy()
                .trim()
                .trim_matches(['[', ']'])
                .to_owned();
            // SAFETY: NSNumber 支持 integerValue。
            let port_raw = unsafe { get_i64(port_obj, sel(c"integerValue")) };
            if let Ok(port) = u16::try_from(port_raw)
                && port > 0
                && !host.is_empty()
                && !host.contains(char::is_whitespace)
            {
                found = Some(if host.contains(':') {
                    format!("http://[{host}]:{port}")
                } else {
                    format!("http://{host}:{port}")
                });
                break;
            }
        }
        // SAFETY: 与 CFNetworkCopySystemProxySettings 成对释放。
        unsafe { CFRelease(dict.cast_const()) };
        found
    })
}
