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
