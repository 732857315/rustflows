//! 输入注入与全局键鼠捕获（需要“辅助功能”权限）。

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::{
    CaptureHandler, CaptureVerdict, CapturedInput, InputCapture, InputInjector, PlatformError,
};

use crate::ffi::{self, CGEventRef, CGPoint};
use crate::keymap::{MODIFIERS, hid_to_mac, mac_to_hid};

/// 本程序注入事件的标记。全局捕获忽略带此标记的事件，避免回环。
const INJECT_MARK: i64 = 0x5246_4C57; // "RFLW"

const DOUBLE_CLICK: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: f64 = 4.0;
/// 连续注入鼠标相对位移或点击时沿用软件追踪坐标的窗口，规避 `CGEventPost` 异步导致 `cursor_location()` 读旧值回弹。
const TRACKED_POS_TTL: Duration = Duration::from_millis(250);
/// `CGWarpMouseCursorPosition` / `CGAssociateMouseAndMouseCursorPosition` 后短暂抑制巨幅合成 delta 尖峰。
static WARP_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// 当前是否已通过 `CGDisplayHideCursor` 隐藏本机光标（与 `ShowCursor` 严格成对调用，防止隐藏计数泄漏）。
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
/// 正在向远端转发输入（供 `tap_callback` 在未映射事件、超时重启用与 panic 兜底时零阻塞读取）。
static FROZEN: AtomicBool = AtomicBool::new(false);
/// 当前存活的 `CGEventTap` 端口（由互斥锁保护，确保 `MacCapture::drop` 与 `run_tap` 销毁前安全清零）。
static ACTIVE_TAP_PORT: Mutex<usize> = Mutex::new(0);
/// 预热并缓存的最外侧停泊点（无锁原子存储 f64 位表示，供 `tap_callback` 零锁检测光标漂移并立刻钉回）。
static HAS_PARK_POINT: AtomicBool = AtomicBool::new(false);
static PARK_X_BITS: AtomicU64 = AtomicU64::new(0);
static PARK_Y_BITS: AtomicU64 = AtomicU64::new(0);
/// 上一次因 WindowServer 解除解绑而把漂移光标钉回停泊点的时间戳（毫秒），防止高频 Mach IPC 阻塞回调。
static LAST_REPIN_MS: AtomicU64 = AtomicU64::new(0);

fn frozen_fallback_verdict() -> CaptureVerdict {
    if FROZEN.load(Ordering::Acquire) {
        CaptureVerdict::Swallow
    } else {
        CaptureVerdict::Pass
    }
}

fn clear_active_tap_port() {
    let mut guard = ACTIVE_TAP_PORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = 0;
}

fn ensure_tap_enabled() {
    if let Ok(guard) = ACTIVE_TAP_PORT.try_lock()
        && *guard != 0
    {
        let port = *guard as ffi::CFMachPortRef;
        if !ffi::tap_is_enabled(port) {
            ffi::tap_enable(port, true);
        }
    }
}

fn mono_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let start = EPOCH.get_or_init(Instant::now);
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn suppress_warp_window(ms: u64) {
    WARP_SUPPRESS_UNTIL_MS.store(mono_ms().saturating_add(ms), Ordering::SeqCst);
}

fn rect_of(display: u32) -> (f64, f64, f64, f64) {
    let r = ffi::active_displays()
        .into_iter()
        .find(|(id, _, _)| *id == display)
        .map_or_else(ffi::main_display_bounds, |(_, r, _)| r);
    (
        r.origin.x,
        r.origin.y,
        r.size.width.max(1.0),
        r.size.height.max(1.0),
    )
}

/// 把点限制在显示器范围内：落在某块显示器上则不变，否则贴到 `from` 所在显示器的边缘。
fn clamp_to_displays(from: CGPoint, to: CGPoint) -> CGPoint {
    let displays = ffi::active_displays();
    let inside = |p: CGPoint, r: &ffi::CGRect| {
        p.x >= r.origin.x
            && p.y >= r.origin.y
            && p.x < r.origin.x + r.size.width
            && p.y < r.origin.y + r.size.height
    };
    if displays.iter().any(|(_, r, _)| inside(to, r)) {
        return to;
    }
    let r = displays
        .iter()
        .find(|(_, r, _)| inside(from, r))
        .map_or_else(ffi::main_display_bounds, |(_, r, _)| *r);
    CGPoint {
        x: to.x.clamp(r.origin.x, r.origin.x + r.size.width - 1.0),
        y: to.y.clamp(r.origin.y, r.origin.y + r.size.height - 1.0),
    }
}

/// 左右 Ctrl/Shift/Option/Command 的设备位、通用位与 CapsLock。
const ALL_MODIFIER_FLAGS: u64 = 0x001F_207F;
const CAPS_LOCK: u16 = 0x39;
const CAPS_LOCK_FLAG: u64 = 0x0001_0000;
const NUMERIC_PAD_FLAG: u64 = 0x0020_0000;
const HELP_FLAG: u64 = 0x0040_0000;
const SECONDARY_FN_FLAG: u64 = 0x0080_0000;
const KEY_SPECIFIC_FLAGS: u64 = NUMERIC_PAD_FLAG | HELP_FLAG | SECONDARY_FN_FLAG;
/// macOS 键盘/鼠标事件标准非合并标志位（`NX_NONCOALESCEDMASK`），确保输入法与应用不丢事件。
const NON_COALESCED_FLAG: u64 = 0x0000_0100;

/// HID 事件源可能携带本机 Fn 状态。只允许当前键本身需要的标志，避免普通 E 变成 Fn+E。
fn compose_flags(base: u64, usage: Option<u16>, remote_modifiers: u64) -> u64 {
    let allowed = match usage {
        Some(0x49) => SECONDARY_FN_FLAG | HELP_FLAG, // Insert → Help
        Some(0x4F..=0x52) => SECONDARY_FN_FLAG | NUMERIC_PAD_FLAG, // 方向键
        // F1..F20、PrintScreen/ScrollLock/Pause、导航键与 Clear。
        Some(0x3A..=0x48 | 0x4A..=0x4E | 0x53 | 0x68..=0x6F) => SECONDARY_FN_FLAG,
        Some(0x54..=0x63 | 0x67 | 0x85) => NUMERIC_PAD_FLAG, // 小键盘
        _ => 0,
    };
    let blocked = ALL_MODIFIER_FLAGS | (KEY_SPECIFIC_FLAGS & !allowed);
    (base & !blocked) | remote_modifiers | NON_COALESCED_FLAG
}

/// macOS 注入器。
#[derive(Debug)]
pub(crate) struct MacInjector {
    /// 系统 HID 事件源，保留真实键盘布局类型与标准标志位。
    source: Option<ffi::Owned>,
    /// 已按住的按钮（位 0..=4 对应按钮 1..=5）。
    buttons: u8,
    /// 已按住的修饰键（HID usage）。
    modifiers: Vec<u16>,
    /// 锁定状态只属于当前输入租约，不读取或修改本机键盘的 LED 状态。
    caps_locked: bool,
    caps_down: bool,
    last_click: Option<(u8, Instant, CGPoint, i64)>,
    /// 虚拟追踪的注入坐标，避免高频移动/点击读到滞后的系统光标而回跳。
    last_pos: Option<(Instant, CGPoint)>,
}

impl Default for MacInjector {
    fn default() -> Self {
        let source = ffi::hid_event_source();
        // 新会话启动（含自动更新重启重连）时若 HID 修饰位残留非零标志，发送一次干净的 FLAGS_CHANGED 归零，
        // 避免残留 Cmd/Option/Ctrl 导致首拍按键（如 w/e）误触发关闭窗口/查找/死键。
        if ffi::hid_flags_state() & ALL_MODIFIER_FLAGS != 0
            && let Some(e) = ffi::keyboard_event(source.as_ref(), 0x37, false)
        {
            ffi::set_type(&e, ffi::FLAGS_CHANGED);
            ffi::set_field(&e, ffi::FIELD_USER_DATA, INJECT_MARK);
            ffi::set_flags(&e, NON_COALESCED_FLAG);
            ffi::post(&e);
        }
        Self {
            source,
            buttons: 0,
            modifiers: Vec::new(),
            caps_locked: false,
            caps_down: false,
            last_click: None,
            last_pos: None,
        }
    }
}

impl MacInjector {
    fn current_pos(&self) -> CGPoint {
        match self.last_pos {
            Some((at, pos)) if at.elapsed() <= TRACKED_POS_TTL => pos,
            _ => ffi::cursor_location(),
        }
    }
    fn flags(&self) -> u64 {
        let lock = if self.caps_locked { CAPS_LOCK_FLAG } else { 0 };
        MODIFIERS
            .iter()
            .filter(|(usage, _, _)| self.modifiers.contains(usage))
            .fold(lock, |acc, (_, device, generic)| acc | device | generic)
    }

    fn track_caps_lock(&mut self, pressed: bool) {
        if pressed && !self.caps_down {
            self.caps_locked = !self.caps_locked;
        }
        self.caps_down = pressed;
    }

    fn post(&self, event: &ffi::Owned, usage: Option<u16>) {
        ffi::set_field(event, ffi::FIELD_USER_DATA, INJECT_MARK);
        let next = compose_flags(ffi::event_flags(event.as_ptr()), usage, self.flags());
        ffi::set_flags(event, next);
        ffi::post(event);
    }

    fn move_to(&self, pos: CGPoint) {
        let (kind, button) = if self.buttons & 0b1 != 0 {
            (ffi::LEFT_DRAGGED, 0)
        } else if self.buttons & 0b10 != 0 {
            (ffi::RIGHT_DRAGGED, 1)
        } else if self.buttons != 0 {
            (ffi::OTHER_DRAGGED, 2)
        } else {
            (ffi::MOUSE_MOVED, 0)
        };
        if let Some(e) = ffi::mouse_event(self.source.as_ref(), kind, pos, button) {
            self.post(&e, None);
        }
    }
}

impl InputInjector for MacInjector {
    fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
        let (ox, oy, w, h) = rect_of(display);
        let pos = CGPoint {
            x: ox + f64::from(x) / 65535.0 * (w - 1.0),
            y: oy + f64::from(y) / 65535.0 * (h - 1.0),
        };
        self.last_pos = Some((Instant::now(), pos));
        self.move_to(pos);
    }

    fn pointer_relative(&mut self, dx: i32, dy: i32) {
        let cur = self.current_pos();
        let to = CGPoint {
            x: cur.x + f64::from(dx),
            y: cur.y + f64::from(dy),
        };
        let clamped = clamp_to_displays(cur, to);
        self.last_pos = Some((Instant::now(), clamped));
        self.move_to(clamped);
    }

    fn button(&mut self, button: u8, pressed: bool) {
        if !(1..=5).contains(&button) {
            return;
        }
        let bit = 1u8 << (button - 1);
        if pressed == (self.buttons & bit != 0) {
            return;
        }
        let pos = self.current_pos();
        self.last_pos = Some((Instant::now(), pos));
        let (kind, cg_button) = match (button, pressed) {
            (1, true) => (ffi::LEFT_DOWN, 0),
            (1, false) => (ffi::LEFT_UP, 0),
            (2, true) => (ffi::RIGHT_DOWN, 1),
            (2, false) => (ffi::RIGHT_UP, 1),
            (b, true) => (ffi::OTHER_DOWN, u32::from(b) - 1),
            (b, false) => (ffi::OTHER_UP, u32::from(b) - 1),
        };
        // 双击：同一按钮在短时间内、位置接近时累加点击次数。
        let clicks = if pressed {
            let n = match self.last_click {
                Some((b, at, p, n))
                    if b == button
                        && at.elapsed() < DOUBLE_CLICK
                        && (p.x - pos.x).abs() < DOUBLE_CLICK_DISTANCE
                        && (p.y - pos.y).abs() < DOUBLE_CLICK_DISTANCE =>
                {
                    n + 1
                }
                _ => 1,
            };
            self.last_click = Some((button, Instant::now(), pos, n));
            n
        } else {
            self.last_click.map_or(1, |(_, _, _, n)| n)
        };
        if let Some(e) = ffi::mouse_event(self.source.as_ref(), kind, pos, cg_button) {
            ffi::set_field(&e, ffi::FIELD_CLICK_STATE, clicks);
            if button > 2 {
                ffi::set_field(&e, ffi::FIELD_BUTTON_NUMBER, i64::from(cg_button));
            }
            if pressed {
                self.buttons |= bit;
            } else {
                self.buttons &= !bit;
            }
            self.post(&e, None);
        }
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        if let Some(e) = ffi::scroll_event(self.source.as_ref(), dy, dx) {
            self.post(&e, None);
        }
    }

    fn key(&mut self, usage: u16, pressed: bool) {
        let Some(code) = hid_to_mac(usage) else {
            return;
        };
        let is_modifier = MODIFIERS.iter().any(|(u, _, _)| *u == usage);
        if usage == CAPS_LOCK {
            self.track_caps_lock(pressed);
        } else if is_modifier {
            if pressed {
                if !self.modifiers.contains(&usage) {
                    self.modifiers.push(usage);
                }
            } else {
                self.modifiers.retain(|u| *u != usage);
            }
        }
        if let Some(e) = ffi::keyboard_event(self.source.as_ref(), code, pressed) {
            if is_modifier || usage == CAPS_LOCK {
                // macOS 修饰键必须以 kCGEventFlagsChanged 投递，否则 WindowServer / 输入法可能残留粘连修饰位。
                ffi::set_type(&e, ffi::FLAGS_CHANGED);
            }
            self.post(&e, Some(usage));
        }
    }
}

impl Drop for MacInjector {
    /// 兜底：注入器被丢弃时松开仍按住的按钮和修饰键（rf-core 的账本已负责常规释放）。
    fn drop(&mut self) {
        for b in 1..=5u8 {
            if self.buttons & (1 << (b - 1)) != 0 {
                self.button(b, false);
            }
        }
        for usage in self.modifiers.clone() {
            self.key(usage, false);
        }
        if self.caps_locked {
            self.caps_locked = false;
            self.key(CAPS_LOCK, false);
        }
    }
}

struct TapState {
    handler: CaptureHandler,
    port: ffi::CFMachPortRef,
}

fn mask(kinds: &[u32]) -> u64 {
    kinds.iter().fold(0, |m, k| m | (1u64 << k))
}

/// 由 `CGEventFlags` 判断指定修饰键当前是否处于按下状态。
///
/// 兼容只置通用标志位而不置左右设备位的外接/蓝牙键盘：若同族左右设备位均未置位，则回退检查通用位。
fn modifier_pressed(usage: u16, flags: u64) -> Option<bool> {
    let &(_, device, generic) = MODIFIERS.iter().find(|(u, _, _)| *u == usage)?;
    let family_device_mask = MODIFIERS
        .iter()
        .filter(|(_, _, g)| *g == generic)
        .fold(0u64, |acc, (_, d, _)| acc | d);
    Some(if flags & family_device_mask != 0 {
        flags & device != 0
    } else {
        flags & generic != 0
    })
}

fn translate(kind: u32, event: CGEventRef) -> Option<CapturedInput> {
    match kind {
        ffi::MOUSE_MOVED | ffi::LEFT_DRAGGED | ffi::RIGHT_DRAGGED | ffi::OTHER_DRAGGED => {
            let p = ffi::event_location(event);
            let mut dx = ffi::event_field(event, ffi::FIELD_DELTA_X) as i32;
            let mut dy = ffi::event_field(event, ffi::FIELD_DELTA_Y) as i32;
            if mono_ms() < WARP_SUPPRESS_UNTIL_MS.load(Ordering::Acquire)
                && (dx.abs() > 200 || dy.abs() > 200)
            {
                dx = 0;
                dy = 0;
            }
            Some(CapturedInput::PointerMove { x: p.x, y: p.y, dx, dy })
        }
        ffi::LEFT_DOWN | ffi::LEFT_UP => Some(CapturedInput::Button {
            button: 1,
            pressed: kind == ffi::LEFT_DOWN,
        }),
        ffi::RIGHT_DOWN | ffi::RIGHT_UP => Some(CapturedInput::Button {
            button: 2,
            pressed: kind == ffi::RIGHT_DOWN,
        }),
        ffi::OTHER_DOWN | ffi::OTHER_UP => {
            let n = ffi::event_field(event, ffi::FIELD_BUTTON_NUMBER);
            let button = match n {
                2 => 3,
                3 => 4,
                4 => 5,
                _ => return None,
            };
            Some(CapturedInput::Button {
                button,
                pressed: kind == ffi::OTHER_DOWN,
            })
        }
        ffi::SCROLL_WHEEL => Some(CapturedInput::Wheel {
            dx: ffi::event_field(event, ffi::FIELD_SCROLL_POINT_DELTA_2) as i32,
            dy: ffi::event_field(event, ffi::FIELD_SCROLL_POINT_DELTA_1) as i32,
        }),
        ffi::KEY_DOWN | ffi::KEY_UP => {
            let code = ffi::event_field(event, ffi::FIELD_KEYCODE) as u16;
            mac_to_hid(code).map(|usage| CapturedInput::Key {
                usage,
                pressed: kind == ffi::KEY_DOWN,
            })
        }
        ffi::FLAGS_CHANGED => {
            let code = ffi::event_field(event, ffi::FIELD_KEYCODE) as u16;
            let usage = mac_to_hid(code)?;
            if usage == CAPS_LOCK {
                // macOS 每次切换锁定状态只发一次 FlagsChanged。转发为一对 HID 事件。
                return Some(CapturedInput::Key { usage, pressed: true });
            }
            let flags = ffi::event_flags(event);
            let pressed = modifier_pressed(usage, flags)?;
            Some(CapturedInput::Key { usage, pressed })
        }
        _ => None,
    }
}

fn is_pointer_motion(kind: u32) -> bool {
    matches!(
        kind,
        ffi::MOUSE_MOVED | ffi::LEFT_DRAGGED | ffi::RIGHT_DRAGGED | ffi::OTHER_DRAGGED
    )
}

fn pointer_drifted(pos: CGPoint, park: CGPoint) -> bool {
    (pos.x - park.x).abs() > 1.5 || (pos.y - park.y).abs() > 1.5
}

fn repin_frozen_cursor_if_drifted(pos: CGPoint) {
    let Some(park) = cached_park_point() else {
        return;
    };
    if !pointer_drifted(pos, park) {
        return;
    }
    let now = mono_ms();
    if now.saturating_sub(LAST_REPIN_MS.load(Ordering::Relaxed)) < 4 {
        return;
    }
    LAST_REPIN_MS.store(now, Ordering::Relaxed);
    suppress_warp_window(40);
    // 先把漂移光标钉回安全停泊点，再重新解绑鼠标与光标（同时清除 250ms 本地事件抑制窗口）。
    let _ = ffi::warp(park);
    let _ = ffi::associate_mouse(false);
}

extern "C" fn tap_callback(
    _proxy: *mut c_void,
    kind: u32,
    event: CGEventRef,
    user: *mut c_void,
) -> CGEventRef {
    if user.is_null() || event.is_null() {
        return event;
    }
    // SAFETY: user 指向 run_capture 线程栈上存活的 TapState，回调只在该线程的 run loop 中调用。
    let state = unsafe { &mut *user.cast::<TapState>() };
    if kind == ffi::TAP_DISABLED_BY_TIMEOUT || kind == ffi::TAP_DISABLED_BY_USER {
        // 系统因回调超时等原因禁用了拦截：立即重新启用；若正处于远端控制态，先钉回停泊点再重新解绑光标并吞掉事件。
        ffi::tap_enable(state.port, true);
        if FROZEN.load(Ordering::Acquire) {
            if let Some(park) = cached_park_point() {
                suppress_warp_window(40);
                let _ = ffi::warp(park);
            }
            let _ = ffi::associate_mouse(false);
            return std::ptr::null_mut();
        }
        return event;
    }
    if ffi::event_field(event, ffi::FIELD_USER_DATA) == INJECT_MARK {
        return event;
    }
    let was_frozen = FROZEN.load(Ordering::Acquire);
    let event_pos = is_pointer_motion(kind).then(|| ffi::event_location(event));
    let Some(input) = translate(kind, event) else {
        return if was_frozen {
            if let Some(pos) = event_pos {
                repin_frozen_cursor_if_drifted(pos);
            }
            std::ptr::null_mut()
        } else {
            event
        };
    };
    // panic 不能跨越 FFI 边界展开：冻结态吞掉以防泄漏到本机，非冻结态放行。
    let verdict = catch_unwind(AssertUnwindSafe(|| {
        let caps_toggle = kind == ffi::FLAGS_CHANGED
            && matches!(input, CapturedInput::Key { usage: CAPS_LOCK, .. });
        let verdict = (state.handler)(input);
        if caps_toggle {
            (state.handler)(CapturedInput::Key { usage: CAPS_LOCK, pressed: false });
        }
        verdict
    }))
    .unwrap_or_else(|_| frozen_fallback_verdict());
    let still_frozen = FROZEN.load(Ordering::Acquire);
    if verdict == CaptureVerdict::Swallow || (was_frozen && still_frozen) {
        if was_frozen && still_frozen && let Some(pos) = event_pos {
            repin_frozen_cursor_if_drifted(pos);
        }
        std::ptr::null_mut()
    } else {
        event
    }
}

/// 正在运行的全局捕获。丢弃时停止 run loop 并等待线程结束。
pub(crate) struct MacCapture {
    run_loop: usize,
    thread: Option<JoinHandle<()>>,
}

impl InputCapture for MacCapture {}

impl Drop for MacCapture {
    fn drop(&mut self) {
        FROZEN.store(false, Ordering::SeqCst);
        clear_active_tap_port();
        if CURSOR_HIDDEN.swap(false, Ordering::SeqCst) {
            ffi::set_cursor_hidden(false);
        }
        let _ = ffi::associate_mouse(true);
        ffi::run_loop_stop(self.run_loop as ffi::CFRunLoopRef);
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_millis(250);
            while !t.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

pub(crate) fn start_capture(handler: CaptureHandler) -> Result<MacCapture, PlatformError> {
    if !ffi::accessibility_trusted() {
        return Err(PlatformError::PermissionDenied(
            rf_platform_api::Permission::Accessibility,
        ));
    }
    // 在进入事件拦截前预热停泊点缓存，确保首次越边冻结零 WindowServer IPC 阻塞。
    let _ = refresh_park_point();
    let (tx, rx) = mpsc::channel::<Result<usize, PlatformError>>();
    let thread = thread::Builder::new()
        .name("rf-mac-event-tap".to_owned())
        .spawn(move || {
            let mut state = Box::new(TapState {
                handler,
                port: std::ptr::null_mut(),
            });
            let kinds = [
                ffi::MOUSE_MOVED,
                ffi::LEFT_DRAGGED,
                ffi::RIGHT_DRAGGED,
                ffi::OTHER_DRAGGED,
                ffi::LEFT_DOWN,
                ffi::LEFT_UP,
                ffi::RIGHT_DOWN,
                ffi::RIGHT_UP,
                ffi::OTHER_DOWN,
                ffi::OTHER_UP,
                ffi::SCROLL_WHEEL,
                ffi::KEY_DOWN,
                ffi::KEY_UP,
                ffi::FLAGS_CHANGED,
            ];
            let user: *mut TapState = &mut *state;
            let port = ffi::tap_create(mask(&kinds), tap_callback, user.cast());
            if port.is_null() {
                let _ = tx.send(Err(PlatformError::Failed(
                    "无法创建全局事件拦截（检查“辅助功能”与“输入监控”权限）".to_owned(),
                )));
                return;
            }
            state.port = port;
            ffi::run_tap(
                port,
                |rl| {
                    if !rl.is_null() {
                        let mut guard = ACTIVE_TAP_PORT
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = port as usize;
                    }
                    let _ = tx.send(Ok(rl as usize));
                },
                clear_active_tap_port,
            );
            drop(state);
        })
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(run_loop)) => Ok(MacCapture {
            run_loop,
            thread: Some(thread),
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err(PlatformError::Failed("事件拦截线程未就绪".to_owned())),
    }
}

pub(crate) fn warp(x: f64, y: f64) -> Result<(), PlatformError> {
    suppress_warp_window(100);
    if ffi::warp(CGPoint { x, y }) {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法移动光标".to_owned()))
    }
}

pub(crate) fn update_park_point_from_displays(displays: &[(u32, ffi::CGRect, bool)]) -> CGPoint {
    let rect = displays
        .iter()
        .map(|(_, r, _)| *r)
        .max_by(|a, b| {
            let ar = a.origin.x + a.size.width;
            let br = b.origin.x + b.size.width;
            let ab = a.origin.y + a.size.height;
            let bb = b.origin.y + b.size.height;
            ar.total_cmp(&br).then_with(|| ab.total_cmp(&bb))
        })
        .unwrap_or_else(ffi::main_display_bounds);
    // 停泊在最右侧屏幕的「右边缘垂直中点」：
    // 1. macOS 箭头光标热点在左上角，贴最右像素即可把整个箭头主体藏到屏外；
    // 2. 彻底避开顶部菜单栏、底部程序坞与四角触发角（尤其是 macOS Sequoia 默认的右下角「快速备忘录」触发角），
    //    防止系统 WindowServer 因触碰 Dock/触发角而强制恢复光标关联。
    let pt = CGPoint {
        x: rect.origin.x + (rect.size.width - 1.0).max(0.0),
        y: rect.origin.y + (rect.size.height * 0.5).floor().max(0.0),
    };
    PARK_X_BITS.store(pt.x.to_bits(), Ordering::Release);
    PARK_Y_BITS.store(pt.y.to_bits(), Ordering::Release);
    HAS_PARK_POINT.store(true, Ordering::Release);
    pt
}

fn cached_park_point() -> Option<CGPoint> {
    if !HAS_PARK_POINT.load(Ordering::Acquire) {
        return None;
    }
    Some(CGPoint {
        x: f64::from_bits(PARK_X_BITS.load(Ordering::Acquire)),
        y: f64::from_bits(PARK_Y_BITS.load(Ordering::Acquire)),
    })
}

fn refresh_park_point() -> CGPoint {
    let displays = ffi::active_displays();
    update_park_point_from_displays(&displays)
}

fn hidden_park_point() -> CGPoint {
    cached_park_point().unwrap_or_else(refresh_park_point)
}

pub(crate) fn freeze(frozen: bool) -> Result<(), PlatformError> {
    FROZEN.store(frozen, Ordering::SeqCst);
    suppress_warp_window(100);
    if frozen {
        ensure_tap_enabled();
        let park = hidden_park_point();
        // 关键顺序：必须先 warp 到安全停泊点，再调用 CGAssociateMouseAndMouseCursorPosition(false)。
        // 反向调用会在 macOS 14/15 上干扰光标解绑状态并留下 250ms 本地事件抑制窗口。
        let _ = ffi::warp(park);
        if ffi::associate_mouse(false) {
            if !CURSOR_HIDDEN.swap(true, Ordering::SeqCst) {
                ffi::set_cursor_hidden(true);
            }
            Ok(())
        } else {
            Err(PlatformError::Failed("无法冻结光标".to_owned()))
        }
    } else {
        let ok = ffi::associate_mouse(true);
        if CURSOR_HIDDEN.swap(false, Ordering::SeqCst) {
            ffi::set_cursor_hidden(false);
        }
        if ok {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法解冻光标".to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_pressed_supports_apple_and_generic_only_keyboards() {
        // 标准 Apple 键盘：区分左/右 Shift 设备位。
        assert_eq!(modifier_pressed(0xE1, 0x0002_0002), Some(true));
        assert_eq!(modifier_pressed(0xE5, 0x0002_0002), Some(false));
        assert_eq!(modifier_pressed(0xE5, 0x0002_0004), Some(true));
        assert_eq!(modifier_pressed(0xE1, 0), Some(false));
        // 部分外接/蓝牙键盘：只置通用 Shift/Cmd 标志位，未置左右设备位。
        assert_eq!(modifier_pressed(0xE1, 0x0002_0000), Some(true));
        assert_eq!(modifier_pressed(0xE3, 0x0010_0000), Some(true));
        assert_eq!(modifier_pressed(0xE3, 0), Some(false));
    }

    #[test]
    fn hid_event_source_and_modifier_flags_work() {
        let mut inj = MacInjector::default();
        assert!(inj.source.is_some());
        assert_eq!(inj.flags(), 0);
        // 即使系统原始事件标志缺失 NON_COALESCED_FLAG 或残留旧修饰位，compose_flags 都会清理并补齐。
        let composed = compose_flags(0x0010_0008, None, inj.flags());
        assert_eq!(composed & ALL_MODIFIER_FLAGS, 0);
        assert_ne!(composed & NON_COALESCED_FLAG, 0);
        if let Some(ev) = ffi::keyboard_event(inj.source.as_ref(), 0x0E, true) {
            let next = compose_flags(ffi::event_flags(ev.as_ptr()), Some(0x08), inj.flags());
            ffi::set_flags(&ev, next);
            assert_ne!(ffi::event_flags(ev.as_ptr()) & NON_COALESCED_FLAG, 0);
            assert_eq!(ffi::event_flags(ev.as_ptr()) & ALL_MODIFIER_FLAGS, 0);
        }
        inj.modifiers.push(0xE3);
        assert_eq!(inj.flags(), 0x0010_0008);
        assert_eq!(inj.flags() & !ALL_MODIFIER_FLAGS, 0);
        inj.modifiers.clear();
    }

    #[test]
    fn remote_letters_do_not_inherit_fn_from_hid_state() {
        let source = ffi::hid_event_source();
        // 模拟方向键之后 HID 源仍带 Fn，普通字母不能变成地球仪快捷键（Fn+E 打开表情面板）。
        for letter in b"mouxie" {
            let usage = 0x04 + u16::from(letter - b'a');
            let code = hid_to_mac(usage).unwrap();
            for down in [true, false] {
                let ev = ffi::keyboard_event(source.as_ref(), code, down).unwrap();
                let stale = ffi::event_flags(ev.as_ptr()) | KEY_SPECIFIC_FLAGS;
                ffi::set_flags(&ev, compose_flags(stale, Some(usage), 0));
                assert_eq!(
                    ffi::event_flags(ev.as_ptr()) & KEY_SPECIFIC_FLAGS,
                    0,
                    "HID {usage:#x}"
                );
            }
        }
    }

    #[test]
    fn captured_caps_lock_sends_a_complete_tap_for_each_toggle() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut tap = TapState {
            handler: Box::new(move |input| {
                if let CapturedInput::Key { usage, pressed } = input {
                    tx.send((usage, pressed)).unwrap();
                }
                CaptureVerdict::Swallow
            }),
            port: std::ptr::null_mut(),
        };
        for flags in [CAPS_LOCK_FLAG, 0] {
            let event = ffi::keyboard_event(None, 0x39, true).unwrap();
            ffi::set_flags(&event, flags);
            let result = tap_callback(
                std::ptr::null_mut(),
                ffi::FLAGS_CHANGED,
                event.as_ptr(),
                std::ptr::from_mut(&mut tap).cast(),
            );
            assert!(result.is_null());
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                [(CAPS_LOCK, true), (CAPS_LOCK, false)]
            );
        }
    }

    #[test]
    fn caps_lock_toggles_once_per_press_and_preserves_other_modifiers() {
        let mut inj = MacInjector::default();
        inj.modifiers.push(0xE1);
        for pressed in [true, true, false] {
            inj.track_caps_lock(pressed);
            assert_eq!(inj.flags(), CAPS_LOCK_FLAG | 0x0002_0002);
            let flags = compose_flags(SECONDARY_FN_FLAG, Some(0x08), inj.flags());
            assert_eq!(flags, CAPS_LOCK_FLAG | 0x0002_0002 | NON_COALESCED_FLAG);
        }
        inj.track_caps_lock(true);
        inj.track_caps_lock(false);
        assert_eq!(inj.flags(), 0x0002_0002);
        inj.modifiers.clear();
    }

    #[test]
    fn every_mapped_key_isolated_from_local_modifiers() {
        for usage in (4..=0xE7).filter(|u| hid_to_mac(*u).is_some()) {
            for remote in [0, 0x0002_0002, 0x0010_0008, 0x0008_0040, 0x0004_2000] {
                let flags =
                    compose_flags(ALL_MODIFIER_FLAGS | KEY_SPECIFIC_FLAGS, Some(usage), remote);
                assert_eq!(flags & ALL_MODIFIER_FLAGS, remote, "usage {usage:#x}");
                if !matches!(usage, 0x3A..=0x53 | 0x68..=0x6F) {
                    assert_eq!(flags & SECONDARY_FN_FLAG, 0, "usage {usage:#x}");
                }
            }
        }
    }

    #[test]
    fn only_intrinsic_key_flags_survive_alongside_remote_modifiers() {
        let shift = 0x0002_0002; // 左 Shift
        for (usage, allowed) in [
            (Some(0x3A), SECONDARY_FN_FLAG), // F1
            (Some(0x49), SECONDARY_FN_FLAG | HELP_FLAG),
            (Some(0x50), SECONDARY_FN_FLAG | NUMERIC_PAD_FLAG),
            (Some(0x59), NUMERIC_PAD_FLAG),
            (Some(0x08), 0), // E
            (Some(0xE1), 0), // FlagsChanged
            (None, 0),       // 鼠标、滚轮
        ] {
            let expected = shift | NON_COALESCED_FLAG;
            assert_eq!(compose_flags(0, usage, shift), expected);
            assert_eq!(
                compose_flags(KEY_SPECIFIC_FLAGS | ALL_MODIFIER_FLAGS, usage, shift),
                expected | allowed
            );
        }
    }

    #[test]
    fn frozen_fallback_verdict_and_park_point_cache() {
        let prev = FROZEN.swap(false, Ordering::SeqCst);
        assert_eq!(frozen_fallback_verdict(), CaptureVerdict::Pass);
        FROZEN.store(true, Ordering::SeqCst);
        assert_eq!(frozen_fallback_verdict(), CaptureVerdict::Swallow);
        FROZEN.store(prev, Ordering::SeqCst);

        let displays = [
            (
                1,
                ffi::CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: ffi::CGSize {
                        width: 1920.0,
                        height: 1080.0,
                    },
                },
                true,
            ),
            (
                2,
                ffi::CGRect {
                    origin: CGPoint { x: 1920.0, y: 0.0 },
                    size: ffi::CGSize {
                        width: 2560.0,
                        height: 1440.0,
                    },
                },
                false,
            ),
        ];
        let pt = update_park_point_from_displays(&displays);
        // 停泊在最右侧显示器的右边缘垂直中点，彻底避开顶部菜单栏、底部程序坞与四角触发角。
        assert_eq!(pt, CGPoint { x: 4479.0, y: 720.0 });
        assert_eq!(hidden_park_point(), CGPoint { x: 4479.0, y: 720.0 });
        assert!(!pointer_drifted(CGPoint { x: 4479.0, y: 720.0 }, pt));
        assert!(!pointer_drifted(CGPoint { x: 4478.0, y: 721.0 }, pt));
        assert!(pointer_drifted(CGPoint { x: 4470.0, y: 720.0 }, pt));
        assert!(pointer_drifted(CGPoint { x: 4479.0, y: 710.0 }, pt));
    }
}
