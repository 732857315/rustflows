//! macOS 隐私黑屏防窥与解除控制自动熄屏。
//!
//! 四层零泄露防窥架构（兼容 Intel 与 Apple Silicon，退出/崩溃安全）：
//! 1. **遮蔽纯黑窗（`NSWindowSharingNone` + `CGShieldingWindowLevel`）**：
//!    - 覆盖全部物理显示器，层级高于菜单栏、Dock、通知中心、控制中心、Spotlight 与原生全屏 Space；
//!    - `NSWindowSharingNone` 使遮蔽窗对 `CGDisplayStream` 100% 隐身，远端采集画面依然清晰明亮，
//!      `ignoresMouseEvents = YES` 保证远端点击无阻穿透；
//! 2. **物理背光归零（`DisplayServicesSetBrightness(id, 0.0)`）**：
//!    - 笔记本内置屏与 Apple 显示器物理背光直接降至 0 尼特，同时保存原始亮度并在解除或退出时精确恢复；
//! 3. **256 级硬件伽马 LUT 归零（`CGSetDisplayTransferByTable`）**：
//!    - 纵深覆盖外接显示器，每 500ms 自动抵消夜览 / 原彩 / 唤醒导致的色彩表重置；
//! 4. **物理硬件光标隐藏（`CGSSetConnectionProperty("SetsCursorInBackground")` + `CGDisplayHideCursor`）**：
//!    - 彻底消除物理显示器上悬浮的白色硬件光标，同时 `screen.rs` 在远端帧上自动叠绘高清软件光标，
//!      实现“物理屏零光标、零窗口、零漏光，远端控制端 60 FPS 清晰可控”；
//! 5. **输入防篡改护盾（`CGEventTap`）**：
//!    - 仅拦截不带 `INJECT_MARK` 的本机物理键鼠输入，放行远端注入事件，保留 `Control+Option+Esc` 紧急解除。

use std::ffi::c_void;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rf_platform_api::PlatformError;

use crate::ffi::{self, CGEventRef};
use crate::icon;

/// 与 `input.rs` 中 `MacInjector` 注入事件一致的标记。
const INJECT_MARK: i64 = 0x5246_4C57;
/// macOS 虚拟键码：Escape 与左右 Control / Option。
const MAC_KEYCODE_ESCAPE: i64 = 53;
const MAC_KEYCODE_LCTRL: i64 = 59;
const MAC_KEYCODE_RCTRL: i64 = 62;
const MAC_KEYCODE_LOPT: i64 = 58;
const MAC_KEYCODE_ROPT: i64 = 61;
/// `kCGEventFlagMaskControl` / `kCGEventFlagMaskAlternate`。
const CTRL_FLAG: u64 = 0x0004_0000;
const OPT_FLAG: u64 = 0x0008_0000;
const CTRL_OPT_MASK: u64 = CTRL_FLAG | OPT_FLAG;

static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
static LOCAL_CTRL_DOWN: AtomicBool = AtomicBool::new(false);
static LOCAL_OPT_DOWN: AtomicBool = AtomicBool::new(false);
static PRIVACY_RUN_LOOP: AtomicUsize = AtomicUsize::new(0);
static PRIVACY_PORT: AtomicUsize = AtomicUsize::new(0);
static STOP_NOTIFY: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static SAVED_BRIGHTNESS: Mutex<Vec<(u32, f32)>> = Mutex::new(Vec::new());

struct PrivacyWorkers {
    keeper: JoinHandle<()>,
    tap: Option<JoinHandle<()>>,
}

static PRIVACY_WORKERS: Mutex<Option<PrivacyWorkers>> = Mutex::new(None);

fn mask(kinds: &[u32]) -> u64 {
    kinds.iter().fold(0, |m, k| m | (1u64 << k))
}

fn dim_backlights() -> bool {
    let displays = ffi::active_displays();
    let mut saved = SAVED_BRIGHTNESS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut any_ok = false;
    for (id, _, _) in displays {
        if !saved.iter().any(|(d, _)| *d == id)
            && let Some(orig) = ffi::display_get_brightness(id)
        {
            saved.push((id, orig));
        }
        if saved.iter().any(|(d, _)| *d == id) && ffi::display_set_brightness(id, 0.0) {
            any_ok = true;
        }
    }
    any_ok
}

fn restore_backlights() {
    let saved = {
        let mut guard = SAVED_BRIGHTNESS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *guard)
    };
    for (id, orig) in saved {
        let _ = ffi::display_set_brightness(id, orig);
    }
}

fn set_physical_cursor_hidden(hidden: bool) {
    if hidden {
        if !CURSOR_HIDDEN.swap(true, Ordering::AcqRel) {
            ffi::enable_background_cursor_control();
            ffi::set_cursor_hidden(true);
        }
    } else if CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
        ffi::set_cursor_hidden(false);
    }
}

fn restore_all_hardware_layers() {
    set_physical_cursor_hidden(false);
    let _ = ffi::set_displays_blackout(false);
    restore_backlights();
    icon::set_privacy_curtain_windows(false);
}

extern "C" fn privacy_tap_callback(
    _proxy: *mut c_void,
    kind: u32,
    event: CGEventRef,
    _user: *mut c_void,
) -> CGEventRef {
    if event.is_null() {
        return event;
    }
    if kind == ffi::TAP_DISABLED_BY_TIMEOUT || kind == ffi::TAP_DISABLED_BY_USER {
        let port = PRIVACY_PORT.load(Ordering::Acquire);
        if port != 0 && PRIVACY_ACTIVE.load(Ordering::Acquire) {
            ffi::tap_enable(port as ffi::CFMachPortRef, true);
        }
        return event;
    }
    if !PRIVACY_ACTIVE.load(Ordering::Acquire) {
        return event;
    }
    // 放行远端注入事件。
    if ffi::event_field(event, ffi::FIELD_USER_DATA) == INJECT_MARK {
        return event;
    }
    // 在拦截 FLAGS_CHANGED 前先同步底层物理 Control / Option 键态，
    // 防止会话事件被吞噬后后续 KEY_DOWN 丢失修饰标志导致 Control+Option+Esc 失效。
    if kind == ffi::FLAGS_CHANGED {
        let flags = ffi::event_flags(event) | ffi::hid_flags_state();
        let code = ffi::event_field(event, ffi::FIELD_KEYCODE);
        if code == MAC_KEYCODE_LCTRL || code == MAC_KEYCODE_RCTRL {
            LOCAL_CTRL_DOWN.store((flags & CTRL_FLAG) != 0, Ordering::Release);
        } else if code == MAC_KEYCODE_LOPT || code == MAC_KEYCODE_ROPT {
            LOCAL_OPT_DOWN.store((flags & OPT_FLAG) != 0, Ordering::Release);
        } else {
            LOCAL_CTRL_DOWN.store((flags & CTRL_FLAG) != 0, Ordering::Release);
            LOCAL_OPT_DOWN.store((flags & OPT_FLAG) != 0, Ordering::Release);
        }
        return std::ptr::null_mut();
    }
    // 本机紧急热键 Control+Option+Esc：立即解除隐私黑屏并恢复本机控制。
    if kind == ffi::KEY_DOWN && ffi::event_field(event, ffi::FIELD_KEYCODE) == MAC_KEYCODE_ESCAPE {
        let flags = ffi::event_flags(event) | ffi::hid_flags_state();
        let held = (flags & CTRL_OPT_MASK) == CTRL_OPT_MASK
            || (LOCAL_CTRL_DOWN.load(Ordering::Acquire) && LOCAL_OPT_DOWN.load(Ordering::Acquire));
        if held {
            trigger_stop_async();
            return std::ptr::null_mut();
        }
    }
    // 阻止旁人通过本机键鼠误触或攻击。
    std::ptr::null_mut()
}

fn trigger_stop_async() {
    PRIVACY_ACTIVE.store(false, Ordering::Release);
    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_OPT_DOWN.store(false, Ordering::Release);
    restore_all_hardware_layers();
    let rl = PRIVACY_RUN_LOOP.swap(0, Ordering::AcqRel);
    if rl != 0 {
        ffi::run_loop_stop(rl as ffi::CFRunLoopRef);
    }
    let (mu, cv) = &STOP_NOTIFY;
    let mut stopped = mu.lock().unwrap_or_else(PoisonError::into_inner);
    *stopped = true;
    cv.notify_all();
}

/// 开启或关闭 macOS 隐私黑屏防窥。
pub(crate) fn set_privacy_screen(enabled: bool) -> Result<(), PlatformError> {
    let mut guard = PRIVACY_WORKERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !enabled {
        trigger_stop_async();
        if let Some(workers) = guard.take() {
            let _ = workers.keeper.join();
            if let Some(t) = workers.tap {
                let _ = t.join();
            }
        }
        restore_all_hardware_layers();
        return Ok(());
    }
    if PRIVACY_ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    if let Some(workers) = guard.take() {
        let _ = workers.keeper.join();
        if let Some(t) = workers.tap {
            let _ = t.join();
        }
    }
    // 1. 先标记激活并挂起免采集纯黑遮蔽窗 + 物理背光归零 + 256 级零 LUT + 物理光标隐藏。
    PRIVACY_ACTIVE.store(true, Ordering::Release);
    icon::set_privacy_curtain_windows(true);
    let backlight_ok = dim_backlights();
    let lut_ok = ffi::set_displays_blackout(true);
    if !lut_ok && !backlight_ok {
        PRIVACY_ACTIVE.store(false, Ordering::Release);
        restore_all_hardware_layers();
        return Err(PlatformError::Failed(
            "无法将本机显示器切换为隐私黑屏".to_owned(),
        ));
    }
    set_physical_cursor_hidden(true);

    {
        let (mu, _) = &STOP_NOTIFY;
        let mut stopped = mu.lock().unwrap_or_else(PoisonError::into_inner);
        *stopped = false;
    }
    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_OPT_DOWN.store(false, Ordering::Release);

    // 守护线程：启动后于 150ms/350ms 快速补强（抵消紧随其后的唤醒动作重置色彩表与背光），
    // 随后每 500ms 维持零 LUT、零背光与全屏遮蔽窗（防止夜览、原彩、外接屏热插拔或环境光还原）。
    let keeper = thread::Builder::new()
        .name("rf-mac-privacy-lut".to_owned())
        .spawn(|| {
            let (mu, cv) = &STOP_NOTIFY;
            let mut stopped = mu.lock().unwrap_or_else(PoisonError::into_inner);
            let mut pulse = 0u8;
            while !*stopped && PRIVACY_ACTIVE.load(Ordering::Acquire) {
                let wait = match pulse {
                    0 => Duration::from_millis(150),
                    1 => Duration::from_millis(250),
                    _ => Duration::from_millis(500),
                };
                pulse = pulse.saturating_add(1);
                let (next, _) = cv
                    .wait_timeout(stopped, wait)
                    .unwrap_or_else(PoisonError::into_inner);
                stopped = next;
                if !*stopped && PRIVACY_ACTIVE.load(Ordering::Acquire) {
                    let _ = dim_backlights();
                    let _ = ffi::set_displays_blackout(true);
                    icon::set_privacy_curtain_windows(true);
                }
            }
            restore_all_hardware_layers();
        })
        .map_err(|e| {
            PRIVACY_ACTIVE.store(false, Ordering::Release);
            restore_all_hardware_layers();
            PlatformError::Failed(e.to_string())
        })?;

    // 具备辅助功能权限时同步挂载输入防篡改护盾，保留 Control+Option+Esc 紧急退出。
    let tap = if ffi::accessibility_trusted() {
        thread::Builder::new()
            .name("rf-mac-privacy-tap".to_owned())
            .spawn(|| {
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
                let port =
                    ffi::tap_create(mask(&kinds), privacy_tap_callback, std::ptr::null_mut());
                if port.is_null() {
                    return;
                }
                PRIVACY_PORT.store(port as usize, Ordering::Release);
                ffi::run_tap(
                    port,
                    |rl| {
                        PRIVACY_RUN_LOOP.store(rl as usize, Ordering::Release);
                        if !PRIVACY_ACTIVE.load(Ordering::Acquire) {
                            ffi::run_loop_stop(rl);
                        }
                    },
                    || {
                        PRIVACY_PORT.store(0, Ordering::Release);
                    },
                );
                PRIVACY_PORT.store(0, Ordering::Release);
                PRIVACY_RUN_LOOP.store(0, Ordering::Release);
            })
            .ok()
    } else {
        None
    };

    *guard = Some(PrivacyWorkers { keeper, tap });
    Ok(())
}

/// 查询隐私黑屏当前是否激活。
pub(crate) fn is_active() -> bool {
    PRIVACY_ACTIVE.load(Ordering::Acquire)
}

/// 物理硬件光标当前是否被隐私黑屏隐藏（开启时 `screen.rs` 自动在远端帧上叠绘高清软件光标）。
pub(crate) fn cursor_hidden() -> bool {
    CURSOR_HIDDEN.load(Ordering::Acquire)
}

/// 立即熄灭本机物理显示器（兼容 Intel 与 Apple Silicon，无需管理员权限）。
pub(crate) fn sleep_display() -> Result<(), PlatformError> {
    let status = Command::new("/usr/bin/pmset")
        .arg("displaysleepnow")
        .status()
        .map_err(|e| PlatformError::Failed(format!("无法调用 pmset 熄屏：{e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(PlatformError::Failed("熄灭 macOS 显示器失败".to_owned()))
    }
}

/// 唤醒已熄灭的物理显示器（非阻塞调用 `caffeinate -u -t 2` 声明用户活动，使远端画面立即恢复采集）。
pub(crate) fn wake_display() -> Result<(), PlatformError> {
    Command::new("/usr/bin/caffeinate")
        .args(["-u", "-t", "2"])
        .spawn()
        .map(|_| ())
        .map_err(|e| PlatformError::Failed(format!("无法调用 caffeinate 唤醒显示器：{e}")))
}
