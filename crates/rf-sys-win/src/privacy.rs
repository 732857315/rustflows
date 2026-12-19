//! Windows 隐私黑屏防窥幕布与解除控制自动熄屏。
//!
//! 双层防漏 + 零闪烁架构（无需管理员权限，100% 崩溃安全）：
//! 1. **主层 — DWM 全屏颜色矩阵（`Magnification.dll` `MagSetFullscreenColorEffect`）**：
//!    - 运行在 DWM 最终扫描输出阶段，严格位于 **所有 Z-order 层级（`ZBID_*`）之上** —— 包括开始菜单
//!      （按 Win 键）、任务栏、搜索框、Alt+Tab、通知中心、任务管理器与高权限/置顶应用，彻底杜绝
//!      Win 键漏出与应用抢置顶闪烁；
//!    - 启用前后自动用与 `screen.rs` 完全相同的 `GetDC(NULL)` + `BitBlt(SRCCOPY)` 采样 16×16 网格
//!      自检（等待 60ms 覆盖 2–3 个 DWM 垂直同步周期）：若在极少数特殊显卡驱动上导致远端采集
//!      本身变黑，立即还原单位矩阵并回退到下方加固幕布层，绝不致盲控制端；
//!    - 同步尝试 `MagShowSystemCursor(FALSE)` 隐藏物理显示器上的硬件光标，并校验 `GetCursorInfo`
//!      仍返回有效 `hCursor`（必要时通过 `cursor_hidden()` 告知 `screen.rs` 继续向远端绘制光标）；
//!    - 进程退出或异常崩溃时 Windows 自动还原单位矩阵与光标。
//! 2. **纵深/回退层 — 加固 `WDA_EXCLUDEFROMCAPTURE` 纯黑分层幕布窗口**：
//!    - 先以隐藏态创建并完成 `LWA_ALPHA(255)` 与 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`，
//!      再显示，绝不闪入远端画面；
//!    - 处理 `WM_ERASEBKGND`（纯黑填充）、`WM_WINDOWPOSCHANGING`（锁死 `HWND_TOPMOST` 并剥离
//!      `SWP_HIDEWINDOW`）、`WM_DISPLAYCHANGE`（立刻同步多屏尺寸并复核颜色矩阵）；
//!    - 安装两条轻量 `SetWinEventHook`（`WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS`）监听前台切换、
//!      弹出菜单、窗口显示与重排，仅在确实有其他窗口挤到上方（`GetWindow(GW_HWNDPREV) != null`）时
//!      以 `SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOREDRAW` 瞬间拉回顶层，避免周期性重绘闪烁。
//! 3. **输入防篡改护盾 — `WH_MOUSE_LL` / `WH_KEYBOARD_LL`**：
//!    - 仅拦截不带 `INJECT_MARK` 的物理本机输入（同时 `input.rs` 中的 `local_keymap_proc` 在黑屏期间自动让路，
//!      防止本机改键把物理键重新打上 `INJECT_MARK` 绕过护盾）；
//!    - 放行远端注入输入，保留物理 `Ctrl+Alt+Esc`（及系统 `Ctrl+Alt+Del`）作为紧急退出热键。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rf_platform_api::PlatformError;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BitBlt, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, FillRect, GetDC, GetStockObject,
    HBRUSH, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Power::{
    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_MENU, VK_RCONTROL, VK_RMENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, EVENT_OBJECT_REORDER, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MENUPOPUPSTART, EVENT_SYSTEM_SWITCHSTART, FindWindowW, GW_HWNDPREV,
    GetClientRect, GetCursorInfo, GetMessageW, GetSystemMetrics, GetWindow, HC_ACTION,
    HWND_BROADCAST, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer, LLKHF_UP, LWA_ALPHA, MSG,
    MSLLHOOKSTRUCT, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW,
    RegisterClassW, SC_MONITORPOWER, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_HIDEWINDOW, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOREDRAW, SWP_NOSIZE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer,
    SetWindowDisplayAffinity, SetWindowPos, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, UnregisterClassW, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOWPOS, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_DISPLAYCHANGE, WM_ERASEBKGND,
    WM_QUIT, WM_SYSCOMMAND, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// 与 `input.rs` 中 `WinInjector` 注入事件一致的标记。
const INJECT_MARK: usize = 0x5246_4C57;
const TIMER_KEEP_ON_TOP: usize = 1;

static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
static CURSOR_HIDDEN_BY_MAG: AtomicBool = AtomicBool::new(false);
static LOCAL_CTRL_DOWN: AtomicBool = AtomicBool::new(false);
static LOCAL_ALT_DOWN: AtomicBool = AtomicBool::new(false);
static PRIVACY_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static PRIVACY_WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

thread_local! {
    static CURTAIN_HWND: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static LAST_BOUNDS: Cell<(i32, i32, i32, i32)> = const { Cell::new((0, 0, 0, 0)) };
    static MAG_HANDLE: RefCell<Option<MagBlackout>> = const { RefCell::new(None) };
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MagColorEffect {
    transform: [[f32; 5]; 5],
}

const BLACK_EFFECT: MagColorEffect = MagColorEffect {
    transform: [
        [0.0, 0.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 0.0, 1.0],
    ],
};

const IDENTITY_EFFECT: MagColorEffect = MagColorEffect {
    transform: [
        [1.0, 0.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 0.0, 1.0],
    ],
};

type MagInitFn = unsafe extern "system" fn() -> i32;
type MagUninitFn = unsafe extern "system" fn() -> i32;
type MagSetEffectFn = unsafe extern "system" fn(*const MagColorEffect) -> i32;
type MagGetEffectFn = unsafe extern "system" fn(*mut MagColorEffect) -> i32;
type MagShowCursorFn = unsafe extern "system" fn(i32) -> i32;

struct MagBlackout {
    module: HMODULE,
    uninit: MagUninitFn,
    set_effect: MagSetEffectFn,
    get_effect: Option<MagGetEffectFn>,
    show_cursor: Option<MagShowCursorFn>,
    hid_cursor: bool,
}

fn load_proc<F: Copy>(module: HMODULE, name: &[u8]) -> Option<F> {
    // SAFETY: module 为 LoadLibraryW 返回的有效句柄，name 为以 NUL 结尾的 ASCII 导出符号名。
    let raw = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    // SAFETY: F 与 Magnification.dll 对应导出的 stdcall 函数签名一致且与函数指针等宽。
    Some(unsafe { std::mem::transmute_copy(&raw) })
}

/// 采样主屏 16×16 网格的 `BitBlt(SRCCOPY)` 亮度和，用于确认全屏颜色矩阵不会致盲远端采集。
fn sample_bitblt_luma_sum() -> Option<u64> {
    const GRID: i32 = 16;
    // SAFETY: 只读查询主显示器宽高。
    let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    // SAFETY: 同上。
    let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if sw <= 0 || sh <= 0 {
        return None;
    }
    // SAFETY: 获取主屏幕 DC，函数返回前配对 ReleaseDC。
    let screen = unsafe { GetDC(std::ptr::null_mut()) };
    if screen.is_null() {
        return None;
    }
    // SAFETY: screen 有效，函数返回前配对 DeleteDC。
    let mem = unsafe { CreateCompatibleDC(screen) };
    if mem.is_null() {
        // SAFETY: 释放 screen。
        unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: GRID,
            biHeight: -GRID,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: bmi 为合法 32 位 BGRA DIB 描述，bits 接收系统分配的像素缓冲区。
    let bmp = unsafe {
        CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0)
    };
    if bmp.is_null() || bits.is_null() {
        // SAFETY: 释放 mem。
        unsafe { DeleteDC(mem) };
        // SAFETY: 释放 screen。
        unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
        return None;
    }
    // SAFETY: mem 与 bmp 均有效。
    let prev = unsafe { SelectObject(mem, bmp) };
    let mut ok_count = 0usize;
    for gy in 0..GRID {
        let sy = (sh * (gy * 2 + 1)) / (GRID * 2);
        for gx in 0..GRID {
            let sx = (sw * (gx * 2 + 1)) / (GRID * 2);
            // SAFETY: 目标坐标 (gx, gy) 在 16×16 DIB 范围内，源坐标 (sx, sy) 在主屏范围内。
            if unsafe { BitBlt(mem, gx, gy, 1, 1, screen, sx, sy, SRCCOPY) } != 0 {
                ok_count += 1;
            }
        }
    }
    let mut sum = 0u64;
    if ok_count > 0 {
        let byte_len = (GRID * GRID * 4) as usize;
        // SAFETY: bits 指向 CreateDIBSection 分配且尚未释放的 16×16×4 字节缓冲区。
        let px = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), byte_len) };
        for chunk in px.chunks_exact(4) {
            sum += u64::from(chunk[0]) + u64::from(chunk[1]) + u64::from(chunk[2]);
        }
    }
    // SAFETY: 恢复旧位图对象。
    unsafe { SelectObject(mem, prev) };
    // SAFETY: 释放位图。
    unsafe { DeleteObject(bmp) };
    // SAFETY: 释放内存 DC。
    unsafe { DeleteDC(mem) };
    // SAFETY: 释放屏幕 DC。
    unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
    (ok_count > 0).then_some(sum)
}

impl MagBlackout {
    fn try_enable() -> Option<Self> {
        let dll: Vec<u16> = "Magnification.dll\0".encode_utf16().collect();
        // SAFETY: 加载系统内置 Magnification.dll，失败返回空指针；成功则在 Drop 中 FreeLibrary。
        let module = unsafe { LoadLibraryW(dll.as_ptr()) };
        if module.is_null() {
            return None;
        }
        let Some(init) = load_proc::<MagInitFn>(module, b"MagInitialize\0") else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let Some(uninit) = load_proc::<MagUninitFn>(module, b"MagUninitialize\0") else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let Some(set_effect) =
            load_proc::<MagSetEffectFn>(module, b"MagSetFullscreenColorEffect\0")
        else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let get_effect = load_proc::<MagGetEffectFn>(module, b"MagGetFullscreenColorEffect\0");
        let show_cursor = load_proc::<MagShowCursorFn>(module, b"MagShowSystemCursor\0");

        let before = sample_bitblt_luma_sum();
        // SAFETY: 初始化当前进程的 Magnification 运行时，退出时配对 MagUninitialize。
        if unsafe { init() } == 0 {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        }
        // SAFETY: 传入静态合法的 5×5 全黑颜色矩阵（RGB 置零、Alpha 与齐次项保持 1）。
        if unsafe { set_effect(&BLACK_EFFECT) } == 0 {
            // SAFETY: 恢复并反初始化 Magnification。
            unsafe { uninit() };
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        }
        // 自检：若启用前桌面非全黑，等待 DWM 2–3 帧后验证 BitBlt(SRCCOPY) 未被一起置黑。
        if let Some(prev_sum) = before
            && prev_sum > 512
        {
            thread::sleep(Duration::from_millis(60));
            if let Some(after_sum) = sample_bitblt_luma_sum()
                && after_sum * 20 < prev_sum
            {
                // SAFETY: 还原单位矩阵，避免致盲远端采集。
                let _ = unsafe { set_effect(&IDENTITY_EFFECT) };
                // SAFETY: 反初始化 Magnification。
                let _ = unsafe { uninit() };
                // SAFETY: module 有效。
                unsafe { FreeLibrary(module) };
                return None;
            }
        }
        let mut hid_cursor = false;
        if let Some(sc) = show_cursor {
            // SAFETY: 隐藏物理显示器上的系统光标，退出时恢复为 TRUE。
            if unsafe { sc(0) } != 0 {
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..CURSORINFO::default()
                };
                // SAFETY: ci.cbSize 已正确初始化。
                let ok = unsafe { GetCursorInfo(&mut ci) } != 0;
                if ok && !ci.hCursor.is_null() {
                    hid_cursor = true;
                    CURSOR_HIDDEN_BY_MAG.store(ci.flags & CURSOR_SHOWING == 0, Ordering::Release);
                } else {
                    // 若隐藏后远端拿不到光标句柄，立刻恢复以免远端丢失指针。
                    // SAFETY: 恢复物理光标。
                    let _ = unsafe { sc(1) };
                }
            }
        }
        Some(Self {
            module,
            uninit,
            set_effect,
            get_effect,
            show_cursor,
            hid_cursor,
        })
    }

    fn ensure_active(&self) {
        if let Some(get_fx) = self.get_effect {
            let mut cur = IDENTITY_EFFECT;
            // SAFETY: cur 为合法可写的 MagColorEffect。
            if unsafe { get_fx(&mut cur) } != 0
                && cur.transform[0][0] == 0.0
                && cur.transform[1][1] == 0.0
                && cur.transform[2][2] == 0.0
            {
                return;
            }
        }
        // SAFETY: 仅在矩阵被系统重置时重新写入全黑矩阵。
        let _ = unsafe { (self.set_effect)(&BLACK_EFFECT) };
    }
}

impl Drop for MagBlackout {
    fn drop(&mut self) {
        CURSOR_HIDDEN_BY_MAG.store(false, Ordering::Release);
        if self.hid_cursor
            && let Some(sc) = self.show_cursor
        {
            // SAFETY: 恢复系统光标显示。
            let _ = unsafe { sc(1) };
        }
        // SAFETY: 还原 DWM 单位颜色矩阵。
        let _ = unsafe { (self.set_effect)(&IDENTITY_EFFECT) };
        // SAFETY: 释放 Magnification 运行时。
        let _ = unsafe { (self.uninit)() };
        // SAFETY: 卸载动态加载的 Magnification.dll。
        unsafe { FreeLibrary(self.module) };
    }
}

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

fn ensure_topmost(hwnd: HWND, sync_bounds: bool) {
    if hwnd.is_null() {
        return;
    }
    if sync_bounds {
        let bounds = virtual_desktop_bounds();
        if LAST_BOUNDS.get() != bounds {
            LAST_BOUNDS.set(bounds);
            // SAFETY: hwnd 为本线程创建的幕布窗口，同步新的虚拟桌面尺寸并置顶，不抢焦点。
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    bounds.0,
                    bounds.1,
                    bounds.2,
                    bounds.3,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOREDRAW,
                );
            }
            return;
        }
    }
    // 仅当确实有其他窗口挤到幕布上方时才调用 SetWindowPos，避免无意义重排引发闪烁。
    // SAFETY: 只读查询 Z-order 中位于 hwnd 之前的一个窗口句柄。
    let above = unsafe { GetWindow(hwnd, GW_HWNDPREV) };
    if !above.is_null() {
        // SAFETY: hwnd 有效；保持尺寸位置不变且不触发整屏重绘。
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOREDRAW,
            );
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if !PRIVACY_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let relevant = match event {
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MENUPOPUPSTART | EVENT_SYSTEM_SWITCHSTART => true,
        EVENT_OBJECT_SHOW | EVENT_OBJECT_REORDER => id_object == OBJID_WINDOW,
        _ => false,
    };
    if !relevant {
        return;
    }
    let curtain = CURTAIN_HWND.get();
    if !curtain.is_null() && hwnd != curtain {
        ensure_topmost(curtain, false);
    }
}

unsafe extern "system" fn curtain_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            // SAFETY: hwnd 有效，rc 为本栈帧可写矩形。
            if unsafe { GetClientRect(hwnd, &mut rc) } != 0 {
                // SAFETY: 获取系统共享纯黑画刷。
                let brush = unsafe { GetStockObject(BLACK_BRUSH) } as HBRUSH;
                // SAFETY: WM_ERASEBKGND 中 wparam 为系统传入的 HDC。
                unsafe { FillRect(wparam as _, &rc, brush) };
            }
            return 1;
        }
        WM_WINDOWPOSCHANGING if PRIVACY_ACTIVE.load(Ordering::Acquire) && lparam != 0 => {
            // SAFETY: WM_WINDOWPOSCHANGING 中 lparam 指向有效的 WINDOWPOS 结构。
            let wp = unsafe { &mut *(lparam as *mut WINDOWPOS) };
            wp.hwndInsertAfter = HWND_TOPMOST;
            wp.flags &= !SWP_HIDEWINDOW;
            return 0;
        }
        WM_DISPLAYCHANGE => {
            ensure_topmost(hwnd, true);
            MAG_HANDLE.with(|m| {
                if let Some(mag) = m.borrow().as_ref() {
                    mag.ensure_active();
                }
            });
            return 0;
        }
        WM_TIMER if wparam == TIMER_KEEP_ON_TOP => {
            ensure_topmost(hwnd, true);
            MAG_HANDLE.with(|m| {
                if let Some(mag) = m.borrow().as_ref() {
                    mag.ensure_active();
                }
            });
            return 0;
        }
        _ => {}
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
            // 屏蔽其余本机物理键盘输入（含 Win 键），防止旁人盲操输入命令。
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

    // 1. 先启用 DWM 全屏颜色矩阵（带 BitBlt 防致盲自检），覆盖 Win 键开始菜单等全部 ZBID 层。
    let mag = MagBlackout::try_enable();
    MAG_HANDLE.with(|m| *m.borrow_mut() = mag);

    // 2. 同时建立加固的 WDA_EXCLUDEFROMCAPTURE 纯黑分层幕布作为纵深防护与回退层。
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
    LAST_BOUNDS.set((vx, vy, vw, vh));
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
    // 先隐藏创建，完成 LWA_ALPHA 与 WDA_EXCLUDEFROMCAPTURE 后再显示，避免首帧闪入远端采集。
    // SAFETY: 创建覆盖虚拟桌面的无边框顶置纯黑分层窗口，在同线程消息循环退出时销毁。
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_POPUP,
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
        MAG_HANDLE.with(|m| *m.borrow_mut() = None);
        // SAFETY: 类名与注册时一致。
        unsafe { UnregisterClassW(class_name.as_ptr(), module) };
        let _ = ready.send(Err(PlatformError::Failed("无法创建隐私黑屏窗口".to_owned())));
        return;
    }

    CURTAIN_HWND.set(hwnd);
    // SAFETY: hwnd 有效；alpha=255 保证物理显示器呈现纯黑不透明，同时维持分层属性不被 GDI BitBlt 采集。
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) };
    // SAFETY: hwnd 有效；WDA_EXCLUDEFROMCAPTURE 使窗口在 Win10 2004+ / Win11 下对所有采集/截屏 API 隐身。
    let _ = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };

    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_ALT_DOWN.store(false, Ordering::Release);
    PRIVACY_THREAD_ID.store(tid, Ordering::Release);
    PRIVACY_ACTIVE.store(true, Ordering::Release);

    // SAFETY: hwnd 有效；完成属性配置后再置于顶层并显示，不夺取焦点。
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

    let hook_flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    // SAFETY: 监听前台切换、弹出菜单与 Alt+Tab，回调在本线程消息循环中执行，退出时配对 UnhookWinEvent。
    let ev_sys = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_SWITCHSTART,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            hook_flags,
        )
    };
    // SAFETY: 监听顶层窗口显示与重排，回调在本线程消息循环中执行，退出时配对 UnhookWinEvent。
    let ev_obj = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_REORDER,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            hook_flags,
        )
    };

    // SAFETY: hwnd 属于本线程；每秒兜底复核多屏尺寸、顶层态与颜色矩阵（无变化时零重绘）。
    unsafe { SetTimer(hwnd, TIMER_KEEP_ON_TOP, 1000, None) };

    // SAFETY: 回调是本模块中的低级鼠标钩子，由本线程消息循环管理并在退出时卸载。
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(privacy_mouse_proc), module, 0) };
    // SAFETY: 回调是本模块中的低级键盘钩子，由本线程消息循环管理并在退出时卸载。
    let kbd_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(privacy_kbd_proc), module, 0) };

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
    CURTAIN_HWND.set(std::ptr::null_mut());
    if !mouse_hook.is_null() {
        // SAFETY: mouse_hook 是本线程安装的钩子句柄。
        unsafe { UnhookWindowsHookEx(mouse_hook) };
    }
    if !kbd_hook.is_null() {
        // SAFETY: kbd_hook 是本线程安装的钩子句柄。
        unsafe { UnhookWindowsHookEx(kbd_hook) };
    }
    if !ev_sys.is_null() {
        // SAFETY: ev_sys 是本线程安装的事件钩子。
        unsafe { UnhookWinEvent(ev_sys) };
    }
    if !ev_obj.is_null() {
        // SAFETY: ev_obj 是本线程安装的事件钩子。
        unsafe { UnhookWinEvent(ev_obj) };
    }
    // SAFETY: hwnd 属于本线程。
    unsafe { KillTimer(hwnd, TIMER_KEEP_ON_TOP) };
    // SAFETY: hwnd 属于本线程。
    unsafe { DestroyWindow(hwnd) };
    // SAFETY: 窗口已销毁，注销本线程注册的窗口类。
    unsafe { UnregisterClassW(class_name.as_ptr(), module) };
    // 最后释放 DWM 全屏颜色矩阵并恢复系统光标。
    MAG_HANDLE.with(|m| *m.borrow_mut() = None);
}

fn join_privacy_thread(handle: thread::JoinHandle<()>, tid: u32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    loop {
        if tid != 0 {
            // SAFETY: tid 为当前存活的隐私幕布线程编号；重复投递防模态循环丢失 WM_QUIT。
            unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
        }
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        if std::time::Instant::now() >= deadline {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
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
            join_privacy_thread(handle, tid);
        }
        PRIVACY_ACTIVE.store(false, Ordering::Release);
        return Ok(());
    }
    if PRIVACY_ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    // 若先前被本机紧急热键退出，先回收旧线程句柄。
    if let Some(handle) = guard.take() {
        let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
        join_privacy_thread(handle, tid);
    }
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("rf-win-privacy".to_owned())
        .spawn(move || curtain_thread(tx))
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(())) => {
            *guard = Some(handle);
            Ok(())
        }
        Ok(Err(e)) => {
            join_privacy_thread(handle, 0);
            Err(e)
        }
        Err(_) => {
            let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
            join_privacy_thread(handle, tid);
            PRIVACY_ACTIVE.store(false, Ordering::Release);
            Err(PlatformError::Failed("隐私黑屏线程未就绪".to_owned()))
        }
    }
}

/// 查询隐私黑屏是否处于激活态。
pub(crate) fn is_active() -> bool {
    PRIVACY_ACTIVE.load(Ordering::Acquire)
}

/// 若 `MagShowSystemCursor(FALSE)` 导致 `CURSOR_SHOWING` 清零，`screen.rs` 仍应继续绘制有效光标给远端。
pub(crate) fn cursor_hidden() -> bool {
    CURSOR_HIDDEN_BY_MAG.load(Ordering::Acquire)
}

/// 将 Windows 远程无缝切屏叠加窗保持在普通置顶窗与任务栏之上（不抢焦点）。
pub(crate) fn configure_overlay_window(title: &str, order_front: bool) {
    if !order_front || title.is_empty() {
        return;
    }
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide 为以 NUL 结尾的 UTF-16 窗口标题，FindWindowW 返回空指针或匹配窗口句柄。
    let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
    if hwnd.is_null() {
        return;
    }
    // SAFETY: hwnd 为本进程无缝切屏叠加窗；仅提升 Z-order 到 HWND_TOPMOST，不抢焦点不重绘。
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOREDRAW,
        );
    }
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
