//! 设置 macOS Dock 与应用切换器图标（裸二进制直接运行时同样生效）。

use std::ffi::{CStr, c_char, c_void};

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

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

type MsgId = unsafe extern "C" fn(Id, Sel) -> Id;
type MsgIdPtrUsize = unsafe extern "C" fn(Id, Sel, *const c_void, usize) -> Id;
type MsgIdId = unsafe extern "C" fn(Id, Sel, Id) -> Id;
type MsgVoidId = unsafe extern "C" fn(Id, Sel, Id);
type MsgVoid = unsafe extern "C" fn(Id, Sel);

fn msg<F: Copy>() -> F {
    let f = objc_msgSend as unsafe extern "C" fn();
    // SAFETY: F 与被调用的 Objective-C 方法签名一致，且大小与函数指针相同。
    unsafe { std::mem::transmute_copy(&f) }
}

fn sel(name: &CStr) -> Sel {
    // SAFETY: name 是以 NUL 结尾的合法选择子名称。
    unsafe { sel_registerName(name.as_ptr()) }
}

/// 将 PNG 图像设为当前 macOS 应用的 Dock 图标（必须在主线程调用）。
pub(crate) fn set_dock_icon_png(png_bytes: &[u8]) {
    if png_bytes.is_empty() {
        return;
    }
    // SAFETY: 与下方的 objc_autoreleasePoolPop 成对调用。
    let pool = unsafe { objc_autoreleasePoolPush() };

    // SAFETY: 传入合法静态 NUL 结尾类名。
    let ns_app_cls = unsafe { objc_getClass(c"NSApplication".as_ptr()) };
    // SAFETY: 传入合法静态 NUL 结尾类名。
    let ns_data_cls = unsafe { objc_getClass(c"NSData".as_ptr()) };
    // SAFETY: 传入合法静态 NUL 结尾类名。
    let ns_image_cls = unsafe { objc_getClass(c"NSImage".as_ptr()) };

    if !ns_app_cls.is_null() && !ns_data_cls.is_null() && !ns_image_cls.is_null() {
        let send_id: MsgId = msg();
        let send_data: MsgIdPtrUsize = msg();
        let send_init_data: MsgIdId = msg();
        let send_set_icon: MsgVoidId = msg();
        let send_release: MsgVoid = msg();

        // SAFETY: +[NSApplication sharedApplication] 返回主应用单例。
        let app = unsafe { send_id(ns_app_cls, sel(c"sharedApplication")) };
        // SAFETY: +[NSData dataWithBytes:length:] 复制传入的只读切片，返回自动释放对象。
        let data = unsafe {
            send_data(
                ns_data_cls,
                sel(c"dataWithBytes:length:"),
                png_bytes.as_ptr().cast(),
                png_bytes.len(),
            )
        };
        if !app.is_null() && !data.is_null() {
            // SAFETY: +[NSImage alloc] 分配未初始化对象。
            let alloc = unsafe { send_id(ns_image_cls, sel(c"alloc")) };
            if !alloc.is_null() {
                // SAFETY: -[NSImage initWithData:] 从 PNG NSData 初始化图像对象，调用方持有所有权。
                let image = unsafe { send_init_data(alloc, sel(c"initWithData:"), data) };
                if !image.is_null() {
                    // SAFETY: -[NSApplication setApplicationIconImage:] 内部保留图像引用。
                    unsafe { send_set_icon(app, sel(c"setApplicationIconImage:"), image) };
                    // SAFETY: 释放上面 alloc/initWithData: 持有的所有权。
                    unsafe { send_release(image, sel(c"release")) };
                }
            }
        }
    }

    // SAFETY: 释放上面 push 建立的自动释放池。
    unsafe { objc_autoreleasePoolPop(pool) };
}
