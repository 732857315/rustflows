//! 键鼠注入（SendInput）与全局键鼠捕获（低级钩子）。
//!
//! - 按键用扫描码注入，对应物理键位，与本机键盘布局无关；
//! - 注入的事件带有标记，本机的全局捕获会忽略它们，避免回环；
//! - 捕获在独立线程中安装 `WH_MOUSE_LL` 与 `WH_KEYBOARD_LL` 钩子并运行消息循环；
//!   回调拦截鼠标移动时系统光标不动，位移按“钩子报告的位置 − 当前光标位置”计算；
//! - 已知限制（Windows 的安全设计）：普通权限的进程不能向以管理员身份运行的窗口注入输入，
//!   也不能作用于安全桌面（锁屏、UAC 确认框）。

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
    RIDEV_INPUTSINK, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetCursorPos, GetMessageW, HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
    LLKHF_UP, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW,
    SPI_GETMOUSESPEED, SetCursorPos, SetWindowsHookExW, SystemParametersInfoW, TranslateMessage,
    UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_INPUT,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
    XBUTTON1, XBUTTON2,
};

use crate::convert::{hwheel_from_windows, wheel_from_windows, wheel_to_windows};
use crate::display::{ensure_dpi_aware, layout};
use crate::keymap::{HID_PAUSE, ScanCode, hid_to_scan, hook_key_to_hid};

/// 本程序注入事件的标记（`dwExtraInfo`）。
const INJECT_MARK: usize = 0x5246_4C57; // "RFLW"
/// `RAWMOUSE.usFlags` 绝对坐标标志位。
const RAW_MOUSE_MOVE_ABSOLUTE: u16 = 0x0001;
/// 正在向远端转发输入。
static FROZEN: AtomicBool = AtomicBool::new(false);
/// 已成功收到硬件/触控板 Raw Input 相对位移：冻结时直接由 `WM_INPUT` 驱动相对位移，
/// `WH_MOUSE_LL` 只需吞掉本机光标移动，完全无需 `SetCursorPos` 停泊，根除回弹/瞬移。
static RAW_INPUT_SEEN: AtomicBool = AtomicBool::new(false);
/// 最近一次本程序调用 `SetCursorPos` 后的抑制截止时间（毫秒），屏蔽合成 `WM_MOUSEMOVE` 假位移。
static WARP_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// 最近一次本程序调用 `SendInput` 的时间戳（毫秒），用于过滤 `hDevice == null` 的自身回声。
static LAST_SELF_INJECT_MS: AtomicU64 = AtomicU64::new(0);
/// 当前全局钩子线程编号（用于在 Windows 静默卸载低级键盘钩子后按需重新挂载）。
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// 最近一次 `WH_KEYBOARD_LL` 收到系统回调的时间戳（毫秒）。
static LAST_KBD_HOOK_MS: AtomicU64 = AtomicU64::new(0);
/// 最近一次请求重挂键盘钩子的时间戳（毫秒），避免高频越边重复触发。
static LAST_REARM_MS: AtomicU64 = AtomicU64::new(0);
/// 通知钩子线程无缝重挂 `WH_KEYBOARD_LL` 的私有线程消息。
const WM_REARM_KBD_HOOK: u32 = WM_APP + 1;
/// 连续相对注入时沿用软件追踪坐标的窗口，规避 `SendInput` 异步导致 `GetCursorPos` 读旧值漂移。
const TRACKED_POS_TTL: Duration = Duration::from_millis(250);

fn mono_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let start = EPOCH.get_or_init(Instant::now);
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn suppress_warp_window(ms: u64) {
    WARP_SUPPRESS_UNTIL_MS.store(mono_ms().saturating_add(ms), Ordering::SeqCst);
}

/// 读取 Windows 系统鼠标速度设置（1..=20，默认 10 对应 1.0x）以校准 Raw Input 硬件位移手感。
/// 结果缓存 2 秒，避免高回报率鼠标（1000Hz）每次 `WM_INPUT` 都调用 `SystemParametersInfoW` 拖慢钩子线程。
fn windows_mouse_gain() -> f64 {
    static CACHE: Mutex<Option<(Instant, f64)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock()
        && let Some((at, gain)) = *guard
        && at.elapsed() < Duration::from_secs(2)
    {
        return gain;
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
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), gain));
    }
    gain
}

fn send(inputs: &[INPUT]) -> Result<(), u32> {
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
        Err(unsafe { GetLastError() })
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
}

impl WinInjector {
    pub(crate) fn new() -> Self {
        ensure_dpi_aware();
        Self::default()
    }

    fn send_checked(&mut self, inputs: &[INPUT]) -> bool {
        LAST_SELF_INJECT_MS.store(mono_ms(), Ordering::SeqCst);
        match send(inputs) {
            Ok(()) => {
                self.last_err = None;
                true
            }
            Err(code) => {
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

/// 捕获线程中的状态（钩子回调没有用户数据参数，只能放在线程局部变量里）。
struct HookState {
    handler: CaptureHandler,
    /// `WH_MOUSE_LL` 换算成逻辑点后不足一点的位移，留到下次累加。
    hook_rest: (f64, f64),
    /// `WM_INPUT` Raw Input 独立的亚像素累加器，避免与 `WH_MOUSE_LL` 相互污染。
    raw_rest: (f64, f64),
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

fn dispatch(input: CapturedInput) -> CaptureVerdict {
    STATE.with(|s| {
        // 回调里再次触发钩子（例如回调中注入了输入）时直接放行，不能重入。
        let Ok(mut s) = s.try_borrow_mut() else {
            return CaptureVerdict::Pass;
        };
        let Some(state) = s.as_mut() else {
            return CaptureVerdict::Pass;
        };
        // 回调由上层提供；它 panic 时放行事件，不能让 panic 穿过系统回调。
        catch_unwind(AssertUnwindSafe(|| (state.handler)(input))).unwrap_or(CaptureVerdict::Pass)
    })
}

fn pointer_move(x: i32, y: i32) -> CapturedInput {
    // 钩子在系统移动光标之前调用：此时的光标位置就是上一个位置。
    let from = cursor();
    let l = layout();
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
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 MSLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const MSLLHOOKSTRUCT) };
        if info.dwExtraInfo != INJECT_MARK {
            if wparam as u32 == WM_MOUSEMOVE {
                if FROZEN.load(Ordering::Acquire) && RAW_INPUT_SEEN.load(Ordering::Acquire) {
                    // 冻结期间由 Raw Input（WM_INPUT）提供真实未钳位硬件位移；钩子只负责定住本机光标。
                    return 1;
                }
                if mono_ms() < WARP_SUPPRESS_UNTIL_MS.load(Ordering::Acquire) {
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
            if let Some(input) = translate_mouse(wparam as u32, &info)
                && dispatch(input) == CaptureVerdict::Swallow
            {
                return 1;
            }
        }
    }
    // SAFETY: 原样交给下一个钩子。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        LAST_KBD_HOOK_MS.store(mono_ms(), Ordering::Relaxed);
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 KBDLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const KBDLLHOOKSTRUCT) };
        let usage = hook_key_to_hid(info.vkCode, info.scanCode, info.flags & LLKHF_EXTENDED != 0);
        if info.dwExtraInfo != INJECT_MARK
            && let Some(usage) = usage
            && dispatch(CapturedInput::Key {
                usage,
                pressed: info.flags & LLKHF_UP == 0,
            }) == CaptureVerdict::Swallow
        {
            return 1;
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
        // SAFETY: thread_id 是捕获线程的编号，该线程已建立消息队列。
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 通过原始鼠标输入（`WM_INPUT`）提供未钳位的硬件相对位移：
///
/// 1. 正在向远端转发（`FROZEN == true`）时，直接以硬件 `lLastX / lLastY` 驱动远端指针，
///    完全不受屏幕边缘钳位或 `SetCursorPos` 停泊跳变影响，根除跨屏瞬移；
/// 2. 指针在本机（`FROZEN == false`）时，仅在贴到虚拟桌面外缘且继续外推的轴上补发位移，
///    既支持顺滑越边，又避免在屏幕内部或斜向贴边时重复计入位移。
fn handle_raw_mouse_input(lparam: LPARAM) {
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
    if got == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // 忽略本程序刚调用 SendInput 触发的合成 Raw Input 回声（hDevice 为空），
    // 同时保留笔记本 Precision Touchpad（同样可能 hDevice 为空但并非由本程序刚注入）。
    if raw.header.hDevice.is_null()
        && mono_ms().saturating_sub(LAST_SELF_INJECT_MS.load(Ordering::Acquire)) < 30
    {
        return;
    }
    // SAFETY: 已检查 `raw.header.dwType == RIM_TYPEMOUSE`，读取 `mouse` 联合体字段合法。
    let mouse = unsafe { raw.data.mouse };
    if (mouse.usFlags & RAW_MOUSE_MOVE_ABSOLUTE) != 0 {
        return;
    }
    let (mut raw_dx, mut raw_dy) = (mouse.lLastX, mouse.lLastY);
    if raw_dx == 0 && raw_dy == 0 {
        return;
    }
    RAW_INPUT_SEEN.store(true, Ordering::Release);

    let from = cursor();
    let l = layout();
    let frozen = FROZEN.load(Ordering::Acquire);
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

unsafe extern "system" fn raw_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        handle_raw_mouse_input(lparam);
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
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop Controls
        usUsage: 0x02,     // Mouse
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    // SAFETY: `rid` 为有效单元素数组，大小与结构定义一致。
    let ok = unsafe {
        RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
    };
    if ok == 0 {
        // SAFETY: `hwnd` 由上方 CreateWindowExW 成功创建。
        unsafe { DestroyWindow(hwnd) };
        return None;
    }
    Some((hwnd, class_name))
}

fn hook_thread(handler: CaptureHandler, ready: &mpsc::Sender<Result<u32, PlatformError>>) {
    ensure_dpi_aware();
    let mut msg = MSG::default();
    // SAFETY: 让本线程建立消息队列，之后 PostThreadMessageW 才能送达。
    unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
    STATE.with(|s| {
        *s.borrow_mut() = Some(HookState {
            handler,
            hook_rest: (0.0, 0.0),
            raw_rest: (0.0, 0.0),
        });
    });
    // SAFETY: 取本进程模块句柄，不增加引用计数。
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    let raw_sink = create_raw_input_window(module);
    // SAFETY: 回调是本模块中的函数；钩子在本线程卸载。
    let mouse_hook: HHOOK = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) };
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
        let _ = ready.send(Err(PlatformError::Failed("无法安装键鼠钩子".to_owned())));
        return;
    }
    // SAFETY: 无参数。
    let tid = unsafe { GetCurrentThreadId() };
    HOOK_THREAD_ID.store(tid, Ordering::Release);
    LAST_KBD_HOOK_MS.store(mono_ms(), Ordering::Relaxed);
    let _ = ready.send(Ok(tid));
    // 低级钩子与 Raw Input（WM_INPUT）均在本线程的消息循环中分发；收到 WM_QUIT 时退出。
    // SAFETY: msg 是有效的输出参数。
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        if msg.message == WM_REARM_KBD_HOOK && msg.hwnd.is_null() {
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
        // SAFETY: msg 由 GetMessageW 填充。
        unsafe { TranslateMessage(&msg) };
        // SAFETY: msg 由 GetMessageW 填充。
        unsafe { DispatchMessageW(&msg) };
    }
    HOOK_THREAD_ID.store(0, Ordering::Release);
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
    RAW_INPUT_SEEN.store(false, Ordering::SeqCst);
    STATE.with(|s| s.borrow_mut().take());
}

/// 开始全局捕获。
pub(crate) fn start_capture(handler: CaptureHandler) -> Result<WinCapture, PlatformError> {
    let (tx, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("rf-win-hooks".to_owned())
        .spawn(move || hook_thread(handler, &tx))
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv() {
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

/// 冻结/解冻指针：
/// - 正常情况下 Raw Input（`WM_INPUT`）接管冻结态相对位移，并将本机指针安全停泊到主屏右下不可见 1px 角落，
///   避免屏幕边缘残留可见光标或误触任务栏悬停，且绝不修改全局系统光标资源；
/// - 若系统环境未收到 Raw Input（极少数虚拟指针设备），回退为停泊到主屏中心并短暂屏蔽合成位移。
pub(crate) fn set_frozen(frozen: bool) -> Result<(), PlatformError> {
    let was_frozen = FROZEN.swap(frozen, Ordering::SeqCst);
    if frozen {
        if !was_frozen {
            let now = mono_ms();
            let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
            if tid != 0
                && now.saturating_sub(LAST_KBD_HOOK_MS.load(Ordering::Relaxed)) > 4_000
                && now.saturating_sub(LAST_REARM_MS.load(Ordering::Relaxed)) > 3_000
            {
                LAST_REARM_MS.store(now, Ordering::Relaxed);
                // SAFETY: tid 为当前存活的钩子线程编号，消息队列已创建。
                unsafe { PostThreadMessageW(tid, WM_REARM_KBD_HOOK, 0, 0) };
            }
        }
        let target = if RAW_INPUT_SEEN.load(Ordering::Acquire) {
            layout()
                .primary()
                .map(|m| (m.x + m.width - 1, m.y + m.height - 1))
        } else {
            layout().primary_center()
        };
        if let Some((px, py)) = target {
            suppress_warp_window(80);
            // SAFETY: 坐标位于主显示器物理范围内。
            let _ = unsafe { SetCursorPos(px, py) };
        }
    }
    Ok(())
}

/// 把光标移到逻辑点，并短暂屏蔽 `SetCursorPos` 自身触发的合成 `WM_MOUSEMOVE` 假位移。
pub(crate) fn warp(x: f64, y: f64) -> Result<(), PlatformError> {
    let (px, py) = layout().to_physical(x, y);
    suppress_warp_window(60);
    // SAFETY: 无指针参数。
    if unsafe { SetCursorPos(px, py) } != 0 {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法移动光标".to_owned()))
    }
}
