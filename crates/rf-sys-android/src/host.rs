//! Android / Meta Quest 被控端桥接：`MediaProjection` 画面接收、`AccessibilityService` 触控/文本/滚轮注入与 APK 系统安装器调用。
//!
//! - 纯 Rust RGBA8→BGRA8 像素转换、坐标归一化、滚轮滑动规划与 HID→ASCII 映射在全平台编译，便于在桌面主机运行单元测试；
//! - JNI 导出与 Java 胶水调用仅在 `target_os = "android"` 下编译。

#[cfg(any(target_os = "android", test))]
use rf_platform_api::{PlatformImeKey, PlatformShortcut, SpatialPanelPropKind};
use rf_platform_api::ScreenFrame;

const MAX_FRAME_DIM: usize = 4096;
#[cfg(target_os = "android")]
const HID_ENTER: u16 = 0x28;
#[cfg(any(target_os = "android", test))]
const HID_ESCAPE: u16 = 0x29;
#[cfg(target_os = "android")]
const HID_BACKSPACE: u16 = 0x2A;
#[cfg(target_os = "android")]
const HID_TAB: u16 = 0x2B;
#[cfg(target_os = "android")]
const HID_CAPS_LOCK: u16 = 0x39;
#[cfg(target_os = "android")]
const HID_HOME: u16 = 0x4A;
#[cfg(target_os = "android")]
const HID_DELETE: u16 = 0x4C;
#[cfg(target_os = "android")]
const HID_END: u16 = 0x4D;
#[cfg(target_os = "android")]
const HID_RIGHT: u16 = 0x4F;
#[cfg(target_os = "android")]
const HID_LEFT: u16 = 0x50;
#[cfg(target_os = "android")]
const HID_KP_ENTER: u16 = 0x58;
#[cfg(any(target_os = "android", test))]
const HID_PRINT_SCREEN: u16 = 0x46;
#[cfg(any(target_os = "android", test))]
const HID_APPLICATION: u16 = 0x65;
#[cfg(any(target_os = "android", test))]
const HID_F13: u16 = 0x68;
#[cfg(any(target_os = "android", test))]
const HID_F14: u16 = 0x69;
#[cfg(any(target_os = "android", test))]
const HID_F15: u16 = 0x6A;
#[cfg(target_os = "android")]
const HID_LEFT_CTRL: u16 = 0xE0;
#[cfg(target_os = "android")]
const HID_LEFT_SHIFT: u16 = 0xE1;
#[cfg(any(target_os = "android", test))]
const HID_LEFT_GUI: u16 = 0xE3;
#[cfg(target_os = "android")]
const HID_RIGHT_CTRL: u16 = 0xE4;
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
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_NOTIFICATIONS: i32 = 4;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_QUICK_SETTINGS: i32 = 5;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_POWER_DIALOG: i32 = 6;
#[cfg(target_os = "android")]
const GLOBAL_ACTION_LOCK_SCREEN: i32 = 8;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_TAKE_SCREENSHOT: i32 = 9;

#[cfg(target_os = "android")]
const EDIT_ACT_DELETE: i32 = 2;
#[cfg(target_os = "android")]
const EDIT_ACT_SELECT_ALL: i32 = 3;
#[cfg(target_os = "android")]
const EDIT_ACT_COPY: i32 = 4;
#[cfg(target_os = "android")]
const EDIT_ACT_PASTE: i32 = 5;
#[cfg(target_os = "android")]
const EDIT_ACT_CUT: i32 = 6;
#[cfg(target_os = "android")]
const EDIT_ACT_HOME: i32 = 8;
#[cfg(target_os = "android")]
const EDIT_ACT_END: i32 = 9;
#[cfg(target_os = "android")]
const EDIT_ACT_LEFT: i32 = 10;
#[cfg(target_os = "android")]
const EDIT_ACT_RIGHT: i32 = 11;
#[cfg(target_os = "android")]
const EDIT_ACT_TAB: i32 = 12;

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
        HID_F13 => Some(GLOBAL_ACTION_NOTIFICATIONS),
        HID_F14 => Some(GLOBAL_ACTION_QUICK_SETTINGS),
        HID_F15 => Some(GLOBAL_ACTION_POWER_DIALOG),
        HID_PRINT_SCREEN => Some(GLOBAL_ACTION_TAKE_SCREENSHOT),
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

/// 将桌面鼠标滚轮增量转换为 Android 触摸滑动起止点，并确保滑动幅度越过高分屏 `touchSlop` 且严格钳制在屏幕边界内。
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
    let min_span = (width.min(height) as f32 * 0.14).clamp(72.0, 200.0);
    let max_span_x = (width as f32 * 0.42).clamp(160.0, 560.0);
    let max_span_y = (height as f32 * 0.42).clamp(180.0, 720.0);

    let mut step_x = (dx as f32 * 5.0).clamp(-max_span_x, max_span_x);
    let mut step_y = (dy as f32 * 5.0).clamp(-max_span_y, max_span_y);
    let mag = (step_x * step_x + step_y * step_y).sqrt();
    if mag > 0.01 && mag < min_span {
        let boost = min_span / mag;
        step_x = (step_x * boost).clamp(-max_span_x, max_span_x);
        step_y = (step_y * boost).clamp(-max_span_y, max_span_y);
    }

    let mut x1 = cx.clamp(4.0, max_x);
    let mut y1 = cy.clamp(4.0, max_y);
    let mut x2 = (x1 + step_x).clamp(4.0, max_x);
    let mut y2 = (y1 + step_y).clamp(4.0, max_y);

    // 若光标贴近屏幕边缘导致剩余滑距不足以触发系统滚动，则把起滑点温和挪向屏幕内侧。
    if step_y.abs() >= 48.0 && (y2 - y1).abs() < 48.0 && height >= 160 {
        y1 = (height as f32 * 0.5).clamp(4.0, max_y);
        y2 = (y1 + step_y).clamp(4.0, max_y);
    }
    if step_x.abs() >= 48.0 && (x2 - x1).abs() < 48.0 && width >= 160 {
        x1 = (width as f32 * 0.5).clamp(4.0, max_x);
        x2 = (x1 + step_x).clamp(4.0, max_x);
    }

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

#[cfg(any(target_os = "android", test))]
pub(crate) fn decode_shortcut(code: i32) -> Option<PlatformShortcut> {
    match code {
        1 => Some(PlatformShortcut::PrevScreen),
        2 => Some(PlatformShortcut::NextScreen),
        3 => Some(PlatformShortcut::ToggleKeyboard),
        4 => Some(PlatformShortcut::TogglePropsPanel),
        5 => Some(PlatformShortcut::ToggleLayout),
        6 => Some(PlatformShortcut::RightClick),
        _ => None,
    }
}

#[cfg(any(target_os = "android", test))]
pub(crate) fn decode_panel_prop(code: i32) -> Option<SpatialPanelPropKind> {
    match code {
        1 => Some(SpatialPanelPropKind::Brightness),
        2 => Some(SpatialPanelPropKind::Contrast),
        3 => Some(SpatialPanelPropKind::Zoom),
        4 => Some(SpatialPanelPropKind::Rotate),
        5 => Some(SpatialPanelPropKind::ToggleFitFill),
        6 => Some(SpatialPanelPropKind::ToggleTrackpad),
        7 => Some(SpatialPanelPropKind::ToggleKeyboard),
        8 => Some(SpatialPanelPropKind::CycleColorTemp),
        9 => Some(SpatialPanelPropKind::Reset),
        _ => None,
    }
}

#[cfg(target_os = "android")]
pub use native::{
    Java_dev_rustflows_RustFlowsActivity_nativeOnFilesPicked,
    Java_dev_rustflows_RustFlowsActivity_nativeOnImeCommit,
    Java_dev_rustflows_RustFlowsActivity_nativeOnImeKey,
    Java_dev_rustflows_RustFlowsActivity_nativeOnMouseButton,
    Java_dev_rustflows_RustFlowsActivity_nativeOnScroll,
    Java_dev_rustflows_RustFlowsActivity_nativeOnShortcut,
    Java_dev_rustflows_RustFlowsActivity_nativeOnThumbstick,
    Java_dev_rustflows_RustFlowsCaptureService_nativeOnAudioPcm,
    Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelButton,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelClosed,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelFocused,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelKey,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelPointer,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelProp,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelText,
    Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelWheel,
};
#[cfg(target_os = "android")]
pub(crate) use native::{
    AndroidGestureInjector, AndroidScreenStream, capture_last_error, clipboard_gen, clipboard_png,
    close_all_spatial_panels, close_spatial_panel, display_size, drain_ime_events,
    drain_picked_files, drain_platform_input_events, drain_spatial_panel_events, ensure_jni_linked,
    has_system_overlay_permission, install_apk, is_accessibility_enabled, is_audio_capturing,
    is_capturing, is_privacy_screen_active, is_spatial_panel_open, is_window_focused, lock_screen,
    mobile_boot_autostart, move_app_to_background, open_accessibility_settings, open_file_picker,
    open_local_file, open_spatial_panel, push_spatial_panel_frame, request_screen_capture,
    request_system_overlay_permission, set_clipboard_png, set_ime_waker, set_keep_screen_on,
    set_mobile_boot_autostart, set_privacy_screen, set_soft_keyboard, set_system_floating_orb,
    set_system_volume, stop_screen_capture, system_volume, update_spatial_panel_meta, wake_display,
};

#[cfg(target_os = "android")]
mod native {
    use std::collections::VecDeque;
    use std::ffi::{CStr, c_void};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    use rf_platform_api::{
        AudioVolume, InputInjector, PlatformError, PlatformImeEvent, PlatformInputEvent,
        ScreenFrame, ScreenStream, SpatialPanelEvent, SpatialPanelProps,
    };

    use super::{
        EDIT_ACT_COPY, EDIT_ACT_CUT, EDIT_ACT_DELETE, EDIT_ACT_END, EDIT_ACT_HOME, EDIT_ACT_LEFT,
        EDIT_ACT_PASTE, EDIT_ACT_RIGHT, EDIT_ACT_SELECT_ALL, EDIT_ACT_TAB, GLOBAL_ACTION_BACK,
        GLOBAL_ACTION_LOCK_SCREEN, HID_BACKSPACE, HID_CAPS_LOCK, HID_DELETE, HID_END, HID_ENTER,
        HID_HOME, HID_KP_ENTER, HID_LEFT, HID_LEFT_CTRL, HID_LEFT_SHIFT, HID_RIGHT,
        HID_RIGHT_CTRL, HID_RIGHT_SHIFT, HID_TAB, MAX_FRAME_DIM, decode_ime_key, decode_panel_prop,
        decode_shortcut, hid_to_ascii, hid_to_global_action, normalized_to_pixel, rgba_to_bgra,
        wheel_to_swipe_segment,
    };
    use crate::jni::{EnvGuard, JValue};

    const ACTIVITY_CLASS: &str = "dev.rustflows.RustFlowsActivity";
    const CAPTURE_CLASS: &str = "dev.rustflows.RustFlowsCaptureService";
    const A11Y_CLASS: &str = "dev.rustflows.RustFlowsAccessibilityService";
    const PANEL_CLASS: &str = "dev.rustflows.RustFlowsPanelActivity";
    const TAP_SLOP_PX: f32 = 12.0;
    const LONG_PRESS_THRESHOLD: Duration = Duration::from_millis(420);
    const WHEEL_COOLDOWN: Duration = Duration::from_millis(145);
    const MAX_DRAG_POINTS: usize = 16;
    const MAX_IME_QUEUE: usize = 256;
    const MAX_EXTRA_QUEUE: usize = 256;
    const MAX_PANEL_EVENT_QUEUE: usize = 512;

    type ImeWaker = Arc<dyn Fn() + Send + Sync>;

    static LATEST_FRAME: Mutex<Option<(u64, ScreenFrame)>> = Mutex::new(None);
    static FRAME_SEQ: AtomicU64 = AtomicU64::new(0);
    static LAST_FRAME_DIM: AtomicU64 = AtomicU64::new(0);
    static LAST_STREAM_POLL_MS: AtomicU64 = AtomicU64::new(0);
    static MONO_EPOCH: OnceLock<Instant> = OnceLock::new();

    fn mono_ms() -> u64 {
        MONO_EPOCH
            .get_or_init(Instant::now)
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    fn is_video_streaming_recently() -> bool {
        let last = LAST_STREAM_POLL_MS.load(Ordering::Relaxed);
        last > 0 && mono_ms().saturating_sub(last) < 600
    }
    static IME_QUEUE: Mutex<VecDeque<PlatformImeEvent>> = Mutex::new(VecDeque::new());
    static EXTRA_INPUT_QUEUE: Mutex<VecDeque<PlatformInputEvent>> = Mutex::new(VecDeque::new());
    static PICKED_FILES_QUEUE: Mutex<VecDeque<PathBuf>> = Mutex::new(VecDeque::new());
    static PANEL_EVENT_QUEUE: Mutex<VecDeque<SpatialPanelEvent>> = Mutex::new(VecDeque::new());
    static IME_WAKER: Mutex<Option<ImeWaker>> = Mutex::new(None);

    fn wake_ui() {
        let waker = IME_WAKER
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(w) = waker {
            w();
        }
    }

    fn push_ime_event(event: PlatformImeEvent) {
        {
            let mut q = IME_QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
            if q.len() >= MAX_IME_QUEUE {
                q.pop_front();
            }
            q.push_back(event);
        }
        wake_ui();
    }

    fn push_extra_input(event: PlatformInputEvent) {
        {
            let mut q = EXTRA_INPUT_QUEUE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if q.len() >= MAX_EXTRA_QUEUE {
                q.pop_front();
            }
            q.push_back(event);
        }
        wake_ui();
    }

    fn push_panel_event(event: SpatialPanelEvent) {
        {
            let mut q = PANEL_EVENT_QUEUE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if q.len() >= MAX_PANEL_EVENT_QUEUE {
                q.pop_front();
            }
            q.push_back(event);
        }
        wake_ui();
    }

    pub(crate) fn set_ime_waker(waker: ImeWaker) {
        *IME_WAKER.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker);
    }

    pub(crate) fn drain_ime_events() -> Vec<PlatformImeEvent> {
        let mut q = IME_QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
        q.drain(..).collect()
    }

    pub(crate) fn drain_platform_input_events() -> Vec<PlatformInputEvent> {
        let mut q = EXTRA_INPUT_QUEUE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        q.drain(..).collect()
    }

    pub(crate) fn drain_picked_files() -> Vec<PathBuf> {
        let mut q = PICKED_FILES_QUEUE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        q.drain(..).collect()
    }

    pub(crate) fn drain_spatial_panel_events() -> Vec<SpatialPanelEvent> {
        let mut q = PANEL_EVENT_QUEUE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
            let seq = FRAME_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            *LATEST_FRAME
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some((seq, frame));
        }
    }

    /// 由 `RustFlowsActivity` 投递外接鼠标滚轮事件。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnScroll(
        _env: *mut c_void,
        _cls: *mut c_void,
        dx: i32,
        dy: i32,
    ) {
        if dx != 0 || dy != 0 {
            push_extra_input(PlatformInputEvent::Scroll { dx, dy });
        }
    }

    /// 由 `RustFlowsActivity` 投递外接鼠标右键/中键/侧键事件。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnMouseButton(
        _env: *mut c_void,
        _cls: *mut c_void,
        button: i32,
        pressed: u8,
    ) {
        if (1..=5).contains(&button) {
            push_extra_input(PlatformInputEvent::MouseButton {
                button: button as u8,
                pressed: pressed != 0,
            });
        }
    }

    /// 由 `RustFlowsActivity` 投递 Quest / 游戏手柄摇杆事件。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnThumbstick(
        _env: *mut c_void,
        _cls: *mut c_void,
        x: f32,
        y: f32,
        right_stick: u8,
    ) {
        push_extra_input(PlatformInputEvent::Thumbstick {
            x: x.clamp(-1.0, 1.0),
            y: y.clamp(-1.0, 1.0),
            right_stick: right_stick != 0,
        });
    }

    /// 由 `RustFlowsActivity` 投递手柄快捷操作。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnShortcut(
        _env: *mut c_void,
        _cls: *mut c_void,
        code: i32,
    ) {
        if let Some(sc) = decode_shortcut(code) {
            push_extra_input(PlatformInputEvent::Shortcut(sc));
        }
    }

    /// 由 `RustFlowsActivity` 在系统文件选择器返回后投递本地暂存文件路径列表。
    ///
    /// # Safety
    /// `env` 必须为有效 `JNIEnv *`，`paths` 必须为有效的 `String[]` 局部引用或 null。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsActivity_nativeOnFilesPicked(
        env: *mut c_void,
        _cls: *mut c_void,
        paths: *mut c_void,
    ) {
        // SAFETY: ART 调用 JNI 函数时传入有效的 JNIEnv 指针。
        let Some(guard) = (unsafe { EnvGuard::from_raw(env) }) else {
            return;
        };
        // SAFETY: paths 为 Java 侧传入的 String[] 或 null。
        let list = unsafe { guard.read_string_array(paths) };
        if list.is_empty() {
            return;
        }
        {
            let mut q = PICKED_FILES_QUEUE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for p in list {
                q.push_back(PathBuf::from(p));
            }
        }
        wake_ui();
    }

    /// 由 `RustFlowsCaptureService` 投递 48 kHz 立体声 `i16` 系统回放音频帧。
    ///
    /// # Safety
    /// `env` 必须为有效 `JNIEnv *`，`pcm` 必须为有效的 `short[]` 局部引用或 null。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsCaptureService_nativeOnAudioPcm(
        env: *mut c_void,
        _cls: *mut c_void,
        pcm: *mut c_void,
    ) {
        // SAFETY: ART 调用 JNI 函数时传入有效的 JNIEnv 指针。
        let Some(guard) = (unsafe { EnvGuard::from_raw(env) }) else {
            return;
        };
        // SAFETY: pcm 为 Java 侧传入的 short[] 局部引用或 null。
        unsafe {
            guard.with_short_array(pcm, |samples| {
                crate::audio::push_captured_pcm(samples);
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 投递独立 3D 空间窗口的归一化指针移动。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelPointer(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
        nx: f32,
        ny: f32,
    ) {
        if slot >= 0 {
            push_panel_event(SpatialPanelEvent::PointerMove {
                slot: slot as usize,
                x: f64::from(nx.clamp(0.0, 1.0)),
                y: f64::from(ny.clamp(0.0, 1.0)),
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 投递独立空间窗口的鼠标/触控按键事件。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelButton(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
        button: i32,
        pressed: u8,
    ) {
        if slot >= 0 && (1..=5).contains(&button) {
            push_panel_event(SpatialPanelEvent::Button {
                slot: slot as usize,
                button: button as u8,
                pressed: pressed != 0,
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 投递独立空间窗口的滚轮/双指滚动事件。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelWheel(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
        dx: i32,
        dy: i32,
    ) {
        if slot >= 0 && (dx != 0 || dy != 0) {
            push_panel_event(SpatialPanelEvent::Wheel {
                slot: slot as usize,
                dx,
                dy,
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 投递独立空间窗口的物理键（USB HID usage）事件。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelKey(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
        usage: i32,
        pressed: u8,
    ) {
        if slot >= 0 && (1..=0xFFFF).contains(&usage) {
            push_panel_event(SpatialPanelEvent::Key {
                slot: slot as usize,
                usage: usage as u16,
                pressed: pressed != 0,
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 投递独立空间窗口的软键盘/输入法文字提交。
    ///
    /// # Safety
    /// `env` 必须为有效 `JNIEnv *`，`utf8` 必须为有效 `byte[]` 或 null。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelText(
        env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
        utf8: *mut c_void,
    ) {
        if slot < 0 {
            return;
        }
        // SAFETY: ART 传入当前线程有效的 JNIEnv 指针。
        let Some(guard) = (unsafe { EnvGuard::from_raw(env) }) else {
            return;
        };
        let mut text = None;
        // SAFETY: utf8 为 Java 传入的 byte[] 或 null。
        unsafe {
            guard.with_byte_array(utf8, |bytes| {
                if !bytes.is_empty() {
                    text = Some(String::from_utf8_lossy(bytes).into_owned());
                }
            });
        }
        if let Some(t) = text {
            push_panel_event(SpatialPanelEvent::Text {
                slot: slot as usize,
                text: t,
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 顶栏直接触发该屏幕的显示/操控属性调节。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelProp(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
        kind: i32,
        delta: i32,
    ) {
        if slot >= 0
            && let Some(k) = decode_panel_prop(kind)
        {
            push_panel_event(SpatialPanelEvent::AdjustProp {
                slot: slot as usize,
                kind: k,
                delta: delta.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8,
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 通知该独立空间窗口获得焦点。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelFocused(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
    ) {
        if slot >= 0 {
            push_panel_event(SpatialPanelEvent::Focused {
                slot: slot as usize,
            });
        }
    }

    /// 由 `RustFlowsPanelActivity` 通知该独立空间窗口已关闭。
    ///
    /// # Safety
    /// 标准 JNI 签名，无指针解引用。
    #[unsafe(no_mangle)]
    #[allow(non_snake_case)]
    pub unsafe extern "system" fn Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelClosed(
        _env: *mut c_void,
        _cls: *mut c_void,
        slot: i32,
    ) {
        if slot >= 0 {
            push_panel_event(SpatialPanelEvent::Closed {
                slot: slot as usize,
            });
        }
    }

    /// 阻止链接器裁掉所有 JNI 导出符号。
    pub(crate) fn ensure_jni_linked() {
        let syms: [usize; 17] = [
            Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame as *const () as usize,
            Java_dev_rustflows_RustFlowsCaptureService_nativeOnAudioPcm as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnImeCommit as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnImeKey as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnScroll as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnMouseButton as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnThumbstick as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnShortcut as *const () as usize,
            Java_dev_rustflows_RustFlowsActivity_nativeOnFilesPicked as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelPointer as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelButton as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelWheel as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelKey as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelText as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelProp as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelFocused as *const () as usize,
            Java_dev_rustflows_RustFlowsPanelActivity_nativeOnPanelClosed as *const () as usize,
        ];
        let _ = std::hint::black_box(syms);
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

    pub(crate) fn capture_last_error() -> Option<String> {
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, CAPTURE_CLASS)?;
        let mid = env.static_method_id(cls, c"getLastError", c"()Ljava/lang/String;");
        let obj = mid.and_then(|m| env.call_static_obj(cls, m, &[]));
        env.delete_local(cls);
        let js = obj?;
        let text = env.read_string(js);
        env.delete_local(js);
        text.filter(|s| !s.trim().is_empty())
    }

    pub(crate) fn is_audio_capturing() -> bool {
        call_static_bool(CAPTURE_CLASS, c"isAudioCapturing", c"()Z", &[])
    }

    pub(crate) fn is_accessibility_enabled() -> bool {
        call_static_bool(A11Y_CLASS, c"isServiceEnabled", c"()Z", &[])
    }

    pub(crate) fn set_keep_screen_on(enabled: bool) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"setKeepScreenOn", c"(Z)V") {
            let _ = env.call_static_void(cls, mid, &[JValue::bool(enabled)]);
        }
        env.delete_local(cls);
    }

    pub(crate) fn open_file_picker() -> Result<(), PlatformError> {
        if call_static_bool(ACTIVITY_CLASS, c"openFilePicker", c"()Z", &[]) {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法打开 Android / Quest 文件选择器".to_owned()))
        }
    }

    pub(crate) fn open_local_file(path: &str) -> Result<(), PlatformError> {
        if call_static_bool_str(ACTIVITY_CLASS, c"openLocalFile", path) {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法调起系统应用打开该文件".to_owned()))
        }
    }

    pub(crate) fn clipboard_png() -> Option<Vec<u8>> {
        if !is_window_focused() {
            return None;
        }
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, ACTIVITY_CLASS)?;
        let mid = env.static_method_id(cls, c"readClipboardPng", c"()[B");
        let obj = mid.and_then(|m| env.call_static_obj(cls, m, &[]));
        env.delete_local(cls);
        let arr = obj?;
        let mut out = None;
        // SAFETY: arr 是 readClipboardPng 返回的 byte[] 局部引用。
        unsafe {
            env.with_byte_array(arr, |bytes| {
                if !bytes.is_empty() {
                    out = Some(bytes.to_vec());
                }
            });
        }
        env.delete_local(arr);
        out
    }

    pub(crate) fn set_clipboard_png(png: &[u8]) -> Result<(), PlatformError> {
        let (env, act) = EnvGuard::attach()
            .ok_or_else(|| PlatformError::Failed("Android 运行环境尚未初始化".to_owned()))?;
        let cls = env
            .load_app_class(act, ACTIVITY_CLASS)
            .ok_or_else(|| PlatformError::Failed("无法加载 RustFlowsActivity".to_owned()))?;
        let mid = env.static_method_id(cls, c"writeClipboardPng", c"([B)Z");
        let arr = env.new_byte_array(png);
        let ok = match (mid, arr) {
            (Some(m), Some(a)) => {
                let r = env.call_static_bool(cls, m, &[JValue::obj(a)]);
                env.delete_local(a);
                r
            }
            (_, Some(a)) => {
                env.delete_local(a);
                false
            }
            _ => false,
        };
        env.delete_local(cls);
        if ok {
            Ok(())
        } else {
            Err(PlatformError::Failed("写入 Android 剪贴板图片失败".to_owned()))
        }
    }

    pub(crate) fn system_volume() -> Option<AudioVolume> {
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, ACTIVITY_CLASS)?;
        let packed = env
            .static_method_id(cls, c"getSystemVolumePacked", c"()I")
            .and_then(|m| env.call_static_int(cls, m, &[]));
        env.delete_local(cls);
        let v = packed?;
        if v < 0 {
            return None;
        }
        Some(AudioVolume {
            percent: (v & 0xFF).min(100) as u8,
            muted: ((v >> 8) & 1) != 0,
        })
    }

    pub(crate) fn set_system_volume(
        percent: Option<u8>,
        muted: Option<bool>,
    ) -> Result<AudioVolume, PlatformError> {
        let (env, act) = EnvGuard::attach()
            .ok_or_else(|| PlatformError::Failed("Android 运行环境尚未初始化".to_owned()))?;
        let cls = env
            .load_app_class(act, ACTIVITY_CLASS)
            .ok_or_else(|| PlatformError::Failed("无法加载 RustFlowsActivity".to_owned()))?;
        let p_arg = percent.map_or(-1, |p| i32::from(p.min(100)));
        let m_arg = muted.map_or(-1, i32::from);
        let packed = env
            .static_method_id(cls, c"setSystemVolumePacked", c"(II)I")
            .and_then(|m| env.call_static_int(cls, m, &[JValue::int(p_arg), JValue::int(m_arg)]));
        env.delete_local(cls);
        match packed {
            Some(v) if v >= 0 => Ok(AudioVolume {
                percent: (v & 0xFF).min(100) as u8,
                muted: ((v >> 8) & 1) != 0,
            }),
            _ => Err(PlatformError::Failed("无法调整 Android 媒体音量".to_owned())),
        }
    }

    pub(crate) fn wake_display() -> Result<(), PlatformError> {
        if call_static_bool(ACTIVITY_CLASS, c"wakeDisplay", c"()Z", &[]) {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法唤醒设备屏幕".to_owned()))
        }
    }

    pub(crate) fn lock_screen() -> Result<(), PlatformError> {
        if inject_global_action(GLOBAL_ACTION_LOCK_SCREEN) {
            Ok(())
        } else {
            Err(PlatformError::Failed(
                "锁屏需要 Android 9+ 并开启 RustFlows 无障碍服务".to_owned(),
            ))
        }
    }

    pub(crate) fn open_spatial_panel(slot: usize, title: &str) -> Result<(), PlatformError> {
        let (env, act) = EnvGuard::attach()
            .ok_or_else(|| PlatformError::Failed("Android 运行环境尚未初始化".to_owned()))?;
        let cls = env
            .load_app_class(act, PANEL_CLASS)
            .ok_or_else(|| PlatformError::Failed("无法加载 RustFlowsPanelActivity".to_owned()))?;
        let mid = env.static_method_id(cls, c"openPanel", c"(ILjava/lang/String;)Z");
        let js = env.new_string(title);
        let ok = match (mid, js) {
            (Some(m), Some(t)) => {
                let r = env.call_static_bool(cls, m, &[JValue::int(slot as i32), JValue::obj(t)]);
                env.delete_local(t);
                r
            }
            (_, Some(t)) => {
                env.delete_local(t);
                false
            }
            _ => false,
        };
        env.delete_local(cls);
        if ok {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法弹出独立空间屏幕窗口".to_owned()))
        }
    }

    pub(crate) fn close_spatial_panel(slot: usize) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, PANEL_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"closePanel", c"(I)V") {
            let _ = env.call_static_void(cls, mid, &[JValue::int(slot as i32)]);
        }
        env.delete_local(cls);
    }

    pub(crate) fn close_all_spatial_panels() {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, PANEL_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"closeAllPanels", c"()V") {
            let _ = env.call_static_void(cls, mid, &[]);
        }
        env.delete_local(cls);
    }

    pub(crate) fn is_spatial_panel_open(slot: usize) -> bool {
        call_static_bool(PANEL_CLASS, c"isPanelOpen", c"(I)Z", &[JValue::int(slot as i32)])
    }

    pub(crate) fn update_spatial_panel_meta(
        slot: usize,
        title: &str,
        subtitle: &str,
        props: SpatialPanelProps,
    ) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, PANEL_CLASS) else {
            return;
        };
        let mid = env.static_method_id(
            cls,
            c"updatePanelMeta",
            c"(ILjava/lang/String;Ljava/lang/String;IIIIIIIIIIIII)V",
        );
        if let (Some(m), Some(jt), Some(js)) = (mid, env.new_string(title), env.new_string(subtitle))
        {
            let _ = env.call_static_void(
                cls,
                m,
                &[
                    JValue::int(slot as i32),
                    JValue::obj(jt),
                    JValue::obj(js),
                    JValue::int(i32::from(props.brightness)),
                    JValue::int(i32::from(props.contrast)),
                    JValue::int(i32::from(props.saturation)),
                    JValue::int(i32::from(props.color_temp)),
                    JValue::int(i32::from(props.sharpness)),
                    JValue::int(i32::from(props.rotation_deg)),
                    JValue::int(i32::from(props.zoom_pct)),
                    JValue::int(i32::from(props.pan_x_milli)),
                    JValue::int(i32::from(props.pan_y_milli)),
                    JValue::int(i32::from(props.fill)),
                    JValue::int(i32::from(props.trackpad)),
                    JValue::int(i32::from(props.read_only)),
                    JValue::int(i32::from(props.curvature)),
                ],
            );
            env.delete_local(jt);
            env.delete_local(js);
        }
        env.delete_local(cls);
    }

    pub(crate) fn push_spatial_panel_frame(slot: usize, width: u32, height: u32, bgra: &[u8]) {
        if width == 0 || height == 0 || bgra.is_empty() {
            return;
        }
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, PANEL_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"pushPanelFrame", c"(III[B)V")
            && let Some(arr) = env.new_byte_array(bgra)
        {
            let _ = env.call_static_void(
                cls,
                mid,
                &[
                    JValue::int(slot as i32),
                    JValue::int(width as i32),
                    JValue::int(height as i32),
                    JValue::obj(arr),
                ],
            );
            env.delete_local(arr);
        }
        env.delete_local(cls);
    }

    pub(crate) fn request_screen_capture() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"requestScreenCapture", c"()Z", &[])
    }

    pub(crate) fn stop_screen_capture() {
        *LATEST_FRAME
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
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

    pub(crate) fn set_system_floating_orb(enabled: bool, auto_hide: bool) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"setSystemOrb", c"(ZZ)V") {
            let _ = env.call_static_void(
                cls,
                mid,
                &[
                    JValue::bool(enabled),
                    JValue::bool(auto_hide),
                ],
            );
        }
        env.delete_local(cls);
    }

    pub(crate) fn has_system_overlay_permission() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"hasOverlayPermission", c"()Z", &[])
    }

    pub(crate) fn request_system_overlay_permission() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"requestOverlayPermission", c"()Z", &[])
    }

    pub(crate) fn set_mobile_boot_autostart(enabled: bool) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"setBootAutostart", c"(Z)V") {
            let _ = env.call_static_void(cls, mid, &[JValue::bool(enabled)]);
        }
        env.delete_local(cls);
    }

    pub(crate) fn mobile_boot_autostart() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"isBootAutostartEnabled", c"()Z", &[])
    }

    pub(crate) fn move_app_to_background() {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"moveAppToBackground", c"()V") {
            let _ = env.call_static_void(cls, mid, &[]);
        }
        env.delete_local(cls);
    }

    pub(crate) fn set_privacy_screen(enabled: bool) -> Result<(), PlatformError> {
        if call_static_bool(
            ACTIVITY_CLASS,
            c"setPrivacyScreen",
            c"(Z)Z",
            &[JValue::bool(enabled)],
        ) {
            Ok(())
        } else {
            Err(PlatformError::Failed(
                "无法切换 Android / Quest 隐私调暗防窥，请先授予悬浮窗权限或保持应用存活"
                    .to_owned(),
            ))
        }
    }

    pub(crate) fn is_privacy_screen_active() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"isPrivacyScreenActive", c"()Z", &[])
    }

    fn update_remote_cursor(x: f32, y: f32) {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"updateRemoteCursor", c"(FF)V") {
            let _ = env.call_static_void(cls, mid, &[JValue::float(x), JValue::float(y)]);
        }
        env.delete_local(cls);
    }

    fn hide_remote_cursor() {
        let Some((env, act)) = EnvGuard::attach() else {
            return;
        };
        let Some(cls) = env.load_app_class(act, ACTIVITY_CLASS) else {
            return;
        };
        if let Some(mid) = env.static_method_id(cls, c"hideRemoteCursor", c"()V") {
            let _ = env.call_static_void(cls, mid, &[]);
        }
        env.delete_local(cls);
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

    fn inject_path(points: &[(f32, f32)], duration_ms: i32) -> bool {
        if points.len() < 2 {
            return false;
        }
        if points.len() == 2 {
            return inject_swipe(
                points[0].0,
                points[0].1,
                points[1].0,
                points[1].1,
                duration_ms,
            );
        }
        let Some((env, act)) = EnvGuard::attach() else {
            return false;
        };
        let Some(cls) = env.load_app_class(act, A11Y_CLASS) else {
            return false;
        };
        let mut flat = Vec::with_capacity(points.len() * 2);
        for &(x, y) in points {
            flat.push(x);
            flat.push(y);
        }
        let ok = if let Some(mid) = env.static_method_id(cls, c"injectPath", c"([FI)Z")
            && let Some(arr) = env.new_float_array(&flat)
        {
            let r = env.call_static_bool(cls, mid, &[JValue::obj(arr), JValue::int(duration_ms)]);
            env.delete_local(arr);
            r
        } else {
            false
        };
        env.delete_local(cls);
        ok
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

    fn inject_edit_action(op: i32) -> bool {
        call_static_bool(
            A11Y_CLASS,
            c"injectEditAction",
            c"(I)Z",
            &[JValue::int(op)],
        )
    }

    #[derive(Debug, Default)]
    pub(crate) struct AndroidScreenStream {
        last_seq: u64,
    }

    impl ScreenStream for AndroidScreenStream {
        fn latest(&mut self) -> Option<ScreenFrame> {
            LAST_STREAM_POLL_MS.store(mono_ms().max(1), Ordering::Relaxed);
            let guard = LATEST_FRAME
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (seq, frame) = guard.as_ref()?;
            if *seq == self.last_seq {
                return None;
            }
            self.last_seq = *seq;
            Some(frame.clone())
        }
    }

    #[derive(Debug, Default)]
    pub(crate) struct AndroidGestureInjector {
        cursor: (u16, u16),
        pressed_at: Option<((u16, u16), Instant)>,
        drag_points: Vec<(f32, f32)>,
        wheel_pending: (i32, i32),
        last_wheel_at: Option<Instant>,
        cursor_overlay_shown: bool,
        left_ctrl: bool,
        right_ctrl: bool,
        left_shift: bool,
        right_shift: bool,
        caps_lock: bool,
        last_err: Option<String>,
    }

    impl Drop for AndroidGestureInjector {
        fn drop(&mut self) {
            if self.cursor_overlay_shown {
                hide_remote_cursor();
            }
        }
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

        fn sync_cursor_overlay(&mut self, x: f32, y: f32) {
            // 仅在未向远端推流画面（即桌面键鼠直控身旁手机/Quest 的 KVM 场景）时显示本机悬浮光标，
            // 远程桌面观看端直接保留本机零延迟原生光标，杜绝任何双光标。
            if is_video_streaming_recently() {
                if self.cursor_overlay_shown {
                    self.cursor_overlay_shown = false;
                    hide_remote_cursor();
                }
            } else {
                self.cursor_overlay_shown = true;
                update_remote_cursor(x, y);
            }
        }

        fn push_drag_sample(&mut self, x: f32, y: f32) {
            if self.drag_points.len() >= MAX_DRAG_POINTS {
                // 保留起点与平滑采样点，更新终点。
                if let Some(last) = self.drag_points.last_mut() {
                    *last = (x, y);
                }
                return;
            }
            if let Some(&(px, py)) = self.drag_points.last() {
                let dx = x - px;
                let dy = y - py;
                if dx * dx + dy * dy < 144.0 {
                    return;
                }
            }
            self.drag_points.push((x, y));
        }
    }

    impl InputInjector for AndroidGestureInjector {
        fn pointer_absolute(&mut self, _display: u32, x: u16, y: u16) {
            self.cursor = (x, y);
            let (w, h) = display_size();
            let px = normalized_to_pixel(x, w);
            let py = normalized_to_pixel(y, h);
            if self.pressed_at.is_some() {
                self.push_drag_sample(px, py);
            }
            self.sync_cursor_overlay(px, py);
        }

        fn pointer_relative(&mut self, dx: i32, dy: i32) {
            let (w, h) = display_size();
            let step_x = (f64::from(dx) * 65535.0 / f64::from(w.max(1))) as i32;
            let step_y = (f64::from(dy) * 65535.0 / f64::from(h.max(1))) as i32;
            self.cursor.0 = (i32::from(self.cursor.0) + step_x).clamp(0, 65535) as u16;
            self.cursor.1 = (i32::from(self.cursor.1) + step_y).clamp(0, 65535) as u16;
            let px = normalized_to_pixel(self.cursor.0, w);
            let py = normalized_to_pixel(self.cursor.1, h);
            if self.pressed_at.is_some() {
                self.push_drag_sample(px, py);
            }
            self.sync_cursor_overlay(px, py);
        }

        fn button(&mut self, button: u8, pressed: bool) {
            match button {
                1 => {
                    if pressed {
                        let (w, h) = display_size();
                        let x1 = normalized_to_pixel(self.cursor.0, w);
                        let y1 = normalized_to_pixel(self.cursor.1, h);
                        self.pressed_at = Some((self.cursor, Instant::now()));
                        self.drag_points.clear();
                        self.drag_points.push((x1, y1));
                        return;
                    }
                    let Some((start, started_at)) = self.pressed_at.take() else {
                        self.drag_points.clear();
                        return;
                    };
                    let (w, h) = display_size();
                    let x1 = normalized_to_pixel(start.0, w);
                    let y1 = normalized_to_pixel(start.1, h);
                    let x2 = normalized_to_pixel(self.cursor.0, w);
                    let y2 = normalized_to_pixel(self.cursor.1, h);
                    let elapsed = started_at.elapsed();
                    let mut pts = std::mem::take(&mut self.drag_points);
                    let mut max_dist_sq = (x2 - x1) * (x2 - x1) + (y2 - y1) * (y2 - y1);
                    for &(px, py) in &pts {
                        let d2 = (px - x1) * (px - x1) + (py - y1) * (py - y1);
                        if d2 > max_dist_sq {
                            max_dist_sq = d2;
                        }
                    }
                    let ok = if max_dist_sq > TAP_SLOP_PX * TAP_SLOP_PX {
                        if pts.is_empty() {
                            pts.push((x1, y1));
                        }
                        if pts.last().copied() != Some((x2, y2)) {
                            pts.push((x2, y2));
                        }
                        let dur_ms = elapsed.as_millis().clamp(80, 2200) as i32;
                        inject_path(&pts, dur_ms)
                    } else if elapsed >= LONG_PRESS_THRESHOLD {
                        let dur_ms = elapsed.as_millis().clamp(450, 2500) as i32;
                        inject_long_press(x2, y2, dur_ms)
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
            self.wheel_pending.0 = self.wheel_pending.0.saturating_add(dx);
            self.wheel_pending.1 = self.wheel_pending.1.saturating_add(dy);
            if self
                .last_wheel_at
                .is_some_and(|t| t.elapsed() < WHEEL_COOLDOWN)
            {
                return;
            }
            let (adx, ady) = std::mem::take(&mut self.wheel_pending);
            let (w, h) = display_size();
            let cx = normalized_to_pixel(self.cursor.0, w);
            let cy = normalized_to_pixel(self.cursor.1, h);
            if let Some((x1, y1, x2, y2)) = wheel_to_swipe_segment(cx, cy, adx, ady, w, h) {
                self.last_wheel_at = Some(Instant::now());
                let ok = inject_swipe(x1, y1, x2, y2, 120);
                self.record(ok);
            }
        }

        fn key(&mut self, usage: u16, pressed: bool) {
            if usage == HID_LEFT_CTRL {
                self.left_ctrl = pressed;
                return;
            }
            if usage == HID_RIGHT_CTRL {
                self.right_ctrl = pressed;
                return;
            }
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
            let ctrl = self.left_ctrl || self.right_ctrl;
            if ctrl {
                let op = match usage {
                    0x04 => Some(EDIT_ACT_SELECT_ALL), // Ctrl+A
                    0x06 => Some(EDIT_ACT_COPY),       // Ctrl+C
                    0x19 => Some(EDIT_ACT_PASTE),      // Ctrl+V
                    0x1B => Some(EDIT_ACT_CUT),        // Ctrl+X
                    _ => None,
                };
                if let Some(op) = op {
                    let ok = inject_edit_action(op);
                    self.record(ok);
                    return;
                }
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
            let edit_op = match usage {
                HID_DELETE => Some(EDIT_ACT_DELETE),
                HID_HOME => Some(EDIT_ACT_HOME),
                HID_END => Some(EDIT_ACT_END),
                HID_LEFT => Some(EDIT_ACT_LEFT),
                HID_RIGHT => Some(EDIT_ACT_RIGHT),
                HID_TAB => Some(EDIT_ACT_TAB),
                _ => None,
            };
            if let Some(op) = edit_op {
                let ok = inject_edit_action(op);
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
        assert_eq!(hid_to_global_action(0x68), Some(4));
        assert_eq!(hid_to_global_action(0x69), Some(5));
        assert_eq!(hid_to_global_action(0x6A), Some(6));
        assert_eq!(hid_to_global_action(0x46), Some(9));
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
        assert_eq!(seg, (500.0, 400.0, 500.0, 200.0));
        // 小幅度滚轮自动放大越过高分屏 touchSlop
        let small = wheel_to_swipe_segment(500.0, 900.0, 0, -3, 1280, 2772).unwrap();
        assert!(small.1 - small.3 >= 150.0);
        // 光标贴近顶边向上滑动时自动居中起滑，不越界
        let top = wheel_to_swipe_segment(10.0, 10.0, 0, -200, 1080, 1920).unwrap();
        assert!(top.1 > top.3 && top.3 >= 4.0);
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

    #[test]
    fn decode_shortcut_and_panel_prop_cover_all_codes() {
        assert_eq!(decode_shortcut(1), Some(PlatformShortcut::PrevScreen));
        assert_eq!(decode_shortcut(2), Some(PlatformShortcut::NextScreen));
        assert_eq!(decode_shortcut(3), Some(PlatformShortcut::ToggleKeyboard));
        assert_eq!(decode_shortcut(4), Some(PlatformShortcut::TogglePropsPanel));
        assert_eq!(decode_shortcut(5), Some(PlatformShortcut::ToggleLayout));
        assert_eq!(decode_shortcut(6), Some(PlatformShortcut::RightClick));
        assert_eq!(decode_shortcut(0), None);
        assert_eq!(decode_panel_prop(1), Some(SpatialPanelPropKind::Brightness));
        assert_eq!(decode_panel_prop(4), Some(SpatialPanelPropKind::Rotate));
        assert_eq!(decode_panel_prop(8), Some(SpatialPanelPropKind::CycleColorTemp));
        assert_eq!(decode_panel_prop(9), Some(SpatialPanelPropKind::Reset));
        assert_eq!(decode_panel_prop(0), None);
    }
}
