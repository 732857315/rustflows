//! Android / Meta Quest 被控端桥接：`MediaProjection` 画面接收、`AccessibilityService` 触控/文本/滚轮注入与 APK 系统安装器调用。
//!
//! - 纯 Rust RGBA8→BGRA8 像素转换、坐标归一化、滚轮滑动规划与 HID→ASCII 映射在全平台编译，便于在桌面主机运行单元测试；
//! - JNI 导出与 Java 胶水调用仅在 `target_os = "android"` 下编译。

#[cfg(any(target_os = "android", test))]
use rf_platform_api::PlatformImeKey;
use rf_platform_api::ScreenFrame;

const MAX_FRAME_DIM: usize = 4096;
#[cfg(target_os = "android")]
const HID_ENTER: u16 = 0x28;
#[cfg(any(target_os = "android", test))]
const HID_ESCAPE: u16 = 0x29;
#[cfg(target_os = "android")]
const HID_BACKSPACE: u16 = 0x2A;
#[cfg(target_os = "android")]
const HID_CAPS_LOCK: u16 = 0x39;
#[cfg(target_os = "android")]
const HID_KP_ENTER: u16 = 0x58;
#[cfg(any(target_os = "android", test))]
const HID_APPLICATION: u16 = 0x65;
#[cfg(target_os = "android")]
const HID_LEFT_SHIFT: u16 = 0xE1;
#[cfg(any(target_os = "android", test))]
const HID_LEFT_GUI: u16 = 0xE3;
#[cfg(target_os = "android")]
const HID_RIGHT_SHIFT: u16 = 0xE5;
#[cfg(any(target_os = "android", test))]
const HID_RIGHT_GUI: u16 = 0xE7;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_BACK: i32 = 1;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_HOME: i32 = 2;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_RECENTS: i32 = 3;

/// 将 Android `ImageReader` 输出的 `RGBA_8888`（可能带行对齐填充 `row_stride`）
/// 转为紧凑 `BGRA8` 帧，并将 Alpha 通道强制设为 `0xFF`。
pub fn rgba_to_bgra(
    src: &[u8],
    width: usize,
    height: usize,
    row_stride: usize,
) -> Option<ScreenFrame> {
    if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
        return None;
    }
    let row_bytes = width.checked_mul(4)?;
    if row_stride < row_bytes {
        return None;
    }
    let required = (height - 1).checked_mul(row_stride)?.checked_add(row_bytes)?;
    if src.len() < required {
        return None;
    }
    let total = row_bytes.checked_mul(height)?;
    let mut out = vec![0u8; total];
    for y in 0..height {
        let s_row = &src[y * row_stride..y * row_stride + row_bytes];
        let d_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
        for (sp, dp) in s_row.chunks_exact(4).zip(d_row.chunks_exact_mut(4)) {
            dp[0] = sp[2];
            dp[1] = sp[1];
            dp[2] = sp[0];
            dp[3] = 0xFF;
        }
    }
    Some(ScreenFrame {
        width: width as u32,
        height: height as u32,
        stride: row_bytes,
        data: out,
    })
}

#[cfg(any(target_os = "android", test))]
fn normalized_to_pixel(coord: u16, span: u32) -> f32 {
    if span == 0 {
        return 0.0;
    }
    (f32::from(coord) / 65535.0) * (span.saturating_sub(1) as f32)
}

#[cfg(any(target_os = "android", test))]
fn hid_to_global_action(usage: u16) -> Option<i32> {
    match usage {
        HID_ESCAPE => Some(GLOBAL_ACTION_BACK),
        HID_LEFT_GUI | HID_RIGHT_GUI => Some(GLOBAL_ACTION_HOME),
        HID_APPLICATION => Some(GLOBAL_ACTION_RECENTS),
        _ => None,
    }
}

/// 将 USB HID 键码转换为可写入 Android / Quest 输入框的 ASCII 字符（支持 Shift 与 CapsLock）。
#[cfg(any(target_os = "android", test))]
pub(crate) fn hid_to_ascii(usage: u16, shift: bool, caps: bool) -> Option<char> {
    match usage {
        0x04..=0x1D => {
            let idx = (usage - 0x04) as u8;
            let base = if shift ^ caps { b'A' } else { b'a' };
            Some((base + idx) as char)
        }
        0x1E..=0x27 => {
            const NORMAL: &[u8; 10] = b"1234567890";
            const SHIFTED: &[u8; 10] = b"!@#$%^&*()";
            let i = (usage - 0x1E) as usize;
            Some((if shift { SHIFTED[i] } else { NORMAL[i] }) as char)
        }
        0x2C => Some(' '),
        0x2D => Some(if shift { '_' } else { '-' }),
        0x2E => Some(if shift { '+' } else { '=' }),
        0x2F => Some(if shift { '{' } else { '[' }),
        0x30 => Some(if shift { '}' } else { ']' }),
        0x31 | 0x32 => Some(if shift { '|' } else { '\\' }),
        0x33 => Some(if shift { ':' } else { ';' }),
        0x34 => Some(if shift { '"' } else { '\'' }),
        0x35 => Some(if shift { '~' } else { '`' }),
        0x36 => Some(if shift { '<' } else { ',' }),
        0x37 => Some(if shift { '>' } else { '.' }),
        0x38 => Some(if shift { '?' } else { '/' }),
        // 小键盘数字与运算符
        0x54 => Some('/'),
        0x55 => Some('*'),
        0x56 => Some('-'),
        0x57 => Some('+'),
        0x59..=0x62 => {
            let d = if usage == 0x62 {
                b'0'
            } else {
                b'1' + (usage - 0x59) as u8
            };
            Some(d as char)
        }
        0x63 => Some('.'),
        _ => None,
    }
}

/// 将桌面鼠标滚轮增量转换为 Android 触摸滑动起止点，并严格钳制在屏幕可视边界内。
#[cfg(any(target_os = "android", test))]
pub(crate) fn wheel_to_swipe_segment(
    cx: f32,
    cy: f32,
    dx: i32,
    dy: i32,
    width: u32,
    height: u32,
) -> Option<(f32, f32, f32, f32)> {
    if width < 16 || height < 16 || (dx == 0 && dy == 0) {
        return None;
    }
    let max_x = (width.saturating_sub(4)) as f32;
    let max_y = (height.saturating_sub(4)) as f32;
    let x1 = cx.clamp(4.0, max_x);
    let y1 = cy.clamp(4.0, max_y);
    let step_x = (dx as f32 * 3.0).clamp(-320.0, 320.0);
    let step_y = (dy as f32 * 3.0).clamp(-360.0, 360.0);
    let x2 = (x1 + step_x).clamp(4.0, max_x);
    let y2 = (y1 + step_y).clamp(4.0, max_y);
    let dist_sq = (x2 - x1) * (x2 - x1) + (y2 - y1) * (y2 - y1);
    if dist_sq < 16.0 {
        return None;
    }
    Some((x1, y1, x2, y2))
}

/// 将 `RustFlowsActivity` 软键盘回调的数字键码解码为 [`PlatformImeKey`]。
#[cfg(any(target_os = "android", test))]
pub(crate) fn decode_ime_key(code: i32) -> Option<PlatformImeKey> {
    match code {
        1 => Some(PlatformImeKey::Backspace),
        2 => Some(PlatformImeKey::Enter),
        3 => Some(PlatformImeKey::Tab),
        4 => Some(PlatformImeKey::Escape),
        5 => Some(PlatformImeKey::Delete),
        6 => Some(PlatformImeKey::Left),
        7 => Some(PlatformImeKey::Right),
        8 => Some(PlatformImeKey::Up),
        9 => Some(PlatformImeKey::Down),
        _ => None,
    }
}

#[cfg(target_os = "android")]
pub use native::{
    Java_dev_rustflows_RustFlowsActivity_nativeOnImeCommit,
    Java_dev_rustflows_RustFlowsActivity_nativeOnImeKey,
    Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame,
};
#[cfg(target_os = "android")]
pub(crate) use native::{
    AndroidGestureInjector, AndroidScreenStream, clipboard_gen, display_size, drain_ime_events,
    ensure_jni_linked, install_apk, is_accessibility_enabled, is_capturing, is_window_focused,
    open_accessibility_settings, request_screen_capture, set_ime_waker, set_soft_keyboard,
    stop_screen_capture,
};

#[cfg(target_os = "android")]
mod native {
    use std::collections::VecDeque;
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Instant;

    use rf_platform_api::{
        InputInjector, PlatformError, PlatformImeEvent, ScreenFrame, ScreenStream,
    };

    use super::{
        GLOBAL_ACTION_BACK, HID_BACKSPACE, HID_CAPS_LOCK, HID_ENTER, HID_KP_ENTER, HID_LEFT_SHIFT,
        HID_RIGHT_SHIFT, MAX_FRAME_DIM, decode_ime_key, hid_to_ascii, hid_to_global_action,
        normalized_to_pixel, rgba_to_bgra, wheel_to_swipe_segment,
    };
    use crate::jni::{EnvGuard, JValue};

    const ACTIVITY_CLASS: &str = "dev.rustflows.RustFlowsActivity";
    const CAPTURE_CLASS: &str = "dev.rustflows.RustFlowsCaptureService";
    const A11Y_CLASS: &str = "dev.rustflows.RustFlowsAccessibilityService";
    const TAP_SLOP_PX: f32 = 12.0;
    const MAX_IME_QUEUE: usize = 256;

    type ImeWaker = Arc<dyn Fn() + Send + Sync>;

    static LATEST_FRAME: Mutex<Option<ScreenFrame>> = Mutex::new(None);
    static LAST_FRAME_DIM: AtomicU64 = AtomicU64::new(0);
    static IME_QUEUE: Mutex<VecDeque<PlatformImeEvent>> = Mutex::new(VecDeque::new());
    static IME_WAKER: Mutex<Option<ImeWaker>> = Mutex::new(None);

    fn push_ime_event(event: PlatformImeEvent) {
        {
            let mut q = IME_QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
            if q.len() >= MAX_IME_QUEUE {
                q.pop_front();
            }
            q.push_back(event);
        }
        let waker = IME_WAKER
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(w) = waker {
            w();
        }
    }

    pub(crate) fn set_ime_waker(waker: ImeWaker) {
        *IME_WAKER.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker);
    }

    pub(crate) fn drain_ime_events() -> Vec<PlatformImeEvent> {
        let mut q = IME_QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
        q.drain(..).collect()
    }

    /// 由 `RustFlowsActivity.ImeBridgeView` 在 UI 线程回调，投递 UTF-8 字节流（完整支持英文、符号、中文拼音与 Emoji）。
    ///
    /// # Safety
    /// `env` 必须是当前线程有效的 `JNIEnv *`，`utf8` 必须是有效的 `jbyteArray` 引用或空指针。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnImeCommit(
        env: *mut c_void,
        _cls: *mut c_void,
        utf8: *mut c_void,
    ) {
        // SAFETY: ART 在调用本 JNI 导出函数时传入当前线程有效的 JNIEnv 指针。
        let Some(guard) = (unsafe { EnvGuard::from_raw(env) }) else {
            return;
        };
        let mut text = None;
        // SAFETY: utf8 为 JNI 传入的 byte[]（jbyteArray）局部引用或 null。
        unsafe {
            guard.with_byte_array(utf8, |bytes| {
                if !bytes.is_empty() {
                    text = Some(String::from_utf8_lossy(bytes).into_owned());
                }
            });
        }
        if let Some(s) = text {
            push_ime_event(PlatformImeEvent::Commit(s));
        }
    }

    /// 由 `RustFlowsActivity.ImeBridgeView` 在 UI 线程回调，投递软键盘编辑控制键（退格、回车、Tab、方向键等）。
    ///
    /// # Safety
    /// 由 ART 按标准 JNI 签名调用，不解引用任何指针参数。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnImeKey(
        _env: *mut c_void,
        _cls: *mut c_void,
        key_code: i32,
        count: i32,
    ) {
        let Some(key) = decode_ime_key(key_code) else {
            return;
        };
        let n = count.clamp(1, 64);
        for _ in 0..n {
            push_ime_event(PlatformImeEvent::Key(key));
        }
    }

    /// 由 `RustFlowsCaptureService` 的 `OnImageAvailableListener` 在采集线程直接调用。
    ///
    /// # Safety
    /// `env` 必须是当前线程有效的 `JNIEnv *`，`data` 必须是有效的 `jbyteArray` 引用或空指针。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame(
        env: *mut c_void,
        _cls: *mut c_void,
        data: *mut c_void,
        width: i32,
        height: i32,
        row_stride: i32,
    ) {
        let max = MAX_FRAME_DIM as i32;
        if !(1..=max).contains(&width) || !(1..=max).contains(&height) || row_stride < width * 4 {
            return;
        }
        // SAFETY: ART 在调用本 JNI 导出函数时传入当前线程有效的 JNIEnv 指针。
        let Some(guard) = (unsafe { EnvGuard::from_raw(env) }) else {
            return;
        };
        let mut converted = None;
        // SAFETY: data 为 JNI 传入的 byte[]（jbyteArray）局部引用或 null。
        unsafe {
            guard.with_byte_array(data, |bytes| {
                converted = rgba_to_bgra(bytes, width as usize, height as usize, row_stride as usize);
            });
        }
        if let Some(frame) = converted {
            let packed = (u64::from(frame.width) << 32) | u64::from(frame.height);
            LAST_FRAME_DIM.store(packed, Ordering::Relaxed);
            *LATEST_FRAME
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(frame);
        }
    }

    /// 阻止链接器裁掉 `nativeOnScreenFrame` 与 `nativeOnIme*` JNI 导出符号。
    pub(crate) fn ensure_jni_linked() {
        let _ = std::hint::black_box(
            Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame as *const () as usize,
        );
        let _ = std::hint::black_box(
            Java_dev_rustflows_RustFlowsActivity_nativeOnImeCommit as *const () as usize,
        );
        let _ = std::hint::black_box(
            Java_dev_rustflows_RustFlowsActivity_nativeOnImeKey as *const () as usize,
        );
    }

    pub(crate) fn is_window_focused() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"isWindowFocused", c"()Z", &[])
    }

    pub(crate) fn clipboard_gen() -> Option<u64> {
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, ACTIVITY_CLASS)?;
        let ret = env
            .static_method_id(cls, c"getClipboardGen", c"()I")
            .and_then(|mid| env.call_static_int(cls, mid, &[]))
            .map(|v| u64::from(v as u32));
        env.delete_local(cls);
        ret
    }

    pub(crate) fn set_soft_keyboard(visible: bool) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"setSoftKeyboard", c"(Z)V") {
            let _ = env.call_static_void(cls, mid, &[JValue::bool(visible)]);
        }
        env.delete_local(cls);
    }

    fn call_static_bool(class_name: &str, method: &CStr, sig: &CStr, args: &[JValue]) -> bool {
        let Some((env, act)) = EnvGuard::attach() else {
            return false;
        };
        let Some(cls) = env.load_app_class(act, class_name) else {
            return false;
        };
        let ok = env
            .static_method_id(cls, method, sig)
            .is_some_and(|mid| env.call_static_bool(cls, mid, args));
        env.delete_local(cls);
        ok
    }

    fn call_static_bool_str(class_name: &str, method: &CStr, text: &str) -> bool {
        let Some((env, act)) = EnvGuard::attach() else {
            return false;
        };
        let Some(cls) = env.load_app_class(act, class_name) else {
            return false;
        };
        let ok = if let Some(mid) = env.static_method_id(cls, method, c"(Ljava/lang/String;)Z")
            && let Some(js) = env.new_string(text)
        {
            let r = env.call_static_bool(cls, mid, &[JValue::obj(js)]);
            env.delete_local(js);
            r
        } else {
            false
        };
        env.delete_local(cls);
        ok
    }

    fn call_static_int_str(class_name: &str, method: &CStr, text: &str) -> Option<i32> {
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, class_name)?;
        let ret = if let Some(mid) = env.static_method_id(cls, method, c"(Ljava/lang/String;)I")
            && let Some(js) = env.new_string(text)
        {
            let r = env.call_static_int(cls, mid, &[JValue::obj(js)]);
            env.delete_local(js);
            r
        } else {
            None
        };
        env.delete_local(cls);
        ret
    }

    fn query_class_display_size(class_name: &str) -> Option<(u32, u32)> {
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, class_name)?;
        let w = env
            .static_method_id(cls, c"getDisplayWidth", c"()I")
            .and_then(|mid| env.call_static_int(cls, mid, &[]))
            .unwrap_or(0);
        let h = env
            .static_method_id(cls, c"getDisplayHeight", c"()I")
            .and_then(|mid| env.call_static_int(cls, mid, &[]))
            .unwrap_or(0);
        env.delete_local(cls);
        if w > 0 && h > 0 {
            Some((w as u32, h as u32))
        } else {
            None
        }
    }

    pub(crate) fn is_capturing() -> bool {
        call_static_bool(CAPTURE_CLASS, c"isCapturing", c"()Z", &[])
    }

    pub(crate) fn is_accessibility_enabled() -> bool {
        call_static_bool(A11Y_CLASS, c"isServiceEnabled", c"()Z", &[])
    }

    pub(crate) fn request_screen_capture() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"requestScreenCapture", c"()Z", &[])
    }

    pub(crate) fn stop_screen_capture() {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"stopScreenCapture", c"()V") {
            let _ = env.call_static_void(cls, mid, &[]);
        }
        env.delete_local(cls);
    }

    pub(crate) fn open_accessibility_settings() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"openAccessibilitySettings", c"()Z", &[])
    }

    /// 调用 `RustFlowsActivity.installApk(path)` 启动系统 APK 安装器。
    /// 返回码约定：`1` 已拉起安装器；`2` 已跳转「允许安装未知应用」系统设置；`0`/其他 失败。
    pub(crate) fn install_apk(path: &str) -> Result<(), PlatformError> {
        match call_static_int_str(ACTIVITY_CLASS, c"installApk", path) {
            Some(1) => Ok(()),
            Some(2) => Err(PlatformError::Failed(
                "请先在弹出的系统设置中允许 RustFlows 安装未知应用，然后返回再次点击「立即安装」"
                    .to_owned(),
            )),
            _ => Err(PlatformError::Failed(
                "无法拉起 Android 系统安装器，请改用「浏览器下载」手动安装".to_owned(),
            )),
        }
    }

    pub(crate) fn display_size() -> (u32, u32) {
        if let Some(size) = query_class_display_size(CAPTURE_CLASS) {
            return size;
        }
        if let Some(size) = query_class_display_size(ACTIVITY_CLASS) {
            return size;
        }
        let packed = LAST_FRAME_DIM.load(Ordering::Relaxed);
        let w = (packed >> 32) as u32;
        let h = (packed & 0xFFFF_FFFF) as u32;
        if w > 0 && h > 0 { (w, h) } else { (1280, 720) }
    }

    fn inject_tap(x: f32, y: f32) -> bool {
        call_static_bool(
            A11Y_CLASS,
            c"injectTap",
            c"(FF)Z",
            &[JValue::float(x), JValue::float(y)],
        )
    }

    fn inject_long_press(x: f32, y: f32, duration_ms: i32) -> bool {
        call_static_bool(
            A11Y_CLASS,
            c"injectLongPress",
            c"(FFI)Z",
            &[JValue::float(x), JValue::float(y), JValue::int(duration_ms)],
        )
    }

    fn inject_swipe(x1: f32, y1: f32, x2: f32, y2: f32, duration_ms: i32) -> bool {
        call_static_bool(
            A11Y_CLASS,
            c"injectSwipe",
            c"(FFFFI)Z",
            &[
                JValue::float(x1),
                JValue::float(y1),
                JValue::float(x2),
                JValue::float(y2),
                JValue::int(duration_ms),
            ],
        )
    }

    fn inject_global_action(action: i32) -> bool {
        call_static_bool(
            A11Y_CLASS,
            c"injectGlobalAction",
            c"(I)Z",
            &[JValue::int(action)],
        )
    }

    fn inject_text(text: &str) -> bool {
        call_static_bool_str(A11Y_CLASS, c"injectText", text)
    }

    fn inject_backspace() -> bool {
        call_static_bool(A11Y_CLASS, c"injectBackspace", c"()Z", &[])
    }

    fn inject_enter() -> bool {
        call_static_bool(A11Y_CLASS, c"injectEnter", c"()Z", &[])
    }

    #[derive(Debug, Default)]
    pub(crate) struct AndroidScreenStream;

    impl ScreenStream for AndroidScreenStream {
        fn latest(&mut self) -> Option<ScreenFrame> {
            LATEST_FRAME
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        }
    }

    #[derive(Debug, Default)]
    pub(crate) struct AndroidGestureInjector {
        cursor: (u16, u16),
        pressed_at: Option<((u16, u16), Instant)>,
        left_shift: bool,
        right_shift: bool,
        caps_lock: bool,
        last_err: Option<String>,
    }

    impl AndroidGestureInjector {
        fn record(&mut self, ok: bool) {
            if ok {
                self.last_err = None;
            } else if !is_accessibility_enabled() {
                self.last_err = Some(
                    "本机未开启 RustFlows 无障碍服务，请在「设置 → 常规」中开启远程触控权限"
                        .to_owned(),
                );
            }
        }
    }

    impl InputInjector for AndroidGestureInjector {
        fn pointer_absolute(&mut self, _display: u32, x: u16, y: u16) {
            self.cursor = (x, y);
        }

        fn pointer_relative(&mut self, dx: i32, dy: i32) {
            let (w, h) = display_size();
            let step_x = (f64::from(dx) * 65535.0 / f64::from(w.max(1))) as i32;
            let step_y = (f64::from(dy) * 65535.0 / f64::from(h.max(1))) as i32;
            self.cursor.0 = (i32::from(self.cursor.0) + step_x).clamp(0, 65535) as u16;
            self.cursor.1 = (i32::from(self.cursor.1) + step_y).clamp(0, 65535) as u16;
        }

        fn button(&mut self, button: u8, pressed: bool) {
            match button {
                1 => {
                    if pressed {
                        self.pressed_at = Some((self.cursor, Instant::now()));
                        return;
                    }
                    let Some((start, started_at)) = self.pressed_at.take() else {
                        return;
                    };
                    let (w, h) = display_size();
                    let x1 = normalized_to_pixel(start.0, w);
                    let y1 = normalized_to_pixel(start.1, h);
                    let x2 = normalized_to_pixel(self.cursor.0, w);
                    let y2 = normalized_to_pixel(self.cursor.1, h);
                    let dist_sq = (x2 - x1) * (x2 - x1) + (y2 - y1) * (y2 - y1);
                    let ok = if dist_sq > TAP_SLOP_PX * TAP_SLOP_PX {
                        let dur_ms = started_at.elapsed().as_millis().clamp(50, 2000) as i32;
                        inject_swipe(x1, y1, x2, y2, dur_ms)
                    } else {
                        inject_tap(x2, y2)
                    };
                    self.record(ok);
                }
                2 if !pressed => {
                    // 右键抬起映射为长按（弹出 Android / Quest 上下文菜单）。
                    let (w, h) = display_size();
                    let x = normalized_to_pixel(self.cursor.0, w);
                    let y = normalized_to_pixel(self.cursor.1, h);
                    let ok = inject_long_press(x, y, 550);
                    self.record(ok);
                }
                4 if !pressed => {
                    // 鼠标侧键后退映射为 Android 系统返回键。
                    let ok = inject_global_action(GLOBAL_ACTION_BACK);
                    self.record(ok);
                }
                _ => {}
            }
        }

        fn wheel(&mut self, dx: i32, dy: i32) {
            let (w, h) = display_size();
            let cx = normalized_to_pixel(self.cursor.0, w);
            let cy = normalized_to_pixel(self.cursor.1, h);
            if let Some((x1, y1, x2, y2)) = wheel_to_swipe_segment(cx, cy, dx, dy, w, h) {
                let ok = inject_swipe(x1, y1, x2, y2, 140);
                self.record(ok);
            }
        }

        fn key(&mut self, usage: u16, pressed: bool) {
            if usage == HID_LEFT_SHIFT {
                self.left_shift = pressed;
                return;
            }
            if usage == HID_RIGHT_SHIFT {
                self.right_shift = pressed;
                return;
            }
            if !pressed {
                return;
            }
            if usage == HID_CAPS_LOCK {
                self.caps_lock = !self.caps_lock;
                return;
            }
            if let Some(action) = hid_to_global_action(usage) {
                let ok = inject_global_action(action);
                self.record(ok);
                return;
            }
            if usage == HID_BACKSPACE {
                let ok = inject_backspace();
                self.record(ok);
                return;
            }
            if usage == HID_ENTER || usage == HID_KP_ENTER {
                let ok = inject_enter();
                self.record(ok);
                return;
            }
            let shift = self.left_shift || self.right_shift;
            if let Some(ch) = hid_to_ascii(usage, shift, self.caps_lock) {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                let ok = inject_text(s);
                self.record(ok);
            }
        }

        fn last_error(&self) -> Option<String> {
            self.last_err.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_to_bgra_swaps_channels_strips_padding_and_forces_alpha() {
        // 2x2 RGBA，row_stride = 12（含 4 字节填充），末行可不含尾部填充。
        let src = [
            10, 20, 30, 0, 40, 50, 60, 128, 0xAA, 0xBB, 0xCC, 0xDD, // row 0 + pad
            70, 80, 90, 1, 100, 110, 120, 255, // row 1（无尾部 pad）
        ];
        let frame = rgba_to_bgra(&src, 2, 2, 12);
        assert_eq!(
            frame,
            Some(ScreenFrame {
                width: 2,
                height: 2,
                stride: 8,
                data: vec![
                    30, 20, 10, 255, 60, 50, 40, 255, // row 0
                    90, 80, 70, 255, 120, 110, 100, 255, // row 1
                ],
            })
        );
    }

    #[test]
    fn rgba_to_bgra_rejects_invalid_inputs() {
        assert_eq!(rgba_to_bgra(&[0; 16], 0, 2, 8), None);
        assert_eq!(rgba_to_bgra(&[0; 16], 2, 0, 8), None);
        assert_eq!(rgba_to_bgra(&[0; 16], 4097, 1, 4097 * 4), None);
        assert_eq!(rgba_to_bgra(&[0; 16], 2, 2, 4), None);
        assert_eq!(rgba_to_bgra(&[0; 15], 2, 2, 8), None);
    }

    #[test]
    fn normalized_coords_and_hid_mapping() {
        assert_eq!(normalized_to_pixel(0, 1080), 0.0);
        assert_eq!(normalized_to_pixel(65535, 1080), 1079.0);
        assert_eq!(normalized_to_pixel(123, 0), 0.0);
        assert_eq!(hid_to_global_action(0x29), Some(1));
        assert_eq!(hid_to_global_action(0xE3), Some(2));
        assert_eq!(hid_to_global_action(0xE7), Some(2));
        assert_eq!(hid_to_global_action(0x65), Some(3));
        assert_eq!(hid_to_global_action(0x04), None);
    }

    #[test]
    fn hid_to_ascii_respects_shift_and_caps() {
        assert_eq!(hid_to_ascii(0x04, false, false), Some('a'));
        assert_eq!(hid_to_ascii(0x04, true, false), Some('A'));
        assert_eq!(hid_to_ascii(0x04, false, true), Some('A'));
        assert_eq!(hid_to_ascii(0x04, true, true), Some('a'));
        assert_eq!(hid_to_ascii(0x1E, false, false), Some('1'));
        assert_eq!(hid_to_ascii(0x1E, true, false), Some('!'));
        assert_eq!(hid_to_ascii(0x2C, false, false), Some(' '));
        assert_eq!(hid_to_ascii(0x37, false, false), Some('.'));
        assert_eq!(hid_to_ascii(0x37, true, false), Some('>'));
        assert_eq!(hid_to_ascii(0x62, false, false), Some('0'));
        assert_eq!(hid_to_ascii(0x29, false, false), None);
    }

    #[test]
    fn wheel_to_swipe_segment_clamps_within_display() {
        let seg = wheel_to_swipe_segment(500.0, 400.0, 0, -40, 1080, 1920).unwrap();
        assert_eq!(seg, (500.0, 400.0, 500.0, 280.0));
        // 靠近边缘时不会越界
        let top = wheel_to_swipe_segment(10.0, 10.0, 0, -200, 1080, 1920);
        assert_eq!(top, Some((10.0, 10.0, 10.0, 4.0)));
        assert_eq!(wheel_to_swipe_segment(500.0, 400.0, 0, 0, 1080, 1920), None);
    }

    #[test]
    fn decode_ime_key_covers_editing_and_navigation_keys() {
        assert_eq!(decode_ime_key(1), Some(PlatformImeKey::Backspace));
        assert_eq!(decode_ime_key(2), Some(PlatformImeKey::Enter));
        assert_eq!(decode_ime_key(3), Some(PlatformImeKey::Tab));
        assert_eq!(decode_ime_key(4), Some(PlatformImeKey::Escape));
        assert_eq!(decode_ime_key(5), Some(PlatformImeKey::Delete));
        assert_eq!(decode_ime_key(6), Some(PlatformImeKey::Left));
        assert_eq!(decode_ime_key(7), Some(PlatformImeKey::Right));
        assert_eq!(decode_ime_key(8), Some(PlatformImeKey::Up));
        assert_eq!(decode_ime_key(9), Some(PlatformImeKey::Down));
        assert_eq!(decode_ime_key(0), None);
        assert_eq!(decode_ime_key(99), None);
    }
}
