//! Linux X11 动态加载后端（libX11 / libXtst / libXrandr）。
//!
//! 通过 `dlopen` 在运行时按需加载，不静态链接 X11 开发库：
//! - 无图形环境（`$DISPLAY` 为空或未安装 X11）时优雅回退为 `Unsupported`，绝不因缺 `.so` 崩溃；
//! - 跨平台交叉编译（如 macOS → linux-gnu）不需要 X11 sysroot 头文件；
//! - 静态 musl 构建（`linux-headless`）不编译本模块。

use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::{
    CaptureHandler, CaptureVerdict, CapturedInput, DisplayDesc, InputCapture, InputInjector,
    PlatformError, ScreenFrame, ScreenRect, ScreenStream,
};

use crate::convert::{button_from_x11, button_to_x11, denormalize_on_display, pack_bgra, wheel_clicks};
use crate::keymap::{hid_to_x11, x11_to_hid};

type Display = c_void;
type Window = c_ulong;
type Atom = c_ulong;
type Time = c_ulong;

const RTLD_LAZY: c_int = 1;
const Z_PIXMAP: c_int = 2;
const ALL_PLANES: c_ulong = !0;
const GRAB_MODE_ASYNC: c_int = 1;
const CURRENT_TIME: Time = 0;

const KEY_PRESS: c_int = 2;
const KEY_RELEASE: c_int = 3;
const BUTTON_PRESS: c_int = 4;
const BUTTON_RELEASE: c_int = 5;
const MOTION_NOTIFY: c_int = 6;

const POINTER_EVENT_MASK: c_uint = (1 << 2) | (1 << 3) | (1 << 6); // ButtonPress|ButtonRelease|PointerMotion

#[repr(C)]
struct XImage {
    width: c_int,
    height: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut c_char,
    byte_order: c_int,
    bitmap_unit: c_int,
    bitmap_bit_order: c_int,
    bitmap_pad: c_int,
    depth: c_int,
    bytes_per_line: c_int,
    bits_per_pixel: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
}

#[repr(C)]
struct XRRMonitorInfo {
    name: Atom,
    primary: c_int,
    automatic: c_int,
    noutput: c_int,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    mwidth: c_int,
    mheight: c_int,
    outputs: *mut c_ulong,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XKeyEvent {
    r#type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: Time,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    keycode: c_uint,
    same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XButtonEvent {
    r#type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: Time,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    button: c_uint,
    same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XMotionEvent {
    r#type: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: Time,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    is_hint: c_char,
    same_screen: c_int,
}

#[repr(C)]
union XEvent {
    r#type: c_int,
    xkey: XKeyEvent,
    xbutton: XButtonEvent,
    xmotion: XMotionEvent,
    pad: [c_long; 24],
}

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

struct X11Api {
    init_threads: unsafe extern "C" fn() -> c_int,
    open_display: unsafe extern "C" fn(*const c_char) -> *mut Display,
    close_display: unsafe extern "C" fn(*mut Display) -> c_int,
    default_screen: unsafe extern "C" fn(*mut Display) -> c_int,
    root_window: unsafe extern "C" fn(*mut Display, c_int) -> Window,
    display_width: unsafe extern "C" fn(*mut Display, c_int) -> c_int,
    display_height: unsafe extern "C" fn(*mut Display, c_int) -> c_int,
    flush: unsafe extern "C" fn(*mut Display) -> c_int,
    get_image: unsafe extern "C" fn(
        *mut Display,
        Window,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_ulong,
        c_int,
    ) -> *mut XImage,
    destroy_image: unsafe extern "C" fn(*mut XImage) -> c_int,
    warp_pointer:
        unsafe extern "C" fn(*mut Display, Window, Window, c_int, c_int, c_uint, c_uint, c_int, c_int) -> c_int,
    query_pointer: unsafe extern "C" fn(
        *mut Display,
        Window,
        *mut Window,
        *mut Window,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_int,
        *mut c_uint,
    ) -> c_int,
    grab_pointer: unsafe extern "C" fn(
        *mut Display,
        Window,
        c_int,
        c_uint,
        c_int,
        c_int,
        Window,
        c_ulong,
        Time,
    ) -> c_int,
    ungrab_pointer: unsafe extern "C" fn(*mut Display, Time) -> c_int,
    grab_keyboard:
        unsafe extern "C" fn(*mut Display, Window, c_int, c_int, c_int, Time) -> c_int,
    ungrab_keyboard: unsafe extern "C" fn(*mut Display, Time) -> c_int,
    pending: unsafe extern "C" fn(*mut Display) -> c_int,
    next_event: unsafe extern "C" fn(*mut Display, *mut XEvent) -> c_int,
    // 可选扩展：libXrandr
    rr_get_monitors:
        Option<unsafe extern "C" fn(*mut Display, Window, c_int, *mut c_int) -> *mut XRRMonitorInfo>,
    rr_free_monitors: Option<unsafe extern "C" fn(*mut XRRMonitorInfo)>,
    // 可选扩展：libXtst
    xtest_key: Option<unsafe extern "C" fn(*mut Display, c_uint, c_int, c_ulong) -> c_int>,
    xtest_button: Option<unsafe extern "C" fn(*mut Display, c_uint, c_int, c_ulong) -> c_int>,
    xtest_motion: Option<unsafe extern "C" fn(*mut Display, c_int, c_int, c_int, c_ulong) -> c_int>,
    xtest_rel_motion: Option<unsafe extern "C" fn(*mut Display, c_int, c_int, c_ulong) -> c_int>,
}

// SAFETY: X11Api 只保存只读的函数指针表。
unsafe impl Send for X11Api {}
// SAFETY: X11Api 只保存只读的函数指针表。
unsafe impl Sync for X11Api {}

/// 从动态库句柄读取符号并转为对应函数指针。
unsafe fn load_sym<F: Copy>(lib: *mut c_void, name: &CStr) -> Option<F> {
    if lib.is_null() {
        return None;
    }
    // SAFETY: lib 为有效 dlopen 句柄，name 以 NUL 结尾。
    let p = unsafe { dlsym(lib, name.as_ptr()) };
    if p.is_null() {
        return None;
    }
    // SAFETY: 调用方保证 F 为与符号签名一致的 extern "C" 函数指针类型。
    Some(unsafe { std::mem::transmute_copy(&p) })
}

fn load_lib(names: &[&CStr]) -> *mut c_void {
    for name in names {
        // SAFETY: name 为静态以 NUL 结尾的动态库名称。
        let h = unsafe { dlopen(name.as_ptr(), RTLD_LAZY) };
        if !h.is_null() {
            return h;
        }
    }
    ptr::null_mut()
}

fn api() -> Option<&'static X11Api> {
    static API: OnceLock<Option<X11Api>> = OnceLock::new();
    API.get_or_init(|| {
        let x11 = load_lib(&[c"libX11.so.6", c"libX11.so"]);
        if x11.is_null() {
            return None;
        }
        let xrandr = load_lib(&[c"libXrandr.so.2", c"libXrandr.so"]);
        let xtst = load_lib(&[c"libXtst.so.6", c"libXtst.so"]);

        macro_rules! sym {
            ($lib:expr, $name:expr) => {{
                // SAFETY: 符号名与对应字段声明的标准 X11 / XRandR / XTest C ABI 签名一致。
                unsafe { load_sym($lib, $name) }
            }};
        }

        let loaded = X11Api {
            init_threads: sym!(x11, c"XInitThreads")?,
            open_display: sym!(x11, c"XOpenDisplay")?,
            close_display: sym!(x11, c"XCloseDisplay")?,
            default_screen: sym!(x11, c"XDefaultScreen")?,
            root_window: sym!(x11, c"XRootWindow")?,
            display_width: sym!(x11, c"XDisplayWidth")?,
            display_height: sym!(x11, c"XDisplayHeight")?,
            flush: sym!(x11, c"XFlush")?,
            get_image: sym!(x11, c"XGetImage")?,
            destroy_image: sym!(x11, c"XDestroyImage")?,
            warp_pointer: sym!(x11, c"XWarpPointer")?,
            query_pointer: sym!(x11, c"XQueryPointer")?,
            grab_pointer: sym!(x11, c"XGrabPointer")?,
            ungrab_pointer: sym!(x11, c"XUngrabPointer")?,
            grab_keyboard: sym!(x11, c"XGrabKeyboard")?,
            ungrab_keyboard: sym!(x11, c"XUngrabKeyboard")?,
            pending: sym!(x11, c"XPending")?,
            next_event: sym!(x11, c"XNextEvent")?,
            rr_get_monitors: sym!(xrandr, c"XRRGetMonitors"),
            rr_free_monitors: sym!(xrandr, c"XRRFreeMonitors"),
            xtest_key: sym!(xtst, c"XTestFakeKeyEvent"),
            xtest_button: sym!(xtst, c"XTestFakeButtonEvent"),
            xtest_motion: sym!(xtst, c"XTestFakeMotionEvent"),
            xtest_rel_motion: sym!(xtst, c"XTestFakeRelativeMotionEvent"),
        };
        // SAFETY: 进程首次使用 Xlib 前启用线程安全支持。
        unsafe { (loaded.init_threads)() };
        Some(loaded)
    })
    .as_ref()
}

struct XConn {
    api: &'static X11Api,
    dpy: *mut Display,
    screen: c_int,
    root: Window,
}

// SAFETY: 每个 XConn 独占一条独立的 XOpenDisplay 连接。
unsafe impl Send for XConn {}

impl XConn {
    fn open() -> Result<Self, PlatformError> {
        if std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
            return Err(PlatformError::Unsupported);
        }
        let api = api().ok_or(PlatformError::Unsupported)?;
        // SAFETY: 传入 NULL 打开环境变量 $DISPLAY 指定的默认 X11 显示。
        let dpy = unsafe { (api.open_display)(ptr::null()) };
        if dpy.is_null() {
            return Err(PlatformError::Failed("无法连接 X11 显示服务器".to_owned()));
        }
        // SAFETY: dpy 非空且有效。
        let screen = unsafe { (api.default_screen)(dpy) };
        // SAFETY: dpy 与 screen 有效。
        let root = unsafe { (api.root_window)(dpy, screen) };
        Ok(Self {
            api,
            dpy,
            screen,
            root,
        })
    }

    fn flush(&self) {
        // SAFETY: dpy 有效。
        unsafe { (self.api.flush)(self.dpy) };
    }
}

impl Drop for XConn {
    fn drop(&mut self) {
        // SAFETY: dpy 由 XOpenDisplay 取得且尚未关闭。
        unsafe { (self.api.close_display)(self.dpy) };
    }
}

/// 当前环境是否具备可用的 X11 桌面连接与 XTest 扩展。
pub(crate) fn available() -> (bool, bool) {
    let Ok(conn) = XConn::open() else {
        return (false, false);
    };
    let has_xtest = conn.api.xtest_key.is_some()
        && conn.api.xtest_button.is_some()
        && conn.api.xtest_motion.is_some();
    (true, has_xtest)
}

/// 枚举活动显示器（优先 XRandR 1.5 多屏，回退到默认根屏幕）。
pub(crate) fn displays() -> Vec<DisplayDesc> {
    let Ok(conn) = XConn::open() else {
        return Vec::new();
    };
    if let (Some(get), Some(free)) = (conn.api.rr_get_monitors, conn.api.rr_free_monitors) {
        let mut count: c_int = 0;
        // SAFETY: dpy、root 与 count 输出指针有效。
        let ptr = unsafe { get(conn.dpy, conn.root, 1, &raw mut count) };
        if !ptr.is_null() && count > 0 {
            let mut out = Vec::with_capacity(count as usize);
            // SAFETY: XRRGetMonitors 返回 count 个连续 XRRMonitorInfo。
            let slice = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
            for (i, m) in slice.iter().enumerate() {
                if m.width > 0 && m.height > 0 {
                    out.push(DisplayDesc {
                        id: (i as u32) + 1,
                        rect: ScreenRect {
                            x: f64::from(m.x),
                            y: f64::from(m.y),
                            width: f64::from(m.width),
                            height: f64::from(m.height),
                        },
                        primary: m.primary != 0,
                    });
                }
            }
            // SAFETY: 释放上面由 XRRGetMonitors 分配的数组。
            unsafe { free(ptr) };
            if !out.is_empty() {
                if !out.iter().any(|d| d.primary) {
                    out[0].primary = true;
                }
                return out;
            }
        }
    }
    // SAFETY: dpy 与 screen 有效。
    let w = unsafe { (conn.api.display_width)(conn.dpy, conn.screen) };
    // SAFETY: dpy 与 screen 有效。
    let h = unsafe { (conn.api.display_height)(conn.dpy, conn.screen) };
    if w <= 0 || h <= 0 {
        return Vec::new();
    }
    vec![DisplayDesc {
        id: 1,
        rect: ScreenRect {
            x: 0.0,
            y: 0.0,
            width: f64::from(w),
            height: f64::from(h),
        },
        primary: true,
    }]
}

/// 移动本机光标到根窗口坐标。
pub(crate) fn warp(x: f64, y: f64) -> Result<(), PlatformError> {
    let conn = XConn::open()?;
    // SAFETY: 目标窗口为根窗口，坐标由调用方提供。
    unsafe {
        (conn.api.warp_pointer)(
            conn.dpy,
            0,
            conn.root,
            0,
            0,
            0,
            0,
            x.round() as c_int,
            y.round() as c_int,
        )
    };
    conn.flush();
    Ok(())
}

/// XTest 输入注入器。
pub(crate) struct X11Injector {
    conn: XConn,
    held_keys: Vec<u8>,
    held_buttons: Vec<u32>,
}

impl X11Injector {
    pub(crate) fn open() -> Result<Self, PlatformError> {
        let conn = XConn::open()?;
        if conn.api.xtest_key.is_none()
            || conn.api.xtest_button.is_none()
            || conn.api.xtest_motion.is_none()
        {
            return Err(PlatformError::Failed("系统未安装 libXtst，无法注入键鼠".to_owned()));
        }
        Ok(Self {
            conn,
            held_keys: Vec::new(),
            held_buttons: Vec::new(),
        })
    }

    fn fake_key(&self, code: u8, pressed: bool) {
        if let Some(f) = self.conn.api.xtest_key {
            // SAFETY: dpy 有效，code 为有效 X11 keycode。
            unsafe { f(self.conn.dpy, u32::from(code), c_int::from(pressed), 0) };
            self.conn.flush();
        }
    }

    fn fake_button(&self, btn: u32, pressed: bool) {
        if let Some(f) = self.conn.api.xtest_button {
            // SAFETY: dpy 有效，btn 为 X11 按钮号。
            unsafe { f(self.conn.dpy, btn, c_int::from(pressed), 0) };
            self.conn.flush();
        }
    }
}

impl InputInjector for X11Injector {
    fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
        let list = displays();
        let Some((px, py)) = denormalize_on_display(&list, display, x, y) else {
            return;
        };
        if let Some(f) = self.conn.api.xtest_motion {
            // SAFETY: dpy 与 screen 有效。
            unsafe { f(self.conn.dpy, self.conn.screen, px, py, 0) };
            self.conn.flush();
        }
    }

    fn pointer_relative(&mut self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        if let Some(f) = self.conn.api.xtest_rel_motion {
            // SAFETY: dpy 有效。
            unsafe { f(self.conn.dpy, dx, dy, 0) };
            self.conn.flush();
        }
    }

    fn button(&mut self, button: u8, pressed: bool) {
        let Some(btn) = button_to_x11(button) else {
            return;
        };
        if pressed {
            if !self.held_buttons.contains(&btn) {
                self.held_buttons.push(btn);
            }
        } else {
            self.held_buttons.retain(|b| *b != btn);
        }
        self.fake_button(btn, pressed);
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        for (btn, count) in [
            wheel_clicks(dy, 4, 5),
            wheel_clicks(dx, 7, 6),
        ]
        .into_iter()
        .flatten()
        {
            for _ in 0..count {
                self.fake_button(btn, true);
                self.fake_button(btn, false);
            }
        }
    }

    fn key(&mut self, usage: u16, pressed: bool) {
        let Some(code) = hid_to_x11(usage) else {
            return;
        };
        if pressed {
            if !self.held_keys.contains(&code) {
                self.held_keys.push(code);
            }
        } else {
            self.held_keys.retain(|c| *c != code);
        }
        self.fake_key(code, pressed);
    }
}

impl Drop for X11Injector {
    fn drop(&mut self) {
        for btn in std::mem::take(&mut self.held_buttons) {
            self.fake_button(btn, false);
        }
        for code in std::mem::take(&mut self.held_keys) {
            self.fake_key(code, false);
        }
    }
}

/// X11 屏幕采集流（约 30 fps，静止帧去重）。
pub(crate) struct X11ScreenStream {
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<ScreenFrame>>>,
    thread: Option<JoinHandle<()>>,
}

impl X11ScreenStream {
    pub(crate) fn start(display_id: u32, max_width: u32) -> Result<Self, PlatformError> {
        let conn = XConn::open()?;
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let s_flag = stop.clone();
        let slot = latest.clone();
        let thread = thread::Builder::new()
            .name("rf-x11-capture".to_owned())
            .spawn(move || capture_loop(conn, display_id, max_width, s_flag, slot))
            .map_err(|e| PlatformError::Failed(e.to_string()))?;
        Ok(Self {
            stop,
            latest,
            thread: Some(thread),
        })
    }
}

impl ScreenStream for X11ScreenStream {
    fn latest(&mut self) -> Option<ScreenFrame> {
        self.latest.lock().ok()?.take()
    }
}

impl Drop for X11ScreenStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn capture_loop(
    conn: XConn,
    display_id: u32,
    max_width: u32,
    stop: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<ScreenFrame>>>,
) {
    let interval = Duration::from_millis(33);
    let mut prev: Vec<u8> = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        let list = displays();
        let target = list
            .iter()
            .find(|d| d.id == display_id)
            .or_else(|| list.iter().find(|d| d.primary))
            .or_else(|| list.first())
            .copied();
        if let Some(d) = target {
            let x = d.rect.x.round() as c_int;
            let y = d.rect.y.round() as c_int;
            let w = (d.rect.width.round() as u32).max(1);
            let h = (d.rect.height.round() as u32).max(1);
            // SAFETY: dpy 与 root 有效，抓取指定显示器矩形的 ZPixmap 图像。
            let img = unsafe {
                (conn.api.get_image)(
                    conn.dpy,
                    conn.root,
                    x,
                    y,
                    w,
                    h,
                    ALL_PLANES,
                    Z_PIXMAP,
                )
            };
            if !img.is_null() {
                // SAFETY: img 非空，由 XGetImage 返回。
                let meta = unsafe { &*img };
                if meta.bits_per_pixel == 32
                    && meta.bytes_per_line > 0
                    && meta.width > 0
                    && meta.height > 0
                    && !meta.data.is_null()
                {
                    let stride = meta.bytes_per_line as usize;
                    let len = stride * meta.height as usize;
                    // SAFETY: XImage.data 至少包含 bytes_per_line * height 字节。
                    let bytes = unsafe { std::slice::from_raw_parts(meta.data.cast::<u8>(), len) };
                    if let Some(frame) = pack_bgra(
                        bytes,
                        meta.width as u32,
                        meta.height as u32,
                        stride,
                        max_width,
                    ) && frame.data != prev
                    {
                        prev = frame.data.clone();
                        if let Ok(mut guard) = slot.lock() {
                            *guard = Some(frame);
                        }
                    }
                }
                // SAFETY: 释放由 XGetImage 分配的 XImage。
                unsafe { (conn.api.destroy_image)(img) };
            }
        }
        let elapsed = started.elapsed();
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }
}

/// X11 全局键鼠捕获：
/// - 处于本机时轮询根窗口指针位置，驱动软件 KVM 的越边判定；
/// - 切换到远端（`CaptureVerdict::Swallow`）时抓取根窗口指针与键盘，把位移和按键转发给远端，
///   并在返回 `CaptureVerdict::Pass` 或丢弃时立即解除抓取。
pub(crate) struct X11InputCapture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl InputCapture for X11InputCapture {}

impl X11InputCapture {
    pub(crate) fn start(handler: CaptureHandler) -> Result<Self, PlatformError> {
        let conn = XConn::open()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name("rf-x11-input".to_owned())
            .spawn(move || input_loop(conn, handler, flag))
            .map_err(|e| PlatformError::Failed(e.to_string()))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for X11InputCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn query_pointer_pos(conn: &XConn) -> Option<(i32, i32)> {
    let mut root_ret: Window = 0;
    let mut child_ret: Window = 0;
    let mut root_x: c_int = 0;
    let mut root_y: c_int = 0;
    let mut win_x: c_int = 0;
    let mut win_y: c_int = 0;
    let mut mask: c_uint = 0;
    // SAFETY: 所有输出指针有效，dpy 与 root 有效。
    let ok = unsafe {
        (conn.api.query_pointer)(
            conn.dpy,
            conn.root,
            &raw mut root_ret,
            &raw mut child_ret,
            &raw mut root_x,
            &raw mut root_y,
            &raw mut win_x,
            &raw mut win_y,
            &raw mut mask,
        )
    };
    (ok != 0).then_some((root_x, root_y))
}

fn set_grab(conn: &XConn, grab: bool) {
    if grab {
        // SAFETY: 在根窗口抓取指针事件以拦截并转发到远端。
        unsafe {
            (conn.api.grab_pointer)(
                conn.dpy,
                conn.root,
                0,
                POINTER_EVENT_MASK,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                conn.root,
                0,
                CURRENT_TIME,
            )
        };
        // SAFETY: 在根窗口抓取键盘事件以拦截并转发到远端。
        unsafe {
            (conn.api.grab_keyboard)(
                conn.dpy,
                conn.root,
                0,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                CURRENT_TIME,
            )
        };
    } else {
        // SAFETY: 释放指针抓取。
        unsafe { (conn.api.ungrab_pointer)(conn.dpy, CURRENT_TIME) };
        // SAFETY: 释放键盘抓取。
        unsafe { (conn.api.ungrab_keyboard)(conn.dpy, CURRENT_TIME) };
    }
    conn.flush();
}

fn input_loop(conn: XConn, mut handler: CaptureHandler, stop: Arc<AtomicBool>) {
    let mut grabbed = false;
    let mut last = query_pointer_pos(&conn).unwrap_or((0, 0));
    let mut anchor = last;

    while !stop.load(Ordering::SeqCst) {
        if grabbed {
            // SAFETY: 检查 X11 队列是否有挂起事件。
            while unsafe { (conn.api.pending)(conn.dpy) } > 0 {
                let mut ev = XEvent { pad: [0; 24] };
                // SAFETY: ev 指向有效的 XEvent 缓冲区。
                unsafe { (conn.api.next_event)(conn.dpy, &raw mut ev) };
                // SAFETY: XEvent 联合体首字段始终为事件类型。
                let ev_type = unsafe { ev.r#type };
                let verdict = match ev_type {
                    MOTION_NOTIFY => {
                        // SAFETY: 事件类型为 MotionNotify。
                        let m = unsafe { ev.xmotion };
                        let dx = m.x_root - anchor.0;
                        let dy = m.y_root - anchor.1;
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        // 把指针复位到锚点以持续获得相对位移。
                        // SAFETY: 复位到根窗口锚点坐标。
                        unsafe {
                            (conn.api.warp_pointer)(
                                conn.dpy, 0, conn.root, 0, 0, 0, 0, anchor.0, anchor.1,
                            )
                        };
                        conn.flush();
                        handler(CapturedInput::PointerMove {
                            x: f64::from(m.x_root),
                            y: f64::from(m.y_root),
                            dx,
                            dy,
                        })
                    }
                    BUTTON_PRESS | BUTTON_RELEASE => {
                        // SAFETY: 事件类型为 ButtonPress/ButtonRelease。
                        let b = unsafe { ev.xbutton };
                        let pressed = ev_type == BUTTON_PRESS;
                        match b.button {
                            4 if pressed => handler(CapturedInput::Wheel { dx: 0, dy: 24 }),
                            5 if pressed => handler(CapturedInput::Wheel { dx: 0, dy: -24 }),
                            6 if pressed => handler(CapturedInput::Wheel { dx: -24, dy: 0 }),
                            7 if pressed => handler(CapturedInput::Wheel { dx: 24, dy: 0 }),
                            other => match button_from_x11(other) {
                                Some(btn) => handler(CapturedInput::Button {
                                    button: btn,
                                    pressed,
                                }),
                                None => CaptureVerdict::Swallow,
                            },
                        }
                    }
                    KEY_PRESS | KEY_RELEASE => {
                        // SAFETY: 事件类型为 KeyPress/KeyRelease。
                        let k = unsafe { ev.xkey };
                        let pressed = ev_type == KEY_PRESS;
                        match u8::try_from(k.keycode).ok().and_then(x11_to_hid) {
                            Some(usage) => handler(CapturedInput::Key { usage, pressed }),
                            None => CaptureVerdict::Swallow,
                        }
                    }
                    _ => CaptureVerdict::Swallow,
                };
                if verdict == CaptureVerdict::Pass {
                    grabbed = false;
                    set_grab(&conn, false);
                    last = query_pointer_pos(&conn).unwrap_or(anchor);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(4));
        } else {
            if let Some(pos) = query_pointer_pos(&conn)
                && pos != last
            {
                let dx = pos.0 - last.0;
                let dy = pos.1 - last.1;
                last = pos;
                let verdict = handler(CapturedInput::PointerMove {
                    x: f64::from(pos.0),
                    y: f64::from(pos.1),
                    dx,
                    dy,
                });
                if verdict == CaptureVerdict::Swallow {
                    grabbed = true;
                    anchor = pos;
                    set_grab(&conn, true);
                }
            }
            thread::sleep(Duration::from_millis(8));
        }
    }

    if grabbed {
        set_grab(&conn, false);
    }
}
