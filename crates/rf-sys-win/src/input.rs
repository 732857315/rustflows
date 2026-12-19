//! 键鼠注入（SendInput）与全局键鼠捕获（低级钩子）。
//!
//! - 按键用扫描码注入，对应物理键位，与本机键盘布局无关；
//! - 注入的事件带有标记，本机的全局捕获会忽略它们，避免回环；
//! - 捕获在独立线程中安装 `WH_MOUSE_LL` 与 `WH_KEYBOARD_LL` 钩子并运行消息循环；
//!   回调拦截鼠标移动时系统光标不动，位移按“钩子报告的位置 − 当前光标位置”计算；
//! - 安全桌面（锁屏、UAC 确认框）切换时，无窗口的 SYSTEM 服务 worker 线程会在 `SendInput`
//!   返回 `ERROR_ACCESS_DENIED` 时限频同步到当前输入桌面并重试；普通权限进程仍受 UIPI 限制。

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::{
    CaptureHandler, CaptureVerdict, CapturedInput, InputCapture, InputInjector, PlatformError,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_PAUSE,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetCursorPos, GetMessageW, HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    RegisterClassW, SPI_GETMOUSESPEED, SetCursorPos, SetTimer, SetWindowsHookExW,
    SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_APP, WM_INPUT, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, XBUTTON1, XBUTTON2,
};

use crate::convert::{hwheel_from_windows, wheel_from_windows, wheel_to_windows};
use crate::display::{cached_layout, ensure_dpi_aware, layout};
use crate::keymap::{
    HID_PAUSE, HookKeyAction, KbdCoalescer, MouseHookWatchdog, ScanCode, hid_to_scan,
    hook_key_to_hid, raw_key_to_hid,
};

/// 本程序注入事件的标记（`dwExtraInfo`）。
const INJECT_MARK: usize = 0x5246_4C57; // "RFLW"
/// `RAWMOUSE.usFlags` 绝对坐标标志位。
const RAW_MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;
/// `RAWMOUSE.usButtonFlags` 按键松开位（用于极少数 `WH_MOUSE_LL` 丢包时的松键防粘连兜底）。
const RI_MOUSE_LEFT_BUTTON_UP: u16 = 0x0002;
const RI_MOUSE_RIGHT_BUTTON_UP: u16 = 0x0008;
const RI_MOUSE_MIDDLE_BUTTON_UP: u16 = 0x0020;
const RI_MOUSE_BUTTON_4_UP: u16 = 0x0080;
const RI_MOUSE_BUTTON_5_UP: u16 = 0x0200;
/// 正在向远端转发输入。
static FROZEN: AtomicBool = AtomicBool::new(false);
/// 已成功收到硬件/触控板 Raw Input 相对位移：冻结时直接由 `WM_INPUT` 驱动相对位移，
/// `WH_MOUSE_LL` 只需吞掉本机光标移动，完全无需 `SetCursorPos` 停泊，根除回弹/瞬移。
static RAW_INPUT_SEEN: AtomicBool = AtomicBool::new(false);
/// 最近一次收到相对硬件 Raw Input 鼠标位移的时间戳（毫秒），用于检测切到触控板/绝对指针时的平滑降级。
static LAST_RAW_MOUSE_MS: AtomicU64 = AtomicU64::new(0);
/// 最近一次本程序调用 `SetCursorPos` 后的抑制截止时间（毫秒），屏蔽合成 `WM_MOUSEMOVE` 假位移。
static WARP_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// 最近一次本程序调用 `SendInput` 的时间戳（毫秒），用于过滤 `hDevice == null` 的自身回声。
static LAST_SELF_INJECT_MS: AtomicU64 = AtomicU64::new(0);
/// 当前全局钩子线程编号（用于在 Windows 静默卸载低级钩子后按需重新挂载）。
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// 最近一次 `WH_MOUSE_LL` 收到系统回调的时间戳（毫秒）。
static LAST_MOUSE_HOOK_MS: AtomicU64 = AtomicU64::new(0);
/// 最近一次 `WH_KEYBOARD_LL` 收到系统回调的时间戳（毫秒）。
static LAST_KBD_HOOK_MS: AtomicU64 = AtomicU64::new(0);
/// 最近一次请求重挂全部/键盘钩子的时间戳（毫秒，独立冷却，避免互相压制）。
static LAST_MOUSE_REARM_MS: AtomicU64 = AtomicU64::new(0);
static LAST_KBD_REARM_MS: AtomicU64 = AtomicU64::new(0);
const REARM_COOLDOWN_MS: u64 = 1_000;
/// 待钩子线程在顶层消息循环中异步执行的 `SetCursorPos` 目标坐标（避免在业务互斥锁或重入钩子内同步调 Win32）。
static HAS_PENDING_CURSOR: AtomicBool = AtomicBool::new(false);
static PENDING_CURSOR_X: AtomicI32 = AtomicI32::new(0);
static PENDING_CURSOR_Y: AtomicI32 = AtomicI32::new(0);
/// 冻结期间记录的物理停泊坐标：若管理员前台窗口（UIPI）或系统掉钩导致本机光标漂移，Raw Input 立即将其钉回并触发钩子自愈。
static HAS_PARK_CURSOR: AtomicBool = AtomicBool::new(false);
static PARK_CURSOR_X: AtomicI32 = AtomicI32::new(0);
static PARK_CURSOR_Y: AtomicI32 = AtomicI32::new(0);
static LAST_DRIFT_REPIN_MS: AtomicU64 = AtomicU64::new(0);
/// 通知钩子线程无缝重挂 `WH_KEYBOARD_LL` 的私有线程消息。
const WM_REARM_KBD_HOOK: u32 = WM_APP + 1;
/// 通知钩子线程异步执行 `SetCursorPos`（零锁、零跨线程同步消息）。
const WM_SET_CURSOR_POS: u32 = WM_APP + 2;
/// 回到本机时清理未到期 Raw Input 键盘去重队列与定时器（纯本线程操作，绝不调用跨线程窗口激活）。
const WM_CLEAR_KBD: u32 = WM_APP + 3;
/// 若 `WH_MOUSE_LL` 也被系统静默移除，同时无缝重挂鼠标与键盘低级钩子。
const WM_REARM_ALL_HOOKS: u32 = WM_APP + 4;
/// Raw Input 键盘 15ms 去重兜底定时器编号。
const TIMER_RAW_KBD: usize = 1;
/// 连续相对注入时沿用软件追踪坐标的窗口，规避 `SendInput` 异步导致 `GetCursorPos` 读旧值漂移。
const TRACKED_POS_TTL: Duration = Duration::from_millis(250);
/// `SendInput` 因桌面切换返回 `ERROR_ACCESS_DENIED` 时，尝试同步输入桌面的最小间隔。
const DESKTOP_SYNC_COOLDOWN: Duration = Duration::from_millis(500);

fn mono_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let start = EPOCH.get_or_init(Instant::now);
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn suppress_warp_window(ms: u64) {
    WARP_SUPPRESS_UNTIL_MS.store(mono_ms().saturating_add(ms), Ordering::SeqCst);
}

fn request_rearm_hook(slot: &AtomicU64, msg: u32, now: u64) {
    let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
    if tid == 0 {
        return;
    }
    let prev = slot.load(Ordering::Relaxed);
    if (prev == 0 || now.saturating_sub(prev) >= REARM_COOLDOWN_MS)
        && slot
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        // SAFETY: tid 为当前存活的钩子线程编号。
        unsafe { PostThreadMessageW(tid, msg, 0, 0) };
    }
}

fn request_rearm_all_hooks(now: u64) {
    request_rearm_hook(&LAST_MOUSE_REARM_MS, WM_REARM_ALL_HOOKS, now);
}

fn request_rearm_kbd_hook(now: u64) {
    request_rearm_hook(&LAST_KBD_REARM_MS, WM_REARM_KBD_HOOK, now);
}

/// 读取 Windows 系统鼠标速度设置（1..=20，默认 10 对应 1.0x）以校准 Raw Input 硬件位移手感。
/// 启动钩子线程前预热并缓存 30 秒，避免高频 `WM_INPUT` 反复调用 `SystemParametersInfoW`。
fn windows_mouse_gain() -> f64 {
    static CACHE: Mutex<Option<(Instant, f64)>> = Mutex::new(None);
    let frozen = FROZEN.load(Ordering::Acquire);
    let Ok(cached) = CACHE.try_lock().map(|g| *g) else {
        return 1.0;
    };
    if let Some((at, gain)) = cached
        && (frozen || at.elapsed() < Duration::from_secs(30))
    {
        return gain;
    }
    // 远端控制期间绝不在高频 WM_INPUT 回调中同步调用 SystemParametersInfoW，避免拖慢钩子线程。
    if frozen {
        return 1.0;
    }
    let mut speed: u32 = 10;
    // SAFETY: SPI_GETMOUSESPEED 写入单个 u32，指针有效。
    let ok = unsafe { SystemParametersInfoW(SPI_GETMOUSESPEED, 0, (&raw mut speed).cast(), 0) };
    let gain = if ok == 0 {
        1.0
    } else {
        match speed.clamp(1, 20) {
            1 => 1.0 / 32.0,
            2 => 1.0 / 16.0,
            3 => 1.0 / 4.0,
            4 => 0.5,
            5 => 0.625,
            6 => 0.75,
            7 => 0.875,
            8 => 0.9375,
            9 => 0.96875,
            10 => 1.0,
            11 => 1.15,
            12 => 1.3,
            13 => 1.5,
            14 => 1.7,
            15 => 1.9,
            16 => 2.1,
            17 => 2.35,
            18 => 2.6,
            19 => 3.0,
            _ => 3.5,
        }
    };
    if let Ok(mut guard) = CACHE.try_lock() {
        *guard = Some((Instant::now(), gain));
    }
    gain
}

fn send(inputs: &[INPUT]) -> Result<(), (u32, u32)> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: inputs 是有效的 INPUT 数组，长度与结构大小如实传入。
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent == inputs.len() as u32 {
        Ok(())
    } else {
        // SAFETY: 读取本线程最近一次 Win32 错误码。
        Err((sent, unsafe { GetLastError() }))
    }
}

fn format_inject_error(code: u32) -> String {
    if code == ERROR_ACCESS_DENIED || code == 0 {
        "Windows 拦截了远端键鼠注入（UIPI 权限隔离或安全软件限制）：请以「管理员身份运行」RustFlows，或将前景窗口切回普通权限窗口".to_owned()
    } else {
        format!("Windows 键鼠注入被拒绝（SendInput 错误码 {code}）")
    }
}

fn mouse(flags: u32, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                // 滚轮量与 X 按钮编号按有符号数解释。
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MARK,
            },
        },
    }
}

fn keyboard(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MARK,
            },
        },
    }
}

fn cursor() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: p 是有效的输出参数。
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

/// Windows 注入器。
#[derive(Debug, Default)]
pub(crate) struct WinInjector {
    /// 已按住的按钮（位 0..=4 对应按钮 1..=5）。
    buttons: u8,
    /// 已按住的键（HID usage）。
    keys: Vec<u16>,
    /// 最近一次被系统拦截的注入错误（成功后自动清空）。
    last_err: Option<String>,
    /// 虚拟追踪的物理亚像素坐标：避免连续 `PointerRelative` 读到尚未生效的 `GetCursorPos` 旧值或丢失 DPI 小数部分。
    last_pos: Option<(Instant, f64, f64)>,
    /// 最近一次尝试同步输入桌面的时间（用于限频，避免在持有 GUI 窗口或受 UIPI 拦截的线程上高频调用）。
    last_desktop_sync: Option<Instant>,
}

impl WinInjector {
    pub(crate) fn new() -> Self {
        ensure_dpi_aware();
        Self::default()
    }

    fn try_sync_input_desktop(&mut self) -> bool {
        if self
            .last_desktop_sync
            .is_some_and(|t| t.elapsed() < DESKTOP_SYNC_COOLDOWN)
        {
            return false;
        }
        self.last_desktop_sync = Some(Instant::now());
        crate::service::sync_thread_to_input_desktop()
    }

    fn send_checked(&mut self, inputs: &[INPUT]) -> bool {
        LAST_SELF_INJECT_MS.store(mono_ms(), Ordering::SeqCst);
        let result = match send(inputs) {
            Ok(()) => Ok(()),
            Err((0, ERROR_ACCESS_DENIED)) if self.try_sync_input_desktop() => {
                LAST_SELF_INJECT_MS.store(mono_ms(), Ordering::SeqCst);
                send(inputs)
            }
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => {
                self.last_err = None;
                true
            }
            Err((_, code)) => {
                self.last_err = Some(format_inject_error(code));
                false
            }
        }
    }

    fn move_physical(&mut self, x: i32, y: i32) {
        let (nx, ny) = layout().normalize(x, y);
        let ok = self.send_checked(&[mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            nx,
            ny,
            0,
        )]);
        if !ok {
            // SendInput 被系统或安全软件拦截时，尝试 SetCursorPos 兜底移动指针，同时保留报错提示。
            // SAFETY: 物理屏幕坐标。
            let _ = unsafe { SetCursorPos(x, y) };
        }
    }
}

impl InputInjector for WinInjector {
    fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
        let l = layout();
        let Some(m) = l.monitor(display) else {
            return;
        };
        let fx = f64::from(m.x) + f64::from(x) / 65535.0 * f64::from(m.width - 1);
        let fy = f64::from(m.y) + f64::from(y) / 65535.0 * f64::from(m.height - 1);
        self.last_pos = Some((Instant::now(), fx, fy));
        self.move_physical(fx.round() as i32, fy.round() as i32);
    }

    fn pointer_relative(&mut self, dx: i32, dy: i32) {
        let l = layout();
        let now = Instant::now();
        let (from_fx, from_fy) = match self.last_pos {
            Some((at, x, y)) if now.duration_since(at) <= TRACKED_POS_TTL => (x, y),
            _ => {
                let (cx, cy) = cursor();
                (f64::from(cx), f64::from(cy))
            }
        };
        let from_px = (from_fx.round() as i32, from_fy.round() as i32);
        // 线上位移是逻辑点，按光标所在显示器的缩放换算成物理像素，保留亚像素精度避免长距离漂移。
        let scale = l.scale_at(from_px.0, from_px.1);
        let raw_tx = from_fx + f64::from(dx) * scale;
        let raw_ty = from_fy + f64::from(dy) * scale;
        let target_px = (raw_tx.round() as i32, raw_ty.round() as i32);
        let (cx, cy) = l.clamp_physical(from_px, target_px);
        let tracked_x = if cx == target_px.0 { raw_tx } else { f64::from(cx) };
        let tracked_y = if cy == target_px.1 { raw_ty } else { f64::from(cy) };
        self.last_pos = Some((now, tracked_x, tracked_y));
        self.move_physical(cx, cy);
    }

    fn button(&mut self, button: u8, pressed: bool) {
        if !(1..=5).contains(&button) {
            return;
        }
        let bit = 1u8 << (button - 1);
        if pressed == (self.buttons & bit != 0) {
            return;
        }
        let (flags, data) = match (button, pressed) {
            (1, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (1, false) => (MOUSEEVENTF_LEFTUP, 0),
            (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (3, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (3, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (4, true) => (MOUSEEVENTF_XDOWN, i32::from(XBUTTON1)),
            (4, false) => (MOUSEEVENTF_XUP, i32::from(XBUTTON1)),
            (_, true) => (MOUSEEVENTF_XDOWN, i32::from(XBUTTON2)),
            (_, false) => (MOUSEEVENTF_XUP, i32::from(XBUTTON2)),
        };
        let _ = self.send_checked(&[mouse(flags, 0, 0, data)]);
        self.buttons ^= bit;
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        let (h, v) = wheel_to_windows(dx, dy);
        let mut inputs = Vec::with_capacity(2);
        if v != 0 {
            inputs.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, v));
        }
        if h != 0 {
            inputs.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, h));
        }
        let _ = self.send_checked(&inputs);
    }

    fn key(&mut self, usage: u16, pressed: bool) {
        let up = if pressed { 0 } else { KEYEVENTF_KEYUP };
        let input = if usage == HID_PAUSE {
            keyboard(VK_PAUSE, 0, up)
        } else if let Some(ScanCode { code, extended }) = hid_to_scan(usage) {
            let ext = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
            keyboard(0, code, KEYEVENTF_SCANCODE | ext | up)
        } else {
            return;
        };
        let ok = self.send_checked(&[input]);
        if pressed {
            if ok && !self.keys.contains(&usage) {
                self.keys.push(usage);
            }
        } else {
            self.keys.retain(|k| *k != usage);
        }
    }

    fn last_error(&self) -> Option<String> {
        self.last_err.clone()
    }
}

impl Drop for WinInjector {
    /// 兜底：注入器被丢弃时松开仍按住的按钮和键（rf-core 的账本已负责常规释放）。
    fn drop(&mut self) {
        for b in 1..=5u8 {
            if self.buttons & (1 << (b - 1)) != 0 {
                self.button(b, false);
            }
        }
        for usage in self.keys.clone() {
            self.key(usage, false);
        }
    }
}

/// 捕获线程中的状态（与回调分离，调用上层回调时不持有 `RefCell` 借用，避免重入漏键）。
struct HookState {
    /// `WH_MOUSE_LL` 换算成逻辑点后不足一点的位移，留到下次累加。
    hook_rest: (f64, f64),
    /// `WM_INPUT` Raw Input 独立的亚像素累加器，避免与 `WH_MOUSE_LL` 相互污染。
    raw_rest: (f64, f64),
    /// `WH_KEYBOARD_LL` 与 `WM_INPUT` 键盘协同去重与 UIPI 兜底器。
    kbd: KbdCoalescer,
    /// `WH_MOUSE_LL` 活跃移动掉钩检测器（避免在远端打字空闲后误拆重挂钩子）。
    mouse_watchdog: MouseHookWatchdog,
    /// 冻结期间连续收到 `WH_MOUSE_LL` 位移而无相对 `WM_INPUT` 的计数（用于触控板/绝对指针自动无缝接管）。
    hook_moves_without_raw: u32,
}

thread_local! {
    static HANDLER: RefCell<Option<CaptureHandler>> = const { RefCell::new(None) };
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

fn dispatch(input: CapturedInput) -> CaptureVerdict {
    HANDLER.with(|h| {
        // 回调与 HookState 分离，避免读取 Raw Input / 键盘去重器状态时发生借用冲突；
        // 若极端情况下系统重入本回调，冻结态仍吞掉事件以防漏键，非冻结态放行。
        let Ok(mut guard) = h.try_borrow_mut() else {
            return if FROZEN.load(Ordering::Acquire) {
                CaptureVerdict::Swallow
            } else {
                CaptureVerdict::Pass
            };
        };
        let Some(handler) = guard.as_mut() else {
            return CaptureVerdict::Pass;
        };
        // 回调由上层提供；它 panic 时冻结态吞掉以防泄漏到本机，非冻结态放行，不能让 panic 穿过系统回调。
        catch_unwind(AssertUnwindSafe(|| (handler)(input))).unwrap_or_else(|_| {
            if FROZEN.load(Ordering::Acquire) {
                CaptureVerdict::Swallow
            } else {
                CaptureVerdict::Pass
            }
        })
    })
}

fn pointer_move(x: i32, y: i32) -> CapturedInput {
    // 钩子在系统移动光标之前调用：此时的光标位置就是上一个位置。
    let from = cursor();
    let l = cached_layout();
    let (lx, ly) = l.to_logical(x, y, from);
    let scale = l.scale_at(from.0, from.1);
    let mut fx = f64::from(x - from.0) / scale;
    let mut fy = f64::from(y - from.1) / scale;
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(st) = s.as_mut()
        {
            fx += st.hook_rest.0;
            fy += st.hook_rest.1;
            st.hook_rest = (fx - fx.trunc(), fy - fy.trunc());
        }
    });
    CapturedInput::PointerMove {
        x: lx,
        y: ly,
        dx: fx.trunc() as i32,
        dy: fy.trunc() as i32,
    }
}

fn translate_mouse(message: u32, info: &MSLLHOOKSTRUCT) -> Option<CapturedInput> {
    let high = (info.mouseData >> 16) as u16;
    let button = |button, pressed| Some(CapturedInput::Button { button, pressed });
    match message {
        WM_MOUSEMOVE => Some(pointer_move(info.pt.x, info.pt.y)),
        WM_LBUTTONDOWN => button(1, true),
        WM_LBUTTONUP => button(1, false),
        WM_RBUTTONDOWN => button(2, true),
        WM_RBUTTONUP => button(2, false),
        WM_MBUTTONDOWN => button(3, true),
        WM_MBUTTONUP => button(3, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let b = if high == XBUTTON1 { 4 } else { 5 };
            button(b, message == WM_XBUTTONDOWN)
        }
        WM_MOUSEWHEEL => Some(CapturedInput::Wheel {
            dx: 0,
            dy: wheel_from_windows(high as i16),
        }),
        WM_MOUSEHWHEEL => Some(CapturedInput::Wheel {
            dx: hwheel_from_windows(high as i16),
            dy: 0,
        }),
        _ => None,
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let now = mono_ms();
        LAST_MOUSE_HOOK_MS.store(now, Ordering::Relaxed);
        STATE.with(|s| {
            if let Ok(mut g) = s.try_borrow_mut()
                && let Some(st) = g.as_mut()
            {
                st.mouse_watchdog.on_hook_alive();
            }
        });
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 MSLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const MSLLHOOKSTRUCT) };
        if info.dwExtraInfo != INJECT_MARK {
            if wparam as u32 == WM_MOUSEMOVE {
                if FROZEN.load(Ordering::Acquire) && RAW_INPUT_SEEN.load(Ordering::Acquire) {
                    // 若用户从物理鼠标切换到不产出相对 Raw Input 的精密触控板/虚拟指针，
                    // 连续多次收到 WH_MOUSE_LL 位移而 120ms 内无相对 WM_INPUT，则自动降级回 WH_MOUSE_LL 驱动，避免远端光标停摆。
                    let fallback_to_hook = STATE.with(|s| {
                        s.try_borrow_mut()
                            .ok()
                            .and_then(|mut g| {
                                g.as_mut().map(|st| {
                                    st.hook_moves_without_raw =
                                        st.hook_moves_without_raw.saturating_add(1);
                                    st.hook_moves_without_raw > 4
                                        && now.saturating_sub(
                                            LAST_RAW_MOUSE_MS.load(Ordering::Acquire),
                                        ) > 120
                                })
                            })
                            .unwrap_or(false)
                    });
                    if !fallback_to_hook {
                        // 正常情况下由 Raw Input（WM_INPUT）提供真实未钳位硬件位移；钩子只负责定住本机光标。
                        return 1;
                    }
                    RAW_INPUT_SEEN.store(false, Ordering::Release);
                    // 降级回 WH_MOUSE_LL 相对位移模式：若光标此前隐身停在右下角，移到主屏中心保证四向移动空间。
                    if let Some((px, py)) = cached_layout().primary_center() {
                        PARK_CURSOR_X.store(px, Ordering::Release);
                        PARK_CURSOR_Y.store(py, Ordering::Release);
                        HAS_PARK_CURSOR.store(true, Ordering::Release);
                        let _ = schedule_cursor_pos(px, py, 40);
                    }
                }
                if now < WARP_SUPPRESS_UNTIL_MS.load(Ordering::Acquire) {
                    STATE.with(|s| {
                        if let Ok(mut s) = s.try_borrow_mut()
                            && let Some(st) = s.as_mut()
                        {
                            st.hook_rest = (0.0, 0.0);
                            st.raw_rest = (0.0, 0.0);
                        }
                    });
                    if FROZEN.load(Ordering::Acquire) {
                        return 1;
                    }
                    // SAFETY: 原样放行 SetCursorPos 产生的同步移动，避免误算巨幅假位移。
                    return unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) };
                }
            }
            let was_frozen = FROZEN.load(Ordering::Acquire);
            if let Some(input) = translate_mouse(wparam as u32, &info) {
                if dispatch(input) == CaptureVerdict::Swallow
                    || (was_frozen && FROZEN.load(Ordering::Acquire))
                {
                    return 1;
                }
            } else if was_frozen || FROZEN.load(Ordering::Acquire) {
                // 远端控制期间同时拦截未映射的鼠标消息，防止本机窗口响应额外事件。
                return 1;
            }
        }
    }
    // SAFETY: 原样交给下一个钩子。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let now = mono_ms();
        LAST_KBD_HOOK_MS.store(now, Ordering::Relaxed);
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 KBDLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const KBDLLHOOKSTRUCT) };
        if info.dwExtraInfo != INJECT_MARK {
            let frozen = FROZEN.load(Ordering::Acquire);
            let usage =
                hook_key_to_hid(info.vkCode, info.scanCode, info.flags & LLKHF_EXTENDED != 0);
            if let Some(usage) = usage {
                let pressed = info.flags & LLKHF_UP == 0;
                let action = STATE.with(|s| {
                    s.try_borrow_mut()
                        .ok()
                        .and_then(|mut g| {
                            g.as_mut().map(|st| st.kbd.on_hook(now, usage, pressed, frozen))
                        })
                        .unwrap_or(HookKeyAction::Dispatch)
                });
                match action {
                    HookKeyAction::SwallowDuplicate => return 1,
                    HookKeyAction::Dispatch => {
                        if dispatch(CapturedInput::Key { usage, pressed })
                            == CaptureVerdict::Swallow
                        {
                            return 1;
                        }
                    }
                }
            } else if frozen {
                // 远端控制期间同时拦截未映射的合成前缀键（如 AltGr 假左 Ctrl、NumLock 假扩展 Shift），
                // 防止本机 Windows 残留半套修饰键或泄漏输入。
                return 1;
            }
        }
    }
    // SAFETY: 原样交给下一个钩子。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// 正在进行的全局捕获。丢弃即卸载钩子并结束线程。
pub(crate) struct WinCapture {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl InputCapture for WinCapture {}

impl Drop for WinCapture {
    fn drop(&mut self) {
        // 立即解除冻结标志，避免在等待钩子线程退出（最长 400ms）期间继续吞掉本机键鼠输入。
        FROZEN.store(false, Ordering::SeqCst);
        HAS_PARK_CURSOR.store(false, Ordering::Release);
        let Some(t) = self.thread.take() else {
            return;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
        loop {
            // SAFETY: thread_id 是捕获线程的编号，该线程已建立消息队列；重复投递防模态循环丢消息。
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
            if t.is_finished() {
                let _ = t.join();
                return;
            }
            if std::time::Instant::now() >= deadline {
                FROZEN.store(false, Ordering::SeqCst);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// 通过原始输入（`WM_INPUT`）处理鼠标硬件位移与键盘 UIPI/掉钩兜底：
///
/// 1. 鼠标（`RIM_TYPEMOUSE`）：冻结期间直接以硬件 `lLastX / lLastY` 驱动远端指针，彻底根除跨屏瞬移；
///    在本机时仅在贴到虚拟桌面外缘且继续外推的轴上补发位移；
/// 2. 键盘（`RIM_TYPEKEYBOARD`）：仅在冻结期间生效；正常情况下由 `WH_KEYBOARD_LL` 0ms 拦截并抵消，
///    若 `WH_KEYBOARD_LL` 因管理员前台窗口（UIPI）、系统菜单或系统静默移除而未触发，15ms 后自动兜底转发，
///    确保越边后的第一时间键盘即可控制远端设备。
fn handle_raw_input(hwnd: HWND, lparam: LPARAM) {
    let mut raw = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let handle = lparam as HRAWINPUT;
    // SAFETY: `raw` 与 `size` 均指向本栈帧有效缓冲区，大小如实传入。
    let got = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            (&mut raw as *mut RAWINPUT).cast(),
            &mut size,
            header_size,
        )
    };
    if got == u32::MAX {
        return;
    }
    // 忽略本程序刚调用 SendInput 触发的合成 Raw Input 回声（hDevice 为空），
    // 同时保留笔记本 Precision Touchpad（同样可能 hDevice 为空但并非由本程序刚注入）。
    if raw.header.hDevice.is_null()
        && mono_ms().saturating_sub(LAST_SELF_INJECT_MS.load(Ordering::Acquire)) < 30
    {
        return;
    }
    if raw.header.dwType == RIM_TYPEKEYBOARD {
        if !FROZEN.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: 已检查 `raw.header.dwType == RIM_TYPEKEYBOARD`，读取 `keyboard` 联合体字段合法。
        let kbd = unsafe { raw.data.keyboard };
        let Some((usage, pressed)) = raw_key_to_hid(kbd.MakeCode, kbd.Flags, kbd.VKey) else {
            return;
        };
        let now = mono_ms();
        let need_timer = STATE.with(|s| {
            s.try_borrow_mut()
                .ok()
                .and_then(|mut g| g.as_mut().map(|st| st.kbd.on_raw(now, usage, pressed)))
                .unwrap_or(false)
        });
        if need_timer {
            // SAFETY: hwnd 是本线程的 Raw Input 消息窗口，定时器超时后触发 WM_TIMER 检查兜底。
            unsafe { SetTimer(hwnd, TIMER_RAW_KBD, KbdCoalescer::FALLBACK_DELAY_MS as u32, None) };
        }
        return;
    }
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: 已检查 `raw.header.dwType == RIM_TYPEMOUSE`，读取 `mouse` 联合体字段合法。
    let mouse = unsafe { raw.data.mouse };
    let now = mono_ms();
    let frozen = FROZEN.load(Ordering::Acquire);
    // 若 WH_MOUSE_LL 短时失联导致按键松开丢失，通过 Raw Input 松键标志兜底释放，杜绝拖拽卡死或无法越边返回。
    // SAFETY: `Anonymous` 联合体中读取 `usButtonFlags`（始终有效，与 `ulButtons` 同位宽）。
    let btn_flags = unsafe { mouse.Anonymous.Anonymous.usButtonFlags };
    if frozen
        && btn_flags != 0
        && now.saturating_sub(LAST_MOUSE_HOOK_MS.load(Ordering::Relaxed)) > 80
    {
        request_rearm_all_hooks(now);
        for (mask, btn) in [
            (RI_MOUSE_LEFT_BUTTON_UP, 1u8),
            (RI_MOUSE_RIGHT_BUTTON_UP, 2u8),
            (RI_MOUSE_MIDDLE_BUTTON_UP, 3u8),
            (RI_MOUSE_BUTTON_4_UP, 4u8),
            (RI_MOUSE_BUTTON_5_UP, 5u8),
        ] {
            if btn_flags & mask != 0 {
                let _ = dispatch(CapturedInput::Button {
                    button: btn,
                    pressed: false,
                });
            }
        }
    }
    if (mouse.usFlags & RAW_MOUSE_MOVE_ABSOLUTE) != 0 {
        RAW_INPUT_SEEN.store(false, Ordering::Release);
        return;
    }
    let (mut raw_dx, mut raw_dy) = (mouse.lLastX, mouse.lLastY);
    if raw_dx == 0 && raw_dy == 0 {
        return;
    }
    RAW_INPUT_SEEN.store(true, Ordering::Release);
    LAST_RAW_MOUSE_MS.store(now, Ordering::Release);
    // 仅在持续活跃鼠标移动 ≥ 100ms 且期间 WH_MOUSE_LL 一次未响应时才判定真正掉钩并重挂，
    // 绝不因在远端点击打字空闲而误拆重挂鼠标/键盘钩子。
    let last_mouse_hook = LAST_MOUSE_HOOK_MS.load(Ordering::Relaxed);
    let need_rearm_all = STATE.with(|s| {
        s.try_borrow_mut()
            .ok()
            .and_then(|mut g| {
                g.as_mut().map(|st| {
                    st.hook_moves_without_raw = 0;
                    st.mouse_watchdog.on_raw_mouse(now, last_mouse_hook)
                })
            })
            .unwrap_or(false)
    });
    if need_rearm_all {
        request_rearm_all_hooks(now);
    }

    if !frozen
        && (HAS_PENDING_CURSOR.load(Ordering::Acquire)
            || now < WARP_SUPPRESS_UNTIL_MS.load(Ordering::Acquire))
    {
        // 回到本机后的异步光标归位尚未落地期间忽略外推判定，防止残留旧坐标把光标立刻反弹回远端。
        return;
    }
    let from = cursor();
    if frozen
        && HAS_PARK_CURSOR.load(Ordering::Acquire)
        && !HAS_PENDING_CURSOR.load(Ordering::Acquire)
    {
        let px = PARK_CURSOR_X.load(Ordering::Acquire);
        let py = PARK_CURSOR_Y.load(Ordering::Acquire);
        if (from.0 - px).abs() > 2 || (from.1 - py).abs() > 2 {
            // WH_MOUSE_LL 未能拦截本机移动（例如前台为管理员权限窗口受 UIPI 隔离或钩子被系统静默摘除）：
            // 立即在钩子线程顶层把本机光标钉回隐藏停泊角，并请求低级钩子自愈重挂，绝不让本机光标跟着满屏移动。
            if now.saturating_sub(LAST_DRIFT_REPIN_MS.load(Ordering::Relaxed)) >= 8 {
                LAST_DRIFT_REPIN_MS.store(now, Ordering::Relaxed);
                suppress_warp_window(40);
                // SAFETY: 在钩子线程窗口过程中将漂移光标钉回已知有效物理坐标。
                let _ = unsafe { SetCursorPos(px, py) };
            }
            request_rearm_all_hooks(now);
        }
    }
    let l = cached_layout();
    if !frozen {
        let (cx, cy) = l.clamped_edge_axes(from.0, from.1, raw_dx, raw_dy);
        if !cx {
            raw_dx = 0;
        }
        if !cy {
            raw_dy = 0;
        }
        if raw_dx == 0 && raw_dy == 0 {
            return;
        }
    }
    let (lx, ly) = l.to_logical(from.0, from.1, from);
    let scale = l.scale_at(from.0, from.1);
    let gain = windows_mouse_gain();
    let mut fx = f64::from(raw_dx) * gain / scale;
    let mut fy = f64::from(raw_dy) * gain / scale;
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(st) = s.as_mut()
        {
            fx += st.raw_rest.0;
            fy += st.raw_rest.1;
            st.raw_rest = (fx - fx.trunc(), fy - fy.trunc());
        }
    });
    let dx = fx.trunc() as i32;
    let dy = fy.trunc() as i32;
    if dx != 0 || dy != 0 {
        let _ = dispatch(CapturedInput::PointerMove {
            x: lx,
            y: ly,
            dx,
            dy,
        });
    }
}

fn flush_raw_keyboard_fallback(hwnd: HWND) {
    let now = mono_ms();
    let (expired, still_pending) = STATE.with(|s| {
        s.try_borrow_mut()
            .ok()
            .and_then(|mut g| {
                g.as_mut().map(|st| {
                    let list = st.kbd.flush_expired(now);
                    (list, st.kbd.has_pending())
                })
            })
            .unwrap_or_else(|| (Vec::new(), false))
    });
    if !still_pending {
        // SAFETY: hwnd 是本线程的 Raw Input 窗口，无待定项时立即关闭定时器避免空转。
        unsafe { KillTimer(hwnd, TIMER_RAW_KBD) };
    }
    if expired.is_empty() || !FROZEN.load(Ordering::Acquire) {
        return;
    }
    for (usage, pressed) in expired {
        let _ = dispatch(CapturedInput::Key { usage, pressed });
    }
    // 既然触发了 Raw Input 键盘兜底，说明 WH_KEYBOARD_LL 未响应：独立冷却请求重挂钩子以恢复完整拦截。
    request_rearm_kbd_hook(now);
}

unsafe extern "system" fn raw_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        handle_raw_input(hwnd, lparam);
        return 0;
    }
    if msg == WM_TIMER && wparam == TIMER_RAW_KBD {
        flush_raw_keyboard_fallback(hwnd);
        return 0;
    }
    // SAFETY: 标准窗口默认消息分发，参数由系统回调传入。
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_raw_input_window(module: *mut core::ffi::c_void) -> Option<(HWND, Vec<u16>)> {
    // 唯一窗口类名（以 UTF-16 NUL 结尾）。
    let class_name: Vec<u16> = "RustFlowsRawInputSink\0".encode_utf16().collect();
    let wc = WNDCLASSW {
        lpfnWndProc: Some(raw_wnd_proc),
        hInstance: module,
        lpszClassName: class_name.as_ptr(),
        ..WNDCLASSW::default()
    };
    // SAFETY: `wc` 字段有效且 `class_name` 在本次注册调用期间有效。
    let _ = unsafe { RegisterClassW(&wc) };
    // SAFETY: 创建仅用于接收 `WM_INPUT` 的不可见消息窗口，调用结束后在同线程销毁。
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return None;
    }
    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: 0x01, // Generic Desktop Controls
            usUsage: 0x02,     // Mouse
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
        RAWINPUTDEVICE {
            usUsagePage: 0x01, // Generic Desktop Controls
            usUsage: 0x06,     // Keyboard（作为 WH_KEYBOARD_LL 被 UIPI/焦点拦截时的兜底通道）
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
    ];
    // SAFETY: `devices` 为有效的 2 元素数组，大小与结构定义一致。
    let ok = unsafe {
        RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            std::mem::size_of::<RAWINPUTDEVICE>() as u32,
        )
    };
    if ok == 0 {
        // 极端环境只允许单设备注册时回退仅注册鼠标。
        // SAFETY: `devices[0]` 为有效单元素。
        let fallback_ok = unsafe {
            RegisterRawInputDevices(
                devices.as_ptr(),
                1,
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        if fallback_ok == 0 {
            // SAFETY: `hwnd` 由上方 CreateWindowExW 成功创建。
            unsafe { DestroyWindow(hwnd) };
            return None;
        }
    }
    Some((hwnd, class_name))
}

fn hook_thread(handler: CaptureHandler, ready: &mpsc::Sender<Result<u32, PlatformError>>) {
    ensure_dpi_aware();
    // 启动钩子之前预热显示器缓存与鼠标速度缓存，确保钩子回调与 WM_INPUT 零系统枚举阻塞。
    let _ = layout();
    let _ = windows_mouse_gain();
    let mut msg = MSG::default();
    // SAFETY: 让本线程建立消息队列，之后 PostThreadMessageW 才能送达。
    unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
    HANDLER.with(|h| {
        *h.borrow_mut() = Some(handler);
    });
    STATE.with(|s| {
        *s.borrow_mut() = Some(HookState {
            hook_rest: (0.0, 0.0),
            raw_rest: (0.0, 0.0),
            kbd: KbdCoalescer::default(),
            mouse_watchdog: MouseHookWatchdog::default(),
            hook_moves_without_raw: 0,
        });
    });
    // SAFETY: 取本进程模块句柄，不增加引用计数。
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    let raw_sink = create_raw_input_window(module);
    // SAFETY: 回调是本模块中的函数；钩子在本线程卸载。
    let mut mouse_hook: HHOOK =
        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) };
    // SAFETY: 同上。
    let mut key_hook: HHOOK =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
    if mouse_hook.is_null() || key_hook.is_null() {
        for h in [mouse_hook, key_hook] {
            if !h.is_null() {
                // SAFETY: h 是本线程安装的钩子。
                unsafe { UnhookWindowsHookEx(h) };
            }
        }
        if let Some((hwnd, class_name)) = raw_sink {
            // SAFETY: hwnd 属于本线程。
            unsafe { DestroyWindow(hwnd) };
            // SAFETY: class_name 与注册时一致且窗口已销毁。
            unsafe { UnregisterClassW(class_name.as_ptr(), module) };
        }
        HANDLER.with(|h| h.borrow_mut().take());
        STATE.with(|s| s.borrow_mut().take());
        let _ = ready.send(Err(PlatformError::Failed("无法安装键鼠钩子".to_owned())));
        return;
    }
    // SAFETY: 无参数。
    let tid = unsafe { GetCurrentThreadId() };
    HOOK_THREAD_ID.store(tid, Ordering::Release);
    let now = mono_ms();
    LAST_MOUSE_HOOK_MS.store(now, Ordering::Relaxed);
    LAST_KBD_HOOK_MS.store(now, Ordering::Relaxed);
    let _ = ready.send(Ok(tid));
    // 低级钩子与 Raw Input（WM_INPUT）均在本线程的消息循环中分发；收到 WM_QUIT 时退出。
    // 严禁在本线程调用 AttachThreadInput / SetForegroundWindow / ShowWindow 等跨线程同步消息 API，
    // 否则与本进程 UI 线程或外部应用并发时会立即触发 Win32 死锁并导致系统移除 WH_KEYBOARD_LL。
    // SAFETY: msg 是有效的输出参数。
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.hwnd.is_null() && msg.message == WM_REARM_KBD_HOOK {
            // 若 Windows 因 UAC/安全桌面/短时卡顿静默移除了 WH_KEYBOARD_LL，先挂载新钩子再卸载旧句柄，零空窗自愈。
            // SAFETY: 回调是本模块中的函数，钩子归本线程管理。
            let fresh = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
            if !fresh.is_null() {
                // SAFETY: key_hook 是本线程此前挂载的钩子句柄。
                unsafe { UnhookWindowsHookEx(key_hook) };
                key_hook = fresh;
                LAST_KBD_HOOK_MS.store(mono_ms(), Ordering::Relaxed);
            }
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_REARM_ALL_HOOKS {
            // SAFETY: 回调是本模块中的函数，钩子归本线程管理。
            let fresh_mouse =
                unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) };
            if !fresh_mouse.is_null() {
                // SAFETY: mouse_hook 是本线程此前挂载的钩子句柄。
                unsafe { UnhookWindowsHookEx(mouse_hook) };
                mouse_hook = fresh_mouse;
                LAST_MOUSE_HOOK_MS.store(mono_ms(), Ordering::Relaxed);
            }
            // SAFETY: 回调是本模块中的函数，钩子归本线程管理。
            let fresh_key =
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
            if !fresh_key.is_null() {
                // SAFETY: key_hook 是本线程此前挂载的钩子句柄。
                unsafe { UnhookWindowsHookEx(key_hook) };
                key_hook = fresh_key;
                LAST_KBD_HOOK_MS.store(mono_ms(), Ordering::Relaxed);
            }
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_SET_CURSOR_POS {
            if HAS_PENDING_CURSOR.swap(false, Ordering::AcqRel) {
                let px = PENDING_CURSOR_X.load(Ordering::Acquire);
                let py = PENDING_CURSOR_Y.load(Ordering::Acquire);
                suppress_warp_window(80);
                STATE.with(|s| {
                    if let Ok(mut g) = s.try_borrow_mut()
                        && let Some(st) = g.as_mut()
                    {
                        st.hook_rest = (0.0, 0.0);
                        st.raw_rest = (0.0, 0.0);
                    }
                });
                // SAFETY: 在顶层消息循环（零锁、零借用）中执行物理坐标移动。
                let _ = unsafe { SetCursorPos(px, py) };
            }
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_CLEAR_KBD {
            STATE.with(|s| {
                if let Ok(mut g) = s.try_borrow_mut()
                    && let Some(st) = g.as_mut()
                {
                    st.kbd.clear();
                }
            });
            if let Some((raw_hwnd, _)) = &raw_sink {
                // SAFETY: raw_hwnd 属于本线程。
                unsafe { KillTimer(*raw_hwnd, TIMER_RAW_KBD) };
            }
            continue;
        }
        // SAFETY: msg 由 GetMessageW 填充。
        unsafe { TranslateMessage(&msg) };
        // SAFETY: msg 由 GetMessageW 填充。
        unsafe { DispatchMessageW(&msg) };
    }
    HOOK_THREAD_ID.store(0, Ordering::Release);
    HAS_PENDING_CURSOR.store(false, Ordering::Release);
    // SAFETY: 本线程安装的钩子。
    unsafe { UnhookWindowsHookEx(mouse_hook) };
    // SAFETY: 本线程安装的钩子。
    unsafe { UnhookWindowsHookEx(key_hook) };
    if let Some((hwnd, class_name)) = raw_sink {
        // SAFETY: hwnd 属于本线程。
        unsafe { DestroyWindow(hwnd) };
        // SAFETY: class_name 与注册时一致且窗口已销毁。
        unsafe { UnregisterClassW(class_name.as_ptr(), module) };
    }
    FROZEN.store(false, Ordering::SeqCst);
    HAS_PARK_CURSOR.store(false, Ordering::Release);
    RAW_INPUT_SEEN.store(false, Ordering::SeqCst);
    LAST_RAW_MOUSE_MS.store(0, Ordering::Release);
    HANDLER.with(|h| h.borrow_mut().take());
    STATE.with(|s| s.borrow_mut().take());
}

/// 开始全局捕获。
pub(crate) fn start_capture(handler: CaptureHandler) -> Result<WinCapture, PlatformError> {
    let (tx, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("rf-win-hooks".to_owned())
        .spawn(move || hook_thread(handler, &tx))
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(thread_id)) => Ok(WinCapture {
            thread_id,
            thread: Some(thread),
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err(PlatformError::Failed("键鼠钩子线程未就绪".to_owned())),
    }
}

fn schedule_cursor_pos(px: i32, py: i32, suppress_ms: u64) -> bool {
    suppress_warp_window(suppress_ms);
    let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
    if tid != 0 {
        PENDING_CURSOR_X.store(px, Ordering::Release);
        PENDING_CURSOR_Y.store(py, Ordering::Release);
        HAS_PENDING_CURSOR.store(true, Ordering::Release);
        // SAFETY: tid 为当前存活的钩子线程编号，异步投递绝不阻塞或重入业务锁。
        unsafe { PostThreadMessageW(tid, WM_SET_CURSOR_POS, 0, 0) != 0 }
    } else {
        // SAFETY: 无钩子线程运行时直接移动光标。
        unsafe { SetCursorPos(px, py) != 0 }
    }
}

/// 冻结/解冻指针：
/// - 物理鼠标已激活 Raw Input 时停泊在虚拟桌面最右下角 `hidden_park_corner()`，使 Windows 箭头光标本体完全落出画面外，
///   彻底根除无缝切屏和本地直控中的双鼠标；未见 Raw Input（触控板/绝对指针回退）时停泊在主屏中心以保留四向余量；
/// - 切回本机后由 `HAS_PENDING_CURSOR` 与 `WARP_SUPPRESS_UNTIL_MS` 严密防反弹，绝不会因停在角落而误弹回远端；
/// - 绝不在越边时盲目拆装 `WH_KEYBOARD_LL`（仅在 Raw Input 真实检测到漏键时才按需自愈）。
pub(crate) fn set_frozen(frozen: bool) -> Result<(), PlatformError> {
    let was_frozen = FROZEN.swap(frozen, Ordering::SeqCst);
    let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
    if frozen {
        if !was_frozen && tid != 0 {
            let now = mono_ms();
            if now.saturating_sub(LAST_MOUSE_HOOK_MS.load(Ordering::Relaxed)) > 250 {
                request_rearm_all_hooks(now);
            }
        }
        let layout = cached_layout();
        let park = if RAW_INPUT_SEEN.load(Ordering::Acquire) {
            layout.hidden_park_corner().or_else(|| layout.primary_center())
        } else {
            layout.primary_center()
        };
        if let Some((px, py)) = park {
            PARK_CURSOR_X.store(px, Ordering::Release);
            PARK_CURSOR_Y.store(py, Ordering::Release);
            HAS_PARK_CURSOR.store(true, Ordering::Release);
            let _ = schedule_cursor_pos(px, py, 80);
        }
    } else {
        HAS_PARK_CURSOR.store(false, Ordering::Release);
        if was_frozen && tid != 0 {
            // SAFETY: tid 为当前存活的钩子线程编号，仅清理本线程键盘待定队列与定时器。
            unsafe { PostThreadMessageW(tid, WM_CLEAR_KBD, 0, 0) };
        }
    }
    Ok(())
}

/// 把光标移到逻辑点，并短暂屏蔽 `SetCursorPos` 自身触发的合成 `WM_MOUSEMOVE` 假位移。
pub(crate) fn warp(x: f64, y: f64) -> Result<(), PlatformError> {
    let (px, py) = cached_layout().to_physical(x, y);
    if schedule_cursor_pos(px, py, 60) {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法移动光标".to_owned()))
    }
}

static LOCAL_KEYMAP_BITS: AtomicU8 = AtomicU8::new(0);
static LOCAL_KEYMAP_TID: AtomicU32 = AtomicU32::new(0);
static LOCAL_KEYMAP_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

thread_local! {
    static LOCAL_HELD: RefCell<std::collections::HashMap<u16, u16>> =
        RefCell::new(std::collections::HashMap::new());
}

fn inject_hid_scan(usage: u16, pressed: bool) {
    let Some(ScanCode { code, extended }) = hid_to_scan(usage) else {
        return;
    };
    let ext = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
    let up = if pressed { 0 } else { KEYEVENTF_KEYUP };
    let _ = send(&[keyboard(0, code, KEYEVENTF_SCANCODE | ext | up)]);
}

unsafe extern "system" fn local_keymap_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let swallow = catch_unwind(AssertUnwindSafe(|| {
        if code != HC_ACTION as i32
            || FROZEN.load(Ordering::Acquire)
            || crate::privacy::is_active()
        {
            return false;
        }
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 KBDLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const KBDLLHOOKSTRUCT) };
        if info.dwExtraInfo == INJECT_MARK || info.flags & LLKHF_INJECTED != 0 {
            return false;
        }
        let Some(usage) =
            hook_key_to_hid(info.vkCode, info.scanCode, info.flags & LLKHF_EXTENDED != 0)
        else {
            return false;
        };
        let pressed = info.flags & LLKHF_UP == 0;
        let spec =
            rf_platform_api::LocalKeymapSpec::from_bits(LOCAL_KEYMAP_BITS.load(Ordering::Acquire));
        if pressed {
            let existing = LOCAL_HELD.with(|m| m.borrow().get(&usage).copied());
            let dst = existing.unwrap_or_else(|| spec.map_hid(usage));
            if dst != usage {
                if FROZEN.load(Ordering::Acquire) {
                    return false;
                }
                if existing.is_none() {
                    LOCAL_HELD.with(|m| {
                        m.borrow_mut().insert(usage, dst);
                    });
                }
                inject_hid_scan(dst, true);
                return true;
            }
        } else if let Some(dst) = LOCAL_HELD.with(|m| m.borrow_mut().remove(&usage)) {
            if FROZEN.load(Ordering::Acquire) {
                return false;
            }
            inject_hid_scan(dst, false);
            return true;
        }
        false
    }))
    .unwrap_or(false);
    if swallow {
        return 1;
    }
    // SAFETY: 原样交给钩子链下一处理程序。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// 启用或停用 Windows 本机修饰键映射钩子（仅在 `!FROZEN` 本地操作时生效，退出时自动卸载并释放残留键）。
pub(crate) fn set_local_keymap(
    spec: rf_platform_api::LocalKeymapSpec,
) -> Result<(), PlatformError> {
    LOCAL_KEYMAP_BITS.store(spec.to_bits(), Ordering::Release);
    let mut guard = LOCAL_KEYMAP_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if spec.is_native() {
        let tid = LOCAL_KEYMAP_TID.swap(0, Ordering::AcqRel);
        if tid != 0 {
            // SAFETY: tid 为存活的本机键位钩子线程编号，通知其退出消息循环并卸载钩子。
            unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
        }
        if let Some(handle) = guard.take() {
            let deadline = Instant::now() + Duration::from_millis(300);
            loop {
                if tid != 0 {
                    // SAFETY: tid 为存活的本机键位钩子线程编号；重复投递防模态循环丢失 WM_QUIT。
                    unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
                }
                if handle.is_finished() {
                    let _ = handle.join();
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        return Ok(());
    }
    if guard.is_some() {
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("rf-win-local-keymap".to_owned())
        .spawn(move || {
            // SAFETY: 读取当前线程编号。
            let tid = unsafe { GetCurrentThreadId() };
            let mut msg = std::mem::MaybeUninit::<MSG>::zeroed();
            // SAFETY: 确保本线程消息队列已建立后再向主线程回报 tid。
            unsafe { PeekMessageW(msg.as_mut_ptr(), std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
            // SAFETY: 安装进程内 WH_KEYBOARD_LL 低级键盘钩子。
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(local_keymap_proc),
                    std::ptr::null_mut(),
                    0,
                )
            };
            if hook.is_null() {
                let _ = tx.send(Err("无法安装 Windows 本机键位钩子".to_owned()));
                return;
            }
            LOCAL_KEYMAP_TID.store(tid, Ordering::Release);
            let _ = tx.send(Ok(()));
            loop {
                // SAFETY: 阻塞读取本线程消息直到收到 WM_QUIT。
                let rc = unsafe { GetMessageW(msg.as_mut_ptr(), std::ptr::null_mut(), 0, 0) };
                if rc <= 0 {
                    break;
                }
            }
            LOCAL_KEYMAP_TID.store(0, Ordering::Release);
            // SAFETY: 卸载本线程安装的钩子。
            unsafe { UnhookWindowsHookEx(hook) };
            let leftovers: Vec<u16> =
                LOCAL_HELD.with(|m| m.borrow_mut().drain().map(|(_, dst)| dst).collect());
            for dst in leftovers {
                inject_hid_scan(dst, false);
            }
        })
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => {
            *guard = Some(handle);
            Ok(())
        }
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(PlatformError::Failed(e))
        }
        Err(_) => Err(PlatformError::Failed("本机键位钩子线程未能就绪".to_owned())),
    }
}
