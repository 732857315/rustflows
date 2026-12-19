//! 设置 macOS Dock 与应用切换器图标（裸二进制直接运行时同样生效）。

use std::ffi::{CStr, c_char, c_void};

type Id = *mut c_void;
type Sel = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    #[cfg(target_arch = "x86_64")]
    fn objc_msgSend_stret();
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
type MsgUsize = unsafe extern "C" fn(Id, Sel) -> usize;
type MsgIdUsize = unsafe extern "C" fn(Id, Sel, usize) -> Id;
type MsgCStr = unsafe extern "C" fn(Id, Sel) -> *const c_char;
type MsgVoidBool = unsafe extern "C" fn(Id, Sel, i8);
type MsgVoidIsize = unsafe extern "C" fn(Id, Sel, isize);
type MsgVoidUsize = unsafe extern "C" fn(Id, Sel, usize);
type MsgPoint = unsafe extern "C" fn(Id, Sel) -> NSPoint;
type MsgVoidRectBool = unsafe extern "C" fn(Id, Sel, NSRect, i8);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

/// SAFETY: 调用方需保证 `obj` 为合法 Objective-C 对象且 `s` 返回 `NSRect`（32 字节）。
unsafe fn msg_rect(obj: Id, s: Sel) -> NSRect {
    #[cfg(target_arch = "x86_64")]
    {
        type MsgStret = unsafe extern "C" fn(*mut NSRect, Id, Sel);
        let f = objc_msgSend_stret as unsafe extern "C" fn();
        // SAFETY: x86_64 macOS ABI 要求大于 16 字节的 NSRect 返回值走 objc_msgSend_stret。
        let send: MsgStret = unsafe { std::mem::transmute_copy(&f) };
        let mut out = NSRect::default();
        // SAFETY: out 有效可写，obj 与 s 由调用方保证合法。
        unsafe { send(&mut out, obj, s) };
        out
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        type MsgRet = unsafe extern "C" fn(Id, Sel) -> NSRect;
        let send: MsgRet = msg();
        // SAFETY: arm64 macOS 直接通过 objc_msgSend 返回 NSRect。
        unsafe { send(obj, s) }
    }
}

/// 将指定标题的 macOS 远程无缝切屏叠加窗提升到 `NSScreenSaverWindowLevel`（1000），
/// 覆盖 Dock、菜单栏、画中画及所有原生全屏 Space，并在 `order_front` 时强制置前而不切换 Space。
pub(crate) fn configure_overlay_window(title: &str, order_front: bool) {
    if title.is_empty() {
        return;
    }
    // CanJoinAllSpaces (1<<0) | Stationary (1<<4) | IgnoresCycle (1<<6) | FullScreenAuxiliary (1<<8)
    const BEHAVIOR: usize = (1 << 0) | (1 << 4) | (1 << 6) | (1 << 8);
    // NSScreenSaverWindowLevel = 1000：高于 Dock(20)、菜单栏(24)、状态栏(25)、弹窗(101) 与普通悬浮窗(3)。
    const LEVEL_SCREEN_SAVER: isize = 1000;

    // SAFETY: 与函数末尾 objc_autoreleasePoolPop 成对调用。
    let pool = unsafe { objc_autoreleasePoolPush() };
    // SAFETY: 静态 NUL 结尾类名。
    let ns_app_cls = unsafe { objc_getClass(c"NSApplication".as_ptr()) };
    // SAFETY: 静态 NUL 结尾类名。
    let ns_screen_cls = unsafe { objc_getClass(c"NSScreen".as_ptr()) };
    // SAFETY: 静态 NUL 结尾类名。
    let ns_event_cls = unsafe { objc_getClass(c"NSEvent".as_ptr()) };
    if ns_app_cls.is_null() {
        // SAFETY: 释放自动释放池。
        unsafe { objc_autoreleasePoolPop(pool) };
        return;
    }

    let send_id: MsgId = msg();
    let send_usize: MsgUsize = msg();
    let send_id_usize: MsgIdUsize = msg();
    let send_cstr: MsgCStr = msg();
    let send_void: MsgVoid = msg();
    let send_void_bool: MsgVoidBool = msg();
    let send_void_isize: MsgVoidIsize = msg();
    let send_void_usize: MsgVoidUsize = msg();
    let send_point: MsgPoint = msg();
    let send_set_frame: MsgVoidRectBool = msg();

    // SAFETY: 获取共享 NSApplication 实例。
    let app = unsafe { send_id(ns_app_cls, sel(c"sharedApplication")) };
    let windows = if app.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: app 非空且为共享 NSApplication 实例，windows 返回当前应用 NSWindow 数组。
        unsafe { send_id(app, sel(c"windows")) }
    };
    if !windows.is_null() {
        // SAFETY: windows 为合法 NSArray。
        let count = unsafe { send_usize(windows, sel(c"count")) };
        let mut target: Id = std::ptr::null_mut();
        for i in 0..count {
            // SAFETY: 0 <= i < count。
            let win = unsafe { send_id_usize(windows, sel(c"objectAtIndex:"), i) };
            if win.is_null() {
                continue;
            }
            // SAFETY: -[NSWindow title] 返回 NSString 或 nil。
            let ns_title = unsafe { send_id(win, sel(c"title")) };
            if ns_title.is_null() {
                continue;
            }
            // SAFETY: -[NSString UTF8String] 返回由自动释放池托管的 NUL 结尾 UTF-8 指针。
            let raw = unsafe { send_cstr(ns_title, sel(c"UTF8String")) };
            if !raw.is_null() {
                // SAFETY: raw 有效且以 NUL 结尾。
                if let Ok(s) = unsafe { CStr::from_ptr(raw) }.to_str()
                    && s == title
                {
                    target = win;
                    break;
                }
            }
        }
        if !target.is_null() {
            // SAFETY: 失活（RustFlows 在后台）时不隐藏叠加窗。
            unsafe { send_void_bool(target, sel(c"setHidesOnDeactivate:"), 0) };
            // SAFETY: 不允许被系统 Hide 命令隐藏。
            unsafe { send_void_bool(target, sel(c"setCanHide:"), 0) };
            // SAFETY: 允许跨所有 Space 与原生全屏应用之上显示，不触发 Space 切换动画。
            unsafe { send_void_usize(target, sel(c"setCollectionBehavior:"), BEHAVIOR) };
            // SAFETY: 先将层级升至 NSScreenSaverWindowLevel，确保 setFrame 不会被菜单栏裁剪。
            unsafe { send_void_isize(target, sel(c"setLevel:"), LEVEL_SCREEN_SAVER) };

            // 优先匹配当前鼠标所在的物理屏幕（多屏下精准覆盖用户越边离开的那块屏）。
            let mut screen: Id = std::ptr::null_mut();
            if !ns_screen_cls.is_null() && !ns_event_cls.is_null() {
                // SAFETY: +[NSEvent mouseLocation] 返回全局 Cocoa 坐标系下的鼠标位置。
                let mouse = unsafe { send_point(ns_event_cls, sel(c"mouseLocation")) };
                // SAFETY: +[NSScreen screens] 返回全部显示器数组。
                let screens = unsafe { send_id(ns_screen_cls, sel(c"screens")) };
                if !screens.is_null() {
                    // SAFETY: screens 为合法 NSArray。
                    let sc = unsafe { send_usize(screens, sel(c"count")) };
                    let sel_frame = sel(c"frame");
                    for i in 0..sc {
                        // SAFETY: 0 <= i < sc。
                        let s_obj = unsafe { send_id_usize(screens, sel(c"objectAtIndex:"), i) };
                        if s_obj.is_null() {
                            continue;
                        }
                        // SAFETY: s_obj 为合法 NSScreen。
                        let r = unsafe { msg_rect(s_obj, sel_frame) };
                        if mouse.x >= r.origin.x
                            && mouse.x <= r.origin.x + r.size.width
                            && mouse.y >= r.origin.y
                            && mouse.y <= r.origin.y + r.size.height
                        {
                            screen = s_obj;
                            break;
                        }
                    }
                }
            }
            if screen.is_null() {
                // SAFETY: 回退到窗口当前所在屏幕。
                screen = unsafe { send_id(target, sel(c"screen")) };
            }
            if screen.is_null() && !ns_screen_cls.is_null() {
                // SAFETY: 回退到主屏幕。
                screen = unsafe { send_id(ns_screen_cls, sel(c"mainScreen")) };
            }
            if !screen.is_null() {
                // SAFETY: 读取目标屏幕完整 frame（含菜单栏与 Dock 区域）。
                let frame = unsafe { msg_rect(screen, sel(c"frame")) };
                if frame.size.width > 0.0 && frame.size.height > 0.0 {
                    // SAFETY: 将叠加窗铺满目标屏幕全区。
                    unsafe { send_set_frame(target, sel(c"setFrame:display:"), frame, 1) };
                }
            }
            if order_front {
                // SAFETY: 强制置于所有其他应用窗口之上且不抢占/切换当前全屏 Space。
                unsafe { send_void(target, sel(c"orderFrontRegardless")) };
            }
        }
    }

    // SAFETY: 释放自动释放池。
    unsafe { objc_autoreleasePoolPop(pool) };
}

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
