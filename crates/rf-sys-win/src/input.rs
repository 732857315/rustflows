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
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use rf_platform_api::{
    CaptureHandler, CaptureVerdict, CapturedInput, InputCapture, InputInjector, PlatformError,
};
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_PAUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
    LLKHF_UP, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetCursorPos,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP, XBUTTON1, XBUTTON2,
};

use crate::convert::{hwheel_from_windows, wheel_from_windows, wheel_to_windows};
use crate::display::{ensure_dpi_aware, layout};
use crate::keymap::{HID_PAUSE, ScanCode, hid_to_scan, scan_to_hid, vk_to_hid};

/// 本程序注入事件的标记（`dwExtraInfo`）。
const INJECT_MARK: usize = 0x5246_4C57; // "RFLW"

fn send(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    // SAFETY: inputs 是有效的 INPUT 数组，长度与结构大小如实传入。
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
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
}

impl WinInjector {
    pub(crate) fn new() -> Self {
        ensure_dpi_aware();
        Self::default()
    }

    fn move_physical(x: i32, y: i32) {
        let (nx, ny) = layout().normalize(x, y);
        send(&[mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            nx,
            ny,
            0,
        )]);
    }
}

impl InputInjector for WinInjector {
    fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
        let l = layout();
        let Some(m) = l.monitor(display) else {
            return;
        };
        let px = m.x + (f64::from(x) / 65535.0 * f64::from(m.width - 1)).round() as i32;
        let py = m.y + (f64::from(y) / 65535.0 * f64::from(m.height - 1)).round() as i32;
        Self::move_physical(px, py);
    }

    fn pointer_relative(&mut self, dx: i32, dy: i32) {
        let l = layout();
        let from = cursor();
        // 线上位移是逻辑点，按光标所在显示器的缩放换算成像素。
        let scale = l.scale_at(from.0, from.1);
        let to = (
            from.0 + (f64::from(dx) * scale).round() as i32,
            from.1 + (f64::from(dy) * scale).round() as i32,
        );
        let (x, y) = l.clamp_physical(from, to);
        Self::move_physical(x, y);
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
        send(&[mouse(flags, 0, 0, data)]);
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
        send(&inputs);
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
        send(&[input]);
        if pressed {
            if !self.keys.contains(&usage) {
                self.keys.push(usage);
            }
        } else {
            self.keys.retain(|k| *k != usage);
        }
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
    /// 换算成逻辑点后不足一点的位移，留到下次累加。
    rest: (f64, f64),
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
            fx += st.rest.0;
            fy += st.rest.1;
            st.rest = (fx - fx.trunc(), fy - fy.trunc());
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
        if info.dwExtraInfo != INJECT_MARK
            && let Some(input) = translate_mouse(wparam as u32, &info)
            && dispatch(input) == CaptureVerdict::Swallow
        {
            return 1;
        }
    }
    // SAFETY: 原样交给下一个钩子。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 KBDLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const KBDLLHOOKSTRUCT) };
        let usage = if info.vkCode == u32::from(VK_PAUSE) || info.scanCode == 0 {
            vk_to_hid(info.vkCode)
        } else {
            scan_to_hid(info.scanCode, info.flags & LLKHF_EXTENDED != 0)
        };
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

fn hook_thread(handler: CaptureHandler, ready: &mpsc::Sender<Result<u32, PlatformError>>) {
    ensure_dpi_aware();
    let mut msg = MSG::default();
    // SAFETY: 让本线程建立消息队列，之后 PostThreadMessageW 才能送达。
    unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
    STATE.with(|s| {
        *s.borrow_mut() = Some(HookState {
            handler,
            rest: (0.0, 0.0),
        });
    });
    // SAFETY: 取本进程模块句柄，不增加引用计数。
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    // SAFETY: 回调是本模块中的函数；钩子在本线程卸载。
    let mouse_hook: HHOOK = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) };
    // SAFETY: 同上。
    let key_hook: HHOOK =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) };
    if mouse_hook.is_null() || key_hook.is_null() {
        for h in [mouse_hook, key_hook] {
            if !h.is_null() {
                // SAFETY: h 是本线程安装的钩子。
                unsafe { UnhookWindowsHookEx(h) };
            }
        }
        let _ = ready.send(Err(PlatformError::Failed("无法安装键鼠钩子".to_owned())));
        return;
    }
    // SAFETY: 无参数。
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    // 低级钩子的回调在本线程的消息循环中调用；收到 WM_QUIT 时 GetMessageW 返回 0。
    // SAFETY: msg 是有效的输出参数。
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {}
    // SAFETY: 本线程安装的钩子。
    unsafe { UnhookWindowsHookEx(mouse_hook) };
    // SAFETY: 本线程安装的钩子。
    unsafe { UnhookWindowsHookEx(key_hook) };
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

/// 把光标移到逻辑点。
pub(crate) fn warp(x: f64, y: f64) -> Result<(), PlatformError> {
    let (px, py) = layout().to_physical(x, y);
    // SAFETY: 无指针参数。
    if unsafe { SetCursorPos(px, py) } != 0 {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法移动光标".to_owned()))
    }
}
