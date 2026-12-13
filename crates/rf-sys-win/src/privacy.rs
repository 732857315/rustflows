//! Windows 隐私黑屏防窥幕布与解除控制自动熄屏。
//!
//! 原理：
//! - 创建一个覆盖全部虚拟桌面（多显示器）的纯黑顶置无边框分层窗口：
//!   1. `WS_EX_LAYERED` + `LWA_ALPHA(255)` 物理显示器呈现 100% 纯黑不透明，且不被 GDI `BitBlt(SRCCOPY)` 采集；
//!   2. `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 在 Windows 10 2004+ / 11 下进一步对 DWM/WGC/截屏隐身，
//!      保证远端画面清晰明亮；
//!   3. `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE` 让远端注入的鼠标点击和键盘输入直接穿透到底层真实桌面；
//! - 同步挂载轻量 `WH_MOUSE_LL` / `WH_KEYBOARD_LL` 防篡改护盾：
//!   仅拦截不带 `INJECT_MARK` 的物理本机输入，放行所有远端注入输入，并保留 `Ctrl+Alt+Esc`（及系统 `Ctrl+Alt+Del`）
//!   作为本机紧急退出热键，绝不锁死机主；
//! - 进程异常退出或关闭黑屏时，Windows 内核自动销毁窗口与钩子，100% 崩溃安全。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};

use rf_platform_api::PlatformError;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{
    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_MENU, VK_RCONTROL, VK_RMENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HC_ACTION, HWND_BROADCAST, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_UP, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostMessageW,
    PostThreadMessageW, RegisterClassW, SC_MONITORPOWER, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW,
    WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT, WM_SYSCOMMAND, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

/// 与 `input.rs` 中 `WinInjector` 注入事件一致的标记。
const INJECT_MARK: usize = 0x5246_4C57;
const TIMER_KEEP_ON_TOP: usize = 1;

static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOCAL_CTRL_DOWN: AtomicBool = AtomicBool::new(false);
static LOCAL_ALT_DOWN: AtomicBool = AtomicBool::new(false);
static PRIVACY_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static PRIVACY_WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn virtual_desktop_bounds() -> (i32, i32, i32, i32) {
    // SAFETY: GetSystemMetrics 只读查询虚拟桌面坐标与宽高。
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    // SAFETY: 同上。
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    // SAFETY: 同上。
    let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
    // SAFETY: 同上。
    let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
    (x, y, w, h)
}

unsafe extern "system" fn curtain_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TIMER && wparam == TIMER_KEEP_ON_TOP {
        let (x, y, w, h) = virtual_desktop_bounds();
        // SAFETY: hwnd 为本线程创建的幕布窗口，定期保持在全部显示器最顶层且不抢焦点。
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        return 0;
    }
    // SAFETY: 标准窗口默认消息处理，参数由系统回调传入。
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn privacy_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION as i32 && PRIVACY_ACTIVE.load(Ordering::Acquire) {
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 MSLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const MSLLHOOKSTRUCT) };
        if info.dwExtraInfo != INJECT_MARK {
            // 阻止旁人通过本机鼠标操作/攻击被黑屏隐藏的桌面；远端注入事件带 INJECT_MARK 正常放行。
            return 1;
        }
    }
    // SAFETY: 原样交给下一个钩子。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn privacy_kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && PRIVACY_ACTIVE.load(Ordering::Acquire) {
        // SAFETY: HC_ACTION 时 lparam 指向回调期间有效的 KBDLLHOOKSTRUCT。
        let info = unsafe { *(lparam as *const KBDLLHOOKSTRUCT) };
        if info.dwExtraInfo != INJECT_MARK {
            let pressed = info.flags & LLKHF_UP == 0;
            // 低级钩子拦截物理按键后系统逻辑键态可能不更新，因此在钩子内独立追踪物理 Ctrl / Alt 状态，
            // 确保本机机主随时可用 Ctrl+Alt+Esc 紧急退出隐私黑屏。
            if info.vkCode == u32::from(VK_CONTROL)
                || info.vkCode == u32::from(VK_LCONTROL)
                || info.vkCode == u32::from(VK_RCONTROL)
            {
                LOCAL_CTRL_DOWN.store(pressed, Ordering::Release);
            } else if info.vkCode == u32::from(VK_MENU)
                || info.vkCode == u32::from(VK_LMENU)
                || info.vkCode == u32::from(VK_RMENU)
            {
                LOCAL_ALT_DOWN.store(pressed, Ordering::Release);
            }
            if pressed && info.vkCode == u32::from(VK_ESCAPE) {
                // SAFETY: 只读查询物理 Ctrl 键状态。
                let ctrl = LOCAL_CTRL_DOWN.load(Ordering::Acquire)
                    || unsafe { GetAsyncKeyState(i32::from(VK_CONTROL)) } < 0;
                // SAFETY: 只读查询物理 Alt 键状态。
                let alt = LOCAL_ALT_DOWN.load(Ordering::Acquire)
                    || unsafe { GetAsyncKeyState(i32::from(VK_MENU)) } < 0;
                if ctrl && alt {
                    // 本机紧急热键 Ctrl+Alt+Esc：立即解除隐私黑屏并恢复本机控制。
                    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
                    LOCAL_ALT_DOWN.store(false, Ordering::Release);
                    let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
                    if tid != 0 {
                        // SAFETY: tid 为当前存活的隐私幕布线程编号。
                        unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
                    }
                    return 1;
                }
            }
            // 屏蔽其余本机物理键盘输入，防止旁人盲操输入命令。
            return 1;
        }
    }
    // SAFETY: 原样交给下一个钩子。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

fn curtain_thread(ready: mpsc::Sender<Result<(), PlatformError>>) {
    // SAFETY: GetCurrentThreadId 返回本线程编号。
    let tid = unsafe { GetCurrentThreadId() };
    let mut msg = MSG::default();
    // SAFETY: 建立本线程消息队列，确保外部 PostThreadMessageW(WM_QUIT) 不会丢失。
    unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };
    // SAFETY: 传入空指针获取当前进程模块句柄。
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    // SAFETY: 获取系统内置纯黑画刷句柄（系统共享对象，不需释放）。
    let black_brush = unsafe { GetStockObject(BLACK_BRUSH) };
    let class_name: Vec<u16> = "RustFlowsPrivacyCurtain\0".encode_utf16().collect();
    let wc = WNDCLASSW {
        lpfnWndProc: Some(curtain_wnd_proc),
        hInstance: module,
        hbrBackground: black_brush,
        lpszClassName: class_name.as_ptr(),
        ..WNDCLASSW::default()
    };
    // SAFETY: wc 与 class_name 在本次注册调用期间有效。
    let _ = unsafe { RegisterClassW(&wc) };

    let (vx, vy, vw, vh) = virtual_desktop_bounds();
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
    let style = WS_POPUP | WS_VISIBLE;
    // SAFETY: 创建覆盖虚拟桌面的无边框顶置纯黑分层窗口，在同线程消息循环退出时销毁。
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            class_name.as_ptr(),
            style,
            vx,
            vy,
            vw,
            vh,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        // SAFETY: 类名与注册时一致。
        unsafe { UnregisterClassW(class_name.as_ptr(), module) };
        let _ = ready.send(Err(PlatformError::Failed("无法创建隐私黑屏窗口".to_owned())));
        return;
    }

    // SAFETY: hwnd 有效；alpha=255 保证物理显示器呈现纯黑不透明，同时维持分层属性不被 GDI BitBlt 采集。
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) };
    // SAFETY: hwnd 有效；WDA_EXCLUDEFROMCAPTURE 使窗口在 Win10 2004+ / Win11 下对所有采集/截屏 API 隐身。
    let _ = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };
    // SAFETY: hwnd 有效；置于顶层但不夺取焦点。
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            vx,
            vy,
            vw,
            vh,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
    // SAFETY: hwnd 属于本线程；每秒确保置顶与多屏尺寸同步。
    unsafe { SetTimer(hwnd, TIMER_KEEP_ON_TOP, 1000, None) };

    // SAFETY: 回调是本模块中的低级鼠标钩子，由本线程消息循环管理并在退出时卸载。
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(privacy_mouse_proc), module, 0) };
    // SAFETY: 回调是本模块中的低级键盘钩子，由本线程消息循环管理并在退出时卸载。
    let kbd_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(privacy_kbd_proc), module, 0) };

    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_ALT_DOWN.store(false, Ordering::Release);
    PRIVACY_THREAD_ID.store(tid, Ordering::Release);
    PRIVACY_ACTIVE.store(true, Ordering::Release);
    let _ = ready.send(Ok(()));

    loop {
        // SAFETY: msg 位于本栈帧，有效可写。
        let status = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if status <= 0 {
            break;
        }
        // SAFETY: msg 由 GetMessageW 填充。
        unsafe { TranslateMessage(&msg) };
        // SAFETY: msg 由 GetMessageW 填充。
        unsafe { DispatchMessageW(&msg) };
    }

    PRIVACY_ACTIVE.store(false, Ordering::Release);
    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_ALT_DOWN.store(false, Ordering::Release);
    PRIVACY_THREAD_ID.store(0, Ordering::Release);
    if !mouse_hook.is_null() {
        // SAFETY: mouse_hook 是本线程安装的钩子句柄。
        unsafe { UnhookWindowsHookEx(mouse_hook) };
    }
    if !kbd_hook.is_null() {
        // SAFETY: kbd_hook 是本线程安装的钩子句柄。
        unsafe { UnhookWindowsHookEx(kbd_hook) };
    }
    // SAFETY: hwnd 属于本线程。
    unsafe { KillTimer(hwnd, TIMER_KEEP_ON_TOP) };
    // SAFETY: hwnd 属于本线程。
    unsafe { DestroyWindow(hwnd) };
    // SAFETY: 窗口已销毁，注销本线程注册的窗口类。
    unsafe { UnregisterClassW(class_name.as_ptr(), module) };
}

/// 开启或关闭本机隐私黑屏防窥。
pub(crate) fn set_privacy_screen(enabled: bool) -> Result<(), PlatformError> {
    let mut guard = PRIVACY_WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !enabled {
        let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: tid 为当前存活的隐私幕布线程编号。
            unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
        }
        if let Some(handle) = guard.take() {
            let _ = handle.join();
        }
        PRIVACY_ACTIVE.store(false, Ordering::Release);
        return Ok(());
    }
    if PRIVACY_ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    // 若先前被本机紧急热键退出，先回收旧线程句柄。
    if let Some(handle) = guard.take() {
        let _ = handle.join();
    }
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("rf-win-privacy".to_owned())
        .spawn(move || curtain_thread(tx))
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv() {
        Ok(Ok(())) => {
            *guard = Some(handle);
            Ok(())
        }
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => {
            let _ = handle.join();
            Err(PlatformError::Failed("隐私黑屏线程未就绪".to_owned()))
        }
    }
}

/// 查询隐私黑屏是否处于激活态。
pub(crate) fn is_active() -> bool {
    PRIVACY_ACTIVE.load(Ordering::Acquire)
}

/// 立即关闭本机全部物理显示器电源（非阻塞 `PostMessageW` 广播，绝不因挂起窗口阻塞）。
pub(crate) fn sleep_display() -> Result<(), PlatformError> {
    // SAFETY: 向顶层广播窗口异步投递 SC_MONITORPOWER=2（关闭显示器），无指针参数，调用安全。
    let ok = unsafe { PostMessageW(HWND_BROADCAST, WM_SYSCOMMAND, SC_MONITORPOWER as usize, 2) };
    if ok != 0 {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法关闭本机显示器".to_owned()))
    }
}

/// 唤醒已熄灭的物理显示器（重置系统显示电源计时器并广播唤醒显示器，确保远端采集立刻恢复）。
pub(crate) fn wake_display() -> Result<(), PlatformError> {
    // SAFETY: SetThreadExecutionState 只更新系统电源活动计时器，无指针或生命周期风险。
    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    // SAFETY: 向顶层广播窗口异步投递 SC_MONITORPOWER=-1（打开显示器），无指针参数，调用安全。
    let ok = unsafe { PostMessageW(HWND_BROADCAST, WM_SYSCOMMAND, SC_MONITORPOWER as usize, -1) };
    if ok != 0 {
        Ok(())
    } else {
        Err(PlatformError::Failed("无法唤醒本机显示器".to_owned()))
    }
}
