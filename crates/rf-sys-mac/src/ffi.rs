//! CoreGraphics / CoreFoundation / ApplicationServices 的最小 FFI 封装。
//!
//! 每个 `unsafe` 调用都包在一个函数里并写明前提；对外只暴露安全函数。
//! 所有权约定：名字含 Create 的函数返回需要 CFRelease 的对象，由 [`Owned`] 负责释放。

use std::ffi::{c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::OnceLock;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CGPoint {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CGSize {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CGRect {
    pub(crate) origin: CGPoint,
    pub(crate) size: CGSize,
}

pub(crate) type CGEventRef = *mut c_void;
type CFTypeRef = *const c_void;
pub(crate) type CFMachPortRef = *mut c_void;
pub(crate) type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFStringRef = *const c_void;

pub(crate) type TapCallback = extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user: *mut c_void,
) -> CGEventRef;

// 事件投递位置与事件拦截选项。
pub(crate) const HID_EVENT_TAP: u32 = 0;
pub(crate) const SESSION_EVENT_TAP: u32 = 1;
pub(crate) const HEAD_INSERT: u32 = 0;
pub(crate) const TAP_OPTION_DEFAULT: u32 = 0;
/// 系统 HID 事件源（`kCGEventSourceStateHIDSystemState = 1`）：保留真实键盘布局与 `NX_NONCOALESCEDMASK`，
/// 同时由注入器显式覆写修饰键位，避免 `Private(-1)` 在部分应用/输入法中丢失非合并标志或状态不同步。
pub(crate) const EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;

// 事件类型。
pub(crate) const LEFT_DOWN: u32 = 1;
pub(crate) const LEFT_UP: u32 = 2;
pub(crate) const RIGHT_DOWN: u32 = 3;
pub(crate) const RIGHT_UP: u32 = 4;
pub(crate) const MOUSE_MOVED: u32 = 5;
pub(crate) const LEFT_DRAGGED: u32 = 6;
pub(crate) const RIGHT_DRAGGED: u32 = 7;
pub(crate) const KEY_DOWN: u32 = 10;
pub(crate) const KEY_UP: u32 = 11;
pub(crate) const FLAGS_CHANGED: u32 = 12;
pub(crate) const SCROLL_WHEEL: u32 = 22;
pub(crate) const OTHER_DOWN: u32 = 25;
pub(crate) const OTHER_UP: u32 = 26;
pub(crate) const OTHER_DRAGGED: u32 = 27;
pub(crate) const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
pub(crate) const TAP_DISABLED_BY_USER: u32 = 0xFFFF_FFFF;

// 事件字段。
pub(crate) const FIELD_CLICK_STATE: u32 = 1;
pub(crate) const FIELD_BUTTON_NUMBER: u32 = 3;
pub(crate) const FIELD_DELTA_X: u32 = 4;
pub(crate) const FIELD_DELTA_Y: u32 = 5;
pub(crate) const FIELD_KEYCODE: u32 = 9;
pub(crate) const FIELD_USER_DATA: u32 = 42;
pub(crate) const FIELD_SCROLL_POINT_DELTA_1: u32 = 96;
pub(crate) const FIELD_SCROLL_POINT_DELTA_2: u32 = 97;

pub(crate) const SCROLL_UNIT_PIXEL: u32 = 0;

unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventCreate(source: *mut c_void) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: *mut c_void,
        kind: u32,
        pos: CGPoint,
        button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: *mut c_void, keycode: u16, down: bool) -> CGEventRef;
    fn CGEventSetType(event: CGEventRef, kind: u32);
    fn CGEventCreateScrollWheelEvent2(
        source: *mut c_void,
        units: u32,
        count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGWarpMouseCursorPosition(pos: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGShieldingWindowLevel() -> i32;
    fn CGSetDisplayTransferByTable(
        display: u32,
        table_size: u32,
        red_table: *const f32,
        green_table: *const f32,
        blue_table: *const f32,
    ) -> i32;
    fn CGDisplayRestoreColorSyncSettings();
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        mask: u64,
        callback: TapCallback,
        user: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;

    fn CFRelease(cf: CFTypeRef);
    fn CFStringCreateWithCString(
        alloc: CFTypeRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFMachPortCreateRunLoopSource(
        alloc: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    static kCFRunLoopCommonModes: CFStringRef;

    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
    static kAXTrustedCheckOptionPrompt: CFTypeRef;

    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {}
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {}

/// 持有一个 CoreFoundation 对象，丢弃时 CFRelease。
pub(crate) struct Owned(NonNull<c_void>);

impl std::fmt::Debug for Owned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Owned").field(&self.0).finish()
    }
}

impl Owned {
    fn new(ptr: *mut c_void) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    pub(crate) fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: 指针来自 Create 系列函数且非空，所有权在本对象，只释放一次。
        unsafe { CFRelease(self.0.as_ptr()) };
    }
}

// 本对象只在创建它的线程上使用；事件对象本身可跨线程投递。
// SAFETY: CGEvent 是不可变引用计数对象，CFRelease 线程安全。
unsafe impl Send for Owned {}

/// 全部活动显示器：(编号, 全局矩形, 是否主显示器)。
pub(crate) fn active_displays() -> Vec<(u32, CGRect, bool)> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: ids 有 32 个元素，max 与之一致；count 为有效的输出指针。
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Vec::new();
    }
    // SAFETY: 无参数，只读查询。
    let main = unsafe { CGMainDisplayID() };
    ids[..(count as usize).min(ids.len())]
        .iter()
        .map(|&id| {
            // SAFETY: id 来自系统的活动显示器列表。
            let rect = unsafe { CGDisplayBounds(id) };
            (id, rect, id == main)
        })
        .collect()
}

pub(crate) fn main_display_bounds() -> CGRect {
    // SAFETY: 无参数，只读查询。
    let id = unsafe { CGMainDisplayID() };
    // SAFETY: id 来自系统，CGDisplayBounds 对无效 id 返回空矩形。
    unsafe { CGDisplayBounds(id) }
}

/// 当前光标位置（全局逻辑点）。
pub(crate) fn cursor_location() -> CGPoint {
    // SAFETY: 传入空 source 是文档允许的用法。
    let event = Owned::new(unsafe { CGEventCreate(std::ptr::null_mut()) });
    match event {
        // SAFETY: e 是有效的事件对象。
        Some(e) => unsafe { CGEventGetLocation(e.as_ptr()) },
        None => CGPoint { x: 0.0, y: 0.0 },
    }
}

pub(crate) fn hid_event_source() -> Option<Owned> {
    // SAFETY: kCGEventSourceStateHIDSystemState (1) 是 CoreGraphics 文档常量，返回需 CFRelease 的事件源。
    Owned::new(unsafe { CGEventSourceCreate(EVENT_SOURCE_STATE_HID_SYSTEM) })
}

pub(crate) fn hid_flags_state() -> u64 {
    // SAFETY: kCGEventSourceStateHIDSystemState (1) 是 CoreGraphics 只读状态查询。
    unsafe { CGEventSourceFlagsState(EVENT_SOURCE_STATE_HID_SYSTEM) }
}

pub(crate) fn mouse_event(
    source: Option<&Owned>,
    kind: u32,
    pos: CGPoint,
    button: u32,
) -> Option<Owned> {
    let src = source.map_or(std::ptr::null_mut(), Owned::as_ptr);
    // SAFETY: src 为空或有效 CGEventSourceRef；kind/button 为文档常量。
    Owned::new(unsafe { CGEventCreateMouseEvent(src, kind, pos, button) })
}

pub(crate) fn keyboard_event(
    source: Option<&Owned>,
    keycode: u16,
    down: bool,
) -> Option<Owned> {
    let src = source.map_or(std::ptr::null_mut(), Owned::as_ptr);
    // SAFETY: src 为空或有效 CGEventSourceRef。
    Owned::new(unsafe { CGEventCreateKeyboardEvent(src, keycode, down) })
}

pub(crate) fn set_type(event: &Owned, kind: u32) {
    // SAFETY: event 有效，kind 为文档事件类型常量。
    unsafe { CGEventSetType(event.as_ptr(), kind) };
}

pub(crate) fn scroll_event(source: Option<&Owned>, dy: i32, dx: i32) -> Option<Owned> {
    let src = source.map_or(std::ptr::null_mut(), Owned::as_ptr);
    // SAFETY: src 为空或有效 CGEventSourceRef；两个滚轮轴，单位为像素。
    Owned::new(unsafe {
        CGEventCreateScrollWheelEvent2(src, SCROLL_UNIT_PIXEL, 2, dy, dx, 0)
    })
}

pub(crate) fn set_flags(event: &Owned, flags: u64) {
    // SAFETY: event 有效。
    unsafe { CGEventSetFlags(event.as_ptr(), flags) };
}

pub(crate) fn set_field(event: &Owned, field: u32, value: i64) {
    // SAFETY: event 有效，field 为文档常量。
    unsafe { CGEventSetIntegerValueField(event.as_ptr(), field, value) };
}

pub(crate) fn post(event: &Owned) {
    // SAFETY: event 有效；投递到 HID 层。
    unsafe { CGEventPost(HID_EVENT_TAP, event.as_ptr()) };
}

/// 读取事件回调收到的（借用的）事件字段。
pub(crate) fn event_field(event: CGEventRef, field: u32) -> i64 {
    // SAFETY: 调用方保证 event 是回调期间有效的事件。
    unsafe { CGEventGetIntegerValueField(event, field) }
}

pub(crate) fn event_flags(event: CGEventRef) -> u64 {
    // SAFETY: 同上。
    unsafe { CGEventGetFlags(event) }
}

pub(crate) fn event_location(event: CGEventRef) -> CGPoint {
    // SAFETY: 同上。
    unsafe { CGEventGetLocation(event) }
}

pub(crate) fn warp(pos: CGPoint) -> bool {
    // SAFETY: 只移动光标位置。
    unsafe { CGWarpMouseCursorPosition(pos) == 0 }
}

pub(crate) fn associate_mouse(connected: bool) -> bool {
    // SAFETY: 只切换鼠标与光标是否联动。
    unsafe { CGAssociateMouseAndMouseCursorPosition(i32::from(connected)) == 0 }
}

pub(crate) fn set_cursor_hidden(hidden: bool) {
    // SAFETY: 只读查询主显示器编号。
    let main = unsafe { CGMainDisplayID() };
    if hidden {
        // SAFETY: 隐藏主显示器光标（与 show 成对调用）。
        let _ = unsafe { CGDisplayHideCursor(main) };
    } else {
        // SAFETY: 恢复显示主显示器光标。
        let _ = unsafe { CGDisplayShowCursor(main) };
    }
}

pub(crate) fn tap_create(mask: u64, callback: TapCallback, user: *mut c_void) -> CFMachPortRef {
    // 优先在 kCGHIDEventTap（HID 驱动入口）拦截：在 WindowServer 移动屏幕光标之前即可吞掉远端控制期间的鼠标移动，
    // 彻底解决 macOS 15 Sequoia 后台进程或触控板下本地光标仍跟着动的问题；权限不足时自动回退到 kCGSessionEventTap。
    // SAFETY: user 由调用方保证在 run loop 运行期间有效；回调签名与文档一致。
    let hid_port = unsafe {
        CGEventTapCreate(
            HID_EVENT_TAP,
            HEAD_INSERT,
            TAP_OPTION_DEFAULT,
            mask,
            callback,
            user,
        )
    };
    if !hid_port.is_null() {
        return hid_port;
    }
    // SAFETY: user 由调用方保证在 run loop 运行期间有效；回调签名与文档一致。
    unsafe {
        CGEventTapCreate(
            SESSION_EVENT_TAP,
            HEAD_INSERT,
            TAP_OPTION_DEFAULT,
            mask,
            callback,
            user,
        )
    }
}

pub(crate) fn tap_enable(port: CFMachPortRef, enable: bool) {
    // SAFETY: port 为 tap_create 返回的有效端口。
    unsafe { CGEventTapEnable(port, enable) };
}

pub(crate) fn tap_is_enabled(port: CFMachPortRef) -> bool {
    // SAFETY: port 为 tap_create 返回的有效端口。
    unsafe { CGEventTapIsEnabled(port) }
}

/// 在当前线程上用 run loop 运行事件拦截，直到 [`run_loop_stop`]。返回前清理端口。
pub(crate) fn run_tap(
    port: CFMachPortRef,
    on_ready: impl FnOnce(CFRunLoopRef),
    on_before_release: impl FnOnce(),
) {
    // SAFETY: port 有效，默认分配器。
    let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0) };
    // SAFETY: 无参数。
    let rl = unsafe { CFRunLoopGetCurrent() };
    if !source.is_null() {
        // SAFETY: 读取系统常量。
        let mode = unsafe { kCFRunLoopCommonModes };
        // SAFETY: rl、source 有效，mode 为系统常量。
        unsafe { CFRunLoopAddSource(rl, source, mode) };
        tap_enable(port, true);
        on_ready(rl);
        // SAFETY: 在当前线程运行，直到被停止。
        unsafe { CFRunLoopRun() };
        // SAFETY: source 由 Create 返回，释放一次。
        unsafe { CFRelease(source) };
    } else {
        on_ready(std::ptr::null_mut());
    }
    on_before_release();
    // SAFETY: port 有效；先失效再释放。
    unsafe { CFMachPortInvalidate(port) };
    // SAFETY: port 由 Create 返回，释放一次。
    unsafe { CFRelease(port) };
}

pub(crate) fn run_loop_stop(rl: CFRunLoopRef) {
    if !rl.is_null() {
        // SAFETY: rl 为目标线程的 run loop，CFRunLoopStop 可跨线程调用。
        unsafe { CFRunLoopStop(rl) };
    }
}

pub(crate) fn accessibility_trusted() -> bool {
    // SAFETY: 只读查询。
    unsafe { AXIsProcessTrusted() != 0 }
}

pub(crate) fn screen_capture_allowed() -> bool {
    // SAFETY: 只读查询，不弹窗。
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// 主动触发 macOS 录屏权限登记与系统授权弹窗（用户点击按钮时调用）。
pub(crate) fn request_screen_capture_access() -> bool {
    // SAFETY: 公开 CoreGraphics API，将当前应用登记到「录屏与系统录音」列表并弹出系统授权框。
    unsafe { CGRequestScreenCaptureAccess() }
}

/// 首次缺少录屏权限时向系统发起一次权限登记与弹窗（每进程仅触发一次，避免后台采集循环刷屏）。
pub(crate) fn request_screen_capture_access_once() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static REQUESTED: AtomicBool = AtomicBool::new(false);
    if screen_capture_allowed() {
        return true;
    }
    if REQUESTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    request_screen_capture_access()
}

/// 主动触发 macOS「辅助功能」权限登记与系统授权弹窗（用户点击按钮时调用）。
pub(crate) fn request_accessibility_access() -> bool {
    // SAFETY: 读取 ApplicationServices 导出的常量指针。
    let key = unsafe { kAXTrustedCheckOptionPrompt };
    // SAFETY: 读取 CoreFoundation 导出的常量指针。
    let val = unsafe { kCFBooleanTrue };
    let keys = [key];
    let vals = [val];
    // SAFETY: 键值数组各 1 项且有效，使用系统标准字典回调表。
    let dict = unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        )
    };
    // SAFETY: dict 由 CFDictionaryCreate 返回（空时系统等价于无选项查询）。
    let trusted = unsafe { AXIsProcessTrustedWithOptions(dict) } != 0;
    if !dict.is_null() {
        // SAFETY: 释放本函数创建的字典引用。
        unsafe { CFRelease(dict) };
    }
    trusted
}

/// 主动触发 macOS「输入监控」权限登记与系统授权弹窗。
pub(crate) fn request_input_monitoring_access() -> bool {
    // SAFETY: 公开 CoreGraphics API，将当前应用登记到「输入监控」列表。
    unsafe { CGRequestListenEventAccess() }
}

pub(crate) fn input_monitoring_allowed() -> bool {
    // SAFETY: 只读查询，不弹窗。
    unsafe { CGPreflightListenEventAccess() }
}

/// 系统屏保/遮蔽最高层级（高于菜单栏、Dock、通知中心、控制中心、Spotlight 与原生全屏 Space）。
pub(crate) fn shielding_window_level() -> isize {
    // SAFETY: 无参数，CoreGraphics 公开只读查询。
    unsafe { CGShieldingWindowLevel() as isize }
}

/// 允许后台进程调用 `CGDisplayHideCursor` 隐藏物理硬件光标（解决 RustFlows 不在前台时系统忽略隐藏请求的问题）。
pub(crate) fn enable_background_cursor_control() {
    type CgsMainConnFn = unsafe extern "C" fn() -> i32;
    type CgsSetPropFn = unsafe extern "C" fn(i32, i32, CFStringRef, CFTypeRef) -> i32;
    const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8

    // SAFETY: RTLD_DEFAULT 为 macOS 动态链接器标准句柄，符号名以 NUL 结尾。
    let raw_conn = unsafe { dlsym(RTLD_DEFAULT, c"CGSMainConnectionID".as_ptr()) };
    // SAFETY: 同上。
    let raw_set = unsafe { dlsym(RTLD_DEFAULT, c"CGSSetConnectionProperty".as_ptr()) };
    if raw_conn.is_null() || raw_set.is_null() {
        return;
    }
    // SAFETY: 符号与 macOS CoreGraphics/SkyLight C ABI 签名一致。
    let main_conn: CgsMainConnFn = unsafe { std::mem::transmute(raw_conn) };
    // SAFETY: 同上。
    let set_prop: CgsSetPropFn = unsafe { std::mem::transmute(raw_set) };
    // SAFETY: 静态 NUL 结尾 UTF-8 字符串，下方配对 CFRelease。
    let key = unsafe {
        CFStringCreateWithCString(std::ptr::null(), c"SetsCursorInBackground".as_ptr(), UTF8)
    };
    if key.is_null() {
        return;
    }
    // SAFETY: 查询当前 WindowServer 主连接编号。
    let cid = unsafe { main_conn() };
    // SAFETY: 读取系统布尔常量。
    let yes = unsafe { kCFBooleanTrue };
    // SAFETY: 通知 WindowServer 允许本连接在后台隐藏/显示物理硬件光标。
    let _ = unsafe { set_prop(cid, cid, key, yes) };
    // SAFETY: 释放上面创建的 CFString。
    unsafe { CFRelease(key) };
}

type DisplayServicesGetFn = unsafe extern "C" fn(u32, *mut f32) -> i32;
type DisplayServicesSetFn = unsafe extern "C" fn(u32, f32) -> i32;

struct DisplayServicesApi {
    get: DisplayServicesGetFn,
    set: DisplayServicesSetFn,
}

fn display_services() -> Option<&'static DisplayServicesApi> {
    static API: OnceLock<Option<DisplayServicesApi>> = OnceLock::new();
    API.get_or_init(|| {
        const RTLD_LAZY: c_int = 0x1;
        // SAFETY: 动态加载系统内置 DisplayServices.framework（失败返回空指针，不强依赖链接）。
        let handle = unsafe {
            dlopen(
                c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices"
                    .as_ptr(),
                RTLD_LAZY,
            )
        };
        if handle.is_null() {
            return None;
        }
        // SAFETY: handle 为 dlopen 返回的有效句柄，符号名以 NUL 结尾。
        let raw_get = unsafe { dlsym(handle, c"DisplayServicesGetBrightness".as_ptr()) };
        // SAFETY: 同上。
        let raw_set = unsafe { dlsym(handle, c"DisplayServicesSetBrightness".as_ptr()) };
        if raw_get.is_null() || raw_set.is_null() {
            return None;
        }
        // SAFETY: 签名与 DisplayServices 导出函数一致。
        let get: DisplayServicesGetFn = unsafe { std::mem::transmute(raw_get) };
        // SAFETY: 同上。
        let set: DisplayServicesSetFn = unsafe { std::mem::transmute(raw_set) };
        Some(DisplayServicesApi { get, set })
    })
    .as_ref()
}

/// 读取内置/Apple 显示器物理背光亮度（`0.0..=1.0`）；不支持的显示器返回 `None`。
pub(crate) fn display_get_brightness(display: u32) -> Option<f32> {
    let api = display_services()?;
    let mut level = 0.0f32;
    // SAFETY: level 为有效可写 f32。
    let rc = unsafe { (api.get)(display, &mut level) };
    (rc == 0 && level.is_finite()).then_some(level.clamp(0.0, 1.0))
}

/// 设置内置/Apple 显示器物理背光亮度（`0.0..=1.0`，仅改变面板背光，不影响 `CGDisplayStream` 采集）。
pub(crate) fn display_set_brightness(display: u32, level: f32) -> bool {
    let Some(api) = display_services() else {
        return false;
    };
    let clamped = level.clamp(0.0, 1.0);
    // SAFETY: display 为活动显示器编号，clamped 在 [0.0, 1.0] 范围内。
    unsafe { (api.set)(display, clamped) == 0 }
}

/// 通过公开 CoreGraphics 硬件显示 LUT（256 级全零表）将全部活动物理显示器置黑
/// （WindowServer 帧缓冲保持正常，因此 `CGDisplayStream` 采集到的远端画面依然清晰明亮）；
/// 关闭或进程退出时恢复 ColorSync 校准。
pub(crate) fn set_displays_blackout(blackout: bool) -> bool {
    if !blackout {
        // SAFETY: 公开 CoreGraphics API，恢复所有显示器的原始 ColorSync 色彩曲线。
        unsafe { CGDisplayRestoreColorSyncSettings() };
        return true;
    }
    let displays = active_displays();
    if displays.is_empty() {
        return false;
    }
    let zeros = [0.0f32; 256];
    let mut any_ok = false;
    for (id, _, _) in displays {
        // SAFETY: zeros 为 256 元素有效只读数组，table_size = 256 与数组长度一致。
        let err = unsafe {
            CGSetDisplayTransferByTable(
                id,
                zeros.len() as u32,
                zeros.as_ptr(),
                zeros.as_ptr(),
                zeros.as_ptr(),
            )
        };
        if err == 0 {
            any_ok = true;
        }
    }
    any_ok
}
