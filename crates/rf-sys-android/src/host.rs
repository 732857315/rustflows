//! Android / Meta Quest 被控端桥接：`MediaProjection` 画面接收与 `AccessibilityService` 手势注入。
//!
//! - 纯 Rust RGBA8→BGRA8 像素转换与坐标/按键映射在全平台编译，便于在桌面主机运行单元测试；
//! - JNI 导出与 Java 胶水调用仅在 `target_os = "android"` 下编译。

use rf_platform_api::ScreenFrame;

const MAX_FRAME_DIM: usize = 4096;
#[cfg(any(target_os = "android", test))]
const HID_ESCAPE: u16 = 0x29;
#[cfg(any(target_os = "android", test))]
const HID_LEFT_GUI: u16 = 0xE3;
#[cfg(any(target_os = "android", test))]
const HID_RIGHT_GUI: u16 = 0xE7;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_BACK: i32 = 1;
#[cfg(any(target_os = "android", test))]
const GLOBAL_ACTION_HOME: i32 = 2;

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
        _ => None,
    }
}

#[cfg(target_os = "android")]
pub use native::Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame;
#[cfg(target_os = "android")]
pub(crate) use native::{
    AndroidGestureInjector, AndroidScreenStream, ensure_jni_linked, is_accessibility_enabled,
    is_capturing, open_accessibility_settings, request_screen_capture,
};

#[cfg(target_os = "android")]
mod native {
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::Instant;

    use rf_platform_api::{InputInjector, ScreenFrame, ScreenStream};

    use super::{MAX_FRAME_DIM, hid_to_global_action, normalized_to_pixel, rgba_to_bgra};
    use crate::jni::{EnvGuard, JValue};

    const ACTIVITY_CLASS: &str = "dev.rustflows.RustFlowsActivity";
    const CAPTURE_CLASS: &str = "dev.rustflows.RustFlowsCaptureService";
    const A11Y_CLASS: &str = "dev.rustflows.RustFlowsAccessibilityService";
    const TAP_SLOP_PX: f32 = 12.0;

    static LATEST_FRAME: Mutex<Option<ScreenFrame>> = Mutex::new(None);
    static LAST_FRAME_DIM: AtomicU64 = AtomicU64::new(0);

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

    /// 阻止链接器裁掉 `nativeOnScreenFrame` JNI 导出符号。
    pub(crate) fn ensure_jni_linked() {
        let _ = std::hint::black_box(
            Java_dev_rustflows_RustFlowsCaptureService_nativeOnScreenFrame as *const () as usize,
        );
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

    pub(crate) fn is_capturing() -> bool {
        call_static_bool(CAPTURE_CLASS, c"isCapturing", c"()Z", &[])
    }

    pub(crate) fn is_accessibility_enabled() -> bool {
        call_static_bool(A11Y_CLASS, c"isServiceEnabled", c"()Z", &[])
    }

    pub(crate) fn request_screen_capture() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"requestScreenCapture", c"()Z", &[])
    }

    pub(crate) fn open_accessibility_settings() -> bool {
        call_static_bool(ACTIVITY_CLASS, c"openAccessibilitySettings", c"()Z", &[])
    }

    fn service_display_size() -> Option<(u32, u32)> {
        let (env, act) = EnvGuard::attach()?;
        let cls = env.load_app_class(act, CAPTURE_CLASS)?;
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

    fn display_size() -> (u32, u32) {
        if let Some(size) = service_display_size() {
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
            if button != 1 {
                return;
            }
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
            if dist_sq > TAP_SLOP_PX * TAP_SLOP_PX {
                let dur_ms = started_at.elapsed().as_millis().clamp(50, 2000) as i32;
                let _ = inject_swipe(x1, y1, x2, y2, dur_ms);
            } else {
                let _ = inject_tap(x2, y2);
            }
        }

        fn wheel(&mut self, _dx: i32, _dy: i32) {}

        fn key(&mut self, usage: u16, pressed: bool) {
            if !pressed {
                return;
            }
            if let Some(action) = hid_to_global_action(usage) {
                let _ = inject_global_action(action);
            }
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
        assert_eq!(hid_to_global_action(0x04), None);
    }
}
