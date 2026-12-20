//! Windows 隐私黑屏防窥幕布与解除控制自动熄屏。
//!
//! 四层纵深防漏 + 物理光标完全隐藏 + 零闪烁架构（无需管理员权限，退出自动还原）：
//! 1. **物理硬件光标独立隐藏层（`Magnification.dll` `MagShowSystemCursor(FALSE)`）**：
//!    - 与 `MagSetFullscreenColorEffect` 彻底解耦：即便在 Windows 11 24H2/26300 上全屏颜色矩阵
//!      会影响远端采集而自动跳过，仍保持 `MagShowSystemCursor(FALSE)` 生效，物理显示器上看不到任何
//!      鼠标指针，同时 `GetCursorInfo` 仍向远端采集提供完整光标句柄与坐标；
//! 2. **Per-Monitor-V2 DPI 感知 `WDA_EXCLUDEFROMCAPTURE` 纯黑幕布层**：
//!    - 线程启动即切入 `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`，在 125%/150%/200% 缩放多屏下
//!      严格覆盖 100% 物理虚拟桌面，绝不出现半屏漏出；
//!    - 显式校验 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 成功，处理 `WM_PAINT`、
//!      `WM_ERASEBKGND`、`WM_DPICHANGED`、`WM_WINDOWPOSCHANGING` 与 `WM_DISPLAYCHANGE`；
//!    - 挂载覆盖前台切换、弹窗、菜单、焦点、创建与重排的 `SetWinEventHook` + 50ms 轻量可见窗口
//!      顶层守护，普通应用、任务栏、右键菜单、提示框与悬浮窗均无法露出；
//! 3. **DWM 全屏颜色矩阵（旧版 Win10/11 自动探测）+ 硬件背光与伽马压黑纵深层**：
//!    - 首次启用时自动自检 `MagSetFullscreenColorEffect` 是否会致盲 `BitBlt`（结果缓存，后续切换
//!      毫秒级响应）；若不会致盲则直接启用硬件级全屏颜色矩阵，连同开始菜单/高权限窗一并置零；
//!    - 若当前系统（如 Win11 24H2/26300）上颜色矩阵会致盲采集，则让采集保持 60 FPS DXGI，
//!      同时通过 `\\.\LCD`（`IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS`）将笔记本内置背光降至 0%、
//!      通过 `Dxva2.dll`（DDC/CI）将外接显示器亮度降至最低、并通过每屏 `SetDeviceGammaRamp`
//!      压低硬件扫描输出曲线（退出或紧急热键时精确恢复原始亮度与色彩表）；
//! 4. **输入防篡改护盾 — `WH_MOUSE_LL` / `WH_KEYBOARD_LL`**：
//!    - 仅拦截不带 `INJECT_MARK` 的物理本机键鼠输入（含物理 Win 键），放行远端注入输入，
//!      保留物理 `Ctrl+Alt+Esc` 作为本机紧急解除热键。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::PlatformError;
use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, GENERIC_READ, GENERIC_WRITE, HANDLE, HMODULE, HWND,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, COLORONCOLOR,
    CreateCompatibleDC, CreateDCW, CreateDIBSection, DIB_RGB_COLORS, DISPLAY_DEVICE_ACTIVE,
    DISPLAY_DEVICEW, DeleteDC, DeleteObject, EndPaint, EnumDisplayDevicesW, EnumDisplayMonitors,
    FillRect, GetDC, GetStockObject, HBRUSH, HDC, HMONITOR, PAINTSTRUCT, ReleaseDC, SRCCOPY,
    SelectObject, SetStretchBltMode, StretchBlt,
};

#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetDeviceGammaRamp(hdc: HDC, lp_ramp: *mut c_void) -> i32;
    fn SetDeviceGammaRamp(hdc: HDC, lp_ramp: *const c_void) -> i32;
}
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Power::{
    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_MENU, VK_RCONTROL, VK_RMENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_FOCUS, EVENT_OBJECT_REORDER,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_SWITCHEND, FindWindowW, GW_HWNDPREV, GWL_EXSTYLE,
    GetClassNameW, GetClientRect, GetCursorInfo, GetForegroundWindow, GetMessageW,
    GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId,
    HC_ACTION, HWND_BROADCAST, HWND_TOPMOST, IsWindow, IsWindowVisible, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_UP, LWA_ALPHA, MSG, MSLLHOOKSTRUCT, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW,
    PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW, SC_MONITORPOWER,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOREDRAW, SWP_NOSIZE, SWP_SHOWWINDOW, SWP_FRAMECHANGED, SetLayeredWindowAttributes,
    SetTimer, SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos, SetWindowsHookExW,
    ShowWindowAsync, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW,
    WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOWPOS, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_PAINT,
    WM_QUIT, WM_SYSCOMMAND, WM_TIMER, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    WS_POPUP,
};

/// 与 `input.rs` 中 `WinInjector` 注入事件一致的标记。
const INJECT_MARK: usize = 0x5246_4C57;
const TIMER_KEEP_ON_TOP: usize = 1;
const TIMER_INTERVAL_MS: u32 = 16;
const BOUNDS_RECHECK_TICKS: u32 = 30;

/// `IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS` / `IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS`。
const IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS: u32 = 0x0023_0498;
const IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS: u32 = 0x0023_049C;
const DISPLAYPOLICY_BOTH: u8 = 3;

/// `MAG_EFFECT_PROBE_STATE` 取值：0 = 未探测，1 = 可安全启用，2 = 会致盲远端采集（跳过）。
const MAG_PROBE_UNKNOWN: u8 = 0;
const MAG_PROBE_SAFE: u8 = 1;
const MAG_PROBE_BLINDS_CAPTURE: u8 = 2;

static PRIVACY_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAG_EFFECT_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAG_EFFECT_PROBE_STATE: AtomicU8 = AtomicU8::new(MAG_PROBE_UNKNOWN);
static CURSOR_HIDDEN_BY_MAG: AtomicBool = AtomicBool::new(false);
static LOCAL_CTRL_DOWN: AtomicBool = AtomicBool::new(false);
static LOCAL_ALT_DOWN: AtomicBool = AtomicBool::new(false);
static PRIVACY_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static PRIVACY_HWND: AtomicUsize = AtomicUsize::new(0);
static PRIVACY_GEN: AtomicU64 = AtomicU64::new(0);
static PRIVACY_WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

thread_local! {
    static CURTAIN_HWND: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static LAST_BOUNDS: Cell<(i32, i32, i32, i32)> = const { Cell::new((0, 0, 0, 0)) };
    static TIMER_TICKS: Cell<u32> = const { Cell::new(0) };
    static MAG_HANDLE: RefCell<Option<MagSession>> = const { RefCell::new(None) };
    /// 隐私黑屏期间因反复抢占置顶（如火绒/加速球等悬浮流量窗）而被临时隐藏的小浮窗句柄，退出黑屏时原样恢复。
    static HIDDEN_WIDGETS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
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

/// 统一管理 `Magnification.dll` 生命周期：
/// - 始终独立启用 `MagShowSystemCursor(FALSE)` 隐藏物理显示器硬件光标（不受颜色矩阵探测结果影响）；
/// - 仅在经 `BitBlt` 自检确认不致盲采集的系统上额外启用 `MagSetFullscreenColorEffect`。
struct MagSession {
    module: HMODULE,
    uninit: MagUninitFn,
    set_effect: Option<MagSetEffectFn>,
    get_effect: Option<MagGetEffectFn>,
    show_cursor: Option<MagShowCursorFn>,
    color_active: bool,
    hid_cursor: bool,
}

fn load_proc<F: Copy>(module: HMODULE, name: &[u8]) -> Option<F> {
    // SAFETY: module 为 LoadLibraryW 返回的有效句柄，name 为以 NUL 结尾的 ASCII 导出符号名。
    let raw = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    // SAFETY: F 与目标导出函数的 stdcall 签名一致且与函数指针等宽。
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
    // 单次 StretchBlt 完成全屏 16×16 采样（~15ms），严禁 256 次逐像素 BitBlt 触发 256 次 DWM GPU 同步回读（双显卡下耗时 7.7 秒导致超时与状态乱跳）。
    // SAFETY: mem 有效。
    let _ = unsafe { SetStretchBltMode(mem, COLORONCOLOR) };
    // SAFETY: 目标区域 16×16 在 DIB 范围内，源区域 sw×sh 在主屏范围内。
    let blt_ok = unsafe { StretchBlt(mem, 0, 0, GRID, GRID, screen, 0, 0, sw, sh, SRCCOPY) } != 0;
    let mut sum = 0u64;
    if blt_ok {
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
    blt_ok.then_some(sum)
}

impl MagSession {
    fn try_enable() -> Option<Self> {
        let dll: Vec<u16> = "Magnification.dll\0".encode_utf16().collect();
        // SAFETY: 加载系统内置 Magnification.dll，成功则在 Drop 中 FreeLibrary。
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
        let set_effect = load_proc::<MagSetEffectFn>(module, b"MagSetFullscreenColorEffect\0");
        let get_effect = load_proc::<MagGetEffectFn>(module, b"MagGetFullscreenColorEffect\0");
        let show_cursor = load_proc::<MagShowCursorFn>(module, b"MagShowSystemCursor\0");

        // SAFETY: 初始化当前进程的 Magnification 运行时，退出时配对 MagUninitialize。
        if unsafe { init() } == 0 {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        }

        // 1. 优先独立隐藏物理硬件光标（Win11 24H2/26300 上即使禁用全屏颜色矩阵也完全生效）。
        let mut hid_cursor = false;
        if let Some(sc) = show_cursor {
            // SAFETY: 隐藏物理显示器上的硬件系统光标，Drop 时配对恢复为 TRUE。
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

        // 2. 尝试 DWM 全屏颜色矩阵（按首次探测结果缓存，避免 Win11 24H2+ 每次开关反复闪黑 60ms）。
        let mut color_active = false;
        let probe_state = MAG_EFFECT_PROBE_STATE.load(Ordering::Acquire);
        if probe_state != MAG_PROBE_BLINDS_CAPTURE
            && let Some(set_fx) = set_effect
        {
            let before = if probe_state == MAG_PROBE_UNKNOWN {
                sample_bitblt_luma_sum()
            } else {
                None
            };
            // 先通知 screen.rs 暂切 GDI，防止探测期间 DXGI 采到全黑帧闪现给控制端。
            MAG_EFFECT_ACTIVE.store(true, Ordering::Release);
            // SAFETY: 传入静态合法的 5×5 全黑颜色矩阵。
            if unsafe { set_fx(&BLACK_EFFECT) } != 0 {
                let mut blinds = false;
                if probe_state == MAG_PROBE_UNKNOWN
                    && let Some(prev_sum) = before
                    && prev_sum > 512
                {
                    thread::sleep(Duration::from_millis(60));
                    if let Some(after_sum) = sample_bitblt_luma_sum()
                        && after_sum * 20 < prev_sum
                    {
                        blinds = true;
                    }
                }
                if blinds {
                    // SAFETY: 还原单位矩阵，避免致盲远端采集；保留 MagSession 继续隐藏物理光标。
                    let _ = unsafe { set_fx(&IDENTITY_EFFECT) };
                    MAG_EFFECT_ACTIVE.store(false, Ordering::Release);
                    MAG_EFFECT_PROBE_STATE.store(MAG_PROBE_BLINDS_CAPTURE, Ordering::Release);
                } else {
                    color_active = true;
                    if probe_state == MAG_PROBE_UNKNOWN {
                        MAG_EFFECT_PROBE_STATE.store(MAG_PROBE_SAFE, Ordering::Release);
                    }
                }
            } else {
                MAG_EFFECT_ACTIVE.store(false, Ordering::Release);
            }
        }

        if !hid_cursor && !color_active {
            // SAFETY: 两者均未生效时立即反初始化。
            let _ = unsafe { uninit() };
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        }

        Some(Self {
            module,
            uninit,
            set_effect,
            get_effect,
            show_cursor,
            color_active,
            hid_cursor,
        })
    }

    fn ensure_active(&self) {
        if self.color_active
            && let Some(set_fx) = self.set_effect
        {
            let mut still_black = false;
            if let Some(get_fx) = self.get_effect {
                let mut cur = IDENTITY_EFFECT;
                // SAFETY: cur 为合法可写的 MagColorEffect。
                if unsafe { get_fx(&mut cur) } != 0
                    && cur.transform[0][0] == 0.0
                    && cur.transform[1][1] == 0.0
                    && cur.transform[2][2] == 0.0
                {
                    still_black = true;
                }
            }
            if !still_black {
                // SAFETY: 仅在矩阵被系统重置时重新写入全黑矩阵。
                let _ = unsafe { set_fx(&BLACK_EFFECT) };
            }
        }
        if self.hid_cursor
            && let Some(sc) = self.show_cursor
        {
            // SAFETY: 维持物理光标隐藏（防止显示器热插拔后系统重显硬件光标）。
            let _ = unsafe { sc(0) };
        }
    }
}

impl Drop for MagSession {
    fn drop(&mut self) {
        MAG_EFFECT_ACTIVE.store(false, Ordering::Release);
        CURSOR_HIDDEN_BY_MAG.store(false, Ordering::Release);
        if self.hid_cursor
            && let Some(sc) = self.show_cursor
        {
            // SAFETY: 恢复系统光标显示。
            let _ = unsafe { sc(1) };
        }
        if self.color_active
            && let Some(set_fx) = self.set_effect
        {
            // SAFETY: 还原 DWM 单位颜色矩阵。
            let _ = unsafe { set_fx(&IDENTITY_EFFECT) };
        }
        // SAFETY: 释放 Magnification 运行时。
        let _ = unsafe { (self.uninit)() };
        // SAFETY: 卸载动态加载的 Magnification.dll。
        unsafe { FreeLibrary(self.module) };
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DisplayBrightness {
    policy: u8,
    ac_brightness: u8,
    dc_brightness: u8,
}

/// 通过 `\\.\LCD` 内核视频设备接口直接将笔记本内置面板背光降至 0%（无需管理员权限），
/// 退出或紧急热键时精确恢复原始 AC/DC 亮度；不影响 DXGI/GDI 远端画面亮度。
struct LcdBacklightGuard {
    handle: HANDLE,
    original: DisplayBrightness,
}

impl LcdBacklightGuard {
    fn try_dim() -> Option<Self> {
        let path: Vec<u16> = "\\\\.\\LCD\0".encode_utf16().collect();
        // SAFETY: 打开系统内置 LCD 背光设备句柄，Drop 时配对 CloseHandle。
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut orig = DisplayBrightness::default();
        let mut returned = 0u32;
        // SAFETY: handle 有效，orig 大小为 3 字节与 IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS 匹配。
        let q_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS,
                std::ptr::null(),
                0,
                (&raw mut orig).cast(),
                std::mem::size_of::<DisplayBrightness>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if q_ok == 0 {
            // SAFETY: handle 有效。
            unsafe { CloseHandle(handle) };
            return None;
        }
        let dim = DisplayBrightness {
            policy: DISPLAYPOLICY_BOTH,
            ac_brightness: 0,
            dc_brightness: 0,
        };
        // SAFETY: handle 有效，dim 为合法 3 字节 DISPLAY_BRIGHTNESS 结构体。
        let s_ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS,
                (&raw const dim).cast(),
                std::mem::size_of::<DisplayBrightness>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if s_ok == 0 {
            // SAFETY: handle 有效。
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Self {
            handle,
            original: orig,
        })
    }
}

impl Drop for LcdBacklightGuard {
    fn drop(&mut self) {
        let restore = DisplayBrightness {
            policy: DISPLAYPOLICY_BOTH,
            ac_brightness: self.original.ac_brightness,
            dc_brightness: self.original.dc_brightness,
        };
        let mut returned = 0u32;
        // SAFETY: self.handle 有效，恢复保存的原始背光亮度。
        let _ = unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS,
                (&raw const restore).cast(),
                std::mem::size_of::<DisplayBrightness>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: self.handle 为 CreateFileW 打开的有效句柄。
        unsafe { CloseHandle(self.handle) };
    }
}

/// 逐显示器压低硬件 DAC 伽马曲线（严格位于 DXGI/GDI 采集之后）：
/// 若系统允许全零 LUT（如启用了 `GdiIcmGammaRange`）则直接置零，否则使用 Windows 允许的最暗曲线，
/// 配合背光 0% 纵深遮蔽高权限窗口/开始菜单，退出时精确恢复每块屏原始曲线。
struct GammaDimGuard {
    saved: Vec<(Vec<u16>, [u16; 768])>,
}

impl GammaDimGuard {
    fn try_dim() -> Self {
        let mut saved = Vec::new();
        let driver: Vec<u16> = "DISPLAY\0".encode_utf16().collect();
        let mut idx = 0u32;
        loop {
            let mut dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..DISPLAY_DEVICEW::default()
            };
            // SAFETY: dd.cb 已设为结构大小，EnumDisplayDevicesW 枚举逻辑显示器。
            if unsafe { EnumDisplayDevicesW(std::ptr::null(), idx, &mut dd, 0) } == 0 {
                break;
            }
            idx = idx.saturating_add(1);
            if dd.StateFlags & DISPLAY_DEVICE_ACTIVE == 0 {
                continue;
            }
            let nul_pos = dd
                .DeviceName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(dd.DeviceName.len());
            if nul_pos == 0 {
                continue;
            }
            let mut dev_name = dd.DeviceName[..nul_pos].to_vec();
            dev_name.push(0);
            // SAFETY: driver 与 dev_name 均以 NUL 结尾，返回句柄在本轮末尾 DeleteDC。
            let dc = unsafe {
                CreateDCW(
                    driver.as_ptr(),
                    dev_name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if dc.is_null() {
                continue;
            }
            let mut orig = [0u16; 768];
            // SAFETY: dc 有效，orig 长度严格为 3×256 u16。
            if unsafe { GetDeviceGammaRamp(dc, orig.as_mut_ptr().cast()) } != 0 {
                let zeros = [0u16; 768];
                // SAFETY: dc 有效，zeros 长度严格为 3×256 u16。
                let mut applied = unsafe { SetDeviceGammaRamp(dc, zeros.as_ptr().cast()) } != 0;
                if !applied {
                    let mut crushed = [0u16; 768];
                    for ch in 0..3 {
                        for k in 0..256 {
                            let id = (k * 256) as u32;
                            crushed[ch * 256 + k] = id.saturating_sub(32_000) as u16;
                        }
                    }
                    // SAFETY: dc 有效，crushed 长度严格为 3×256 u16。
                    applied = unsafe { SetDeviceGammaRamp(dc, crushed.as_ptr().cast()) } != 0;
                }
                if applied {
                    saved.push((dev_name, orig));
                }
            }
            // SAFETY: dc 为 CreateDCW 返回的有效句柄。
            unsafe { DeleteDC(dc) };
        }
        Self { saved }
    }
}

impl Drop for GammaDimGuard {
    fn drop(&mut self) {
        let driver: Vec<u16> = "DISPLAY\0".encode_utf16().collect();
        for (dev_name, orig) in &self.saved {
            // SAFETY: driver 与 dev_name 均以 NUL 结尾。
            let dc = unsafe {
                CreateDCW(
                    driver.as_ptr(),
                    dev_name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if dc.is_null() {
                continue;
            }
            // SAFETY: dc 有效，orig 为开启前保存的 3×256 u16 伽马表。
            let _ = unsafe { SetDeviceGammaRamp(dc, orig.as_ptr().cast()) };
            // SAFETY: dc 有效。
            unsafe { DeleteDC(dc) };
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PhysicalMonitor {
    handle: HANDLE,
    description: [u16; 128],
}

type GetNumPhysFn = unsafe extern "system" fn(HMONITOR, *mut u32) -> i32;
type GetPhysFn = unsafe extern "system" fn(HMONITOR, u32, *mut PhysicalMonitor) -> i32;
type DestroyPhysFn = unsafe extern "system" fn(u32, *const PhysicalMonitor) -> i32;
type GetMonBrightFn = unsafe extern "system" fn(HANDLE, *mut u32, *mut u32, *mut u32) -> i32;
type SetMonBrightFn = unsafe extern "system" fn(HANDLE, u32) -> i32;

/// 外接台式显示器 DDC/CI 亮度压暗守护（动态加载 `Dxva2.dll`，仅在外接屏支持 DDC/CI 时生效）。
struct DdcBrightnessGuard {
    module: HMODULE,
    destroy_phys: DestroyPhysFn,
    set_bright: SetMonBrightFn,
    monitors: Vec<(PhysicalMonitor, u32)>,
}

unsafe extern "system" fn collect_hmonitors(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    if !hmon.is_null() && data != 0 {
        // SAFETY: data 指向调用栈上有效的 Vec<HMONITOR>。
        let list = unsafe { &mut *(data as *mut Vec<HMONITOR>) };
        list.push(hmon);
    }
    1
}

impl DdcBrightnessGuard {
    fn try_dim() -> Option<Self> {
        let dll: Vec<u16> = "Dxva2.dll\0".encode_utf16().collect();
        // SAFETY: 动态加载系统内置 Dxva2.dll，Drop 时配对 FreeLibrary。
        let module = unsafe { LoadLibraryW(dll.as_ptr()) };
        if module.is_null() {
            return None;
        }
        let Some(get_num) =
            load_proc::<GetNumPhysFn>(module, b"GetNumberOfPhysicalMonitorsFromHMONITOR\0")
        else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let Some(get_phys) =
            load_proc::<GetPhysFn>(module, b"GetPhysicalMonitorsFromHMONITOR\0")
        else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let Some(destroy_phys) = load_proc::<DestroyPhysFn>(module, b"DestroyPhysicalMonitors\0")
        else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let Some(get_bright) = load_proc::<GetMonBrightFn>(module, b"GetMonitorBrightness\0")
        else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };
        let Some(set_bright) = load_proc::<SetMonBrightFn>(module, b"SetMonitorBrightness\0")
        else {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        };

        let mut hmons: Vec<HMONITOR> = Vec::new();
        // SAFETY: 枚举当前所有显示器的 HMONITOR 句柄。
        let _ = unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(collect_hmonitors),
                (&raw mut hmons) as LPARAM,
            )
        };

        let mut dimmed = Vec::new();
        for hmon in hmons {
            let mut count = 0u32;
            // SAFETY: hmon 来自 EnumDisplayMonitors。
            if unsafe { get_num(hmon, &mut count) } == 0 || count == 0 || count > 16 {
                continue;
            }
            let mut arr = vec![
                PhysicalMonitor {
                    handle: std::ptr::null_mut(),
                    description: [0u16; 128],
                };
                count as usize
            ];
            // SAFETY: arr 容量为 count。
            if unsafe { get_phys(hmon, count, arr.as_mut_ptr()) } == 0 {
                continue;
            }
            for pm in arr {
                let (mut min_b, mut cur_b, mut max_b) = (0u32, 0u32, 0u32);
                // SAFETY: pm.handle 由 GetPhysicalMonitorsFromHMONITOR 返回。
                let got = unsafe { get_bright(pm.handle, &mut min_b, &mut cur_b, &mut max_b) };
                if got != 0 && cur_b > min_b {
                    // SAFETY: 将外接显示器亮度降至硬件最低值。
                    if unsafe { set_bright(pm.handle, min_b) } != 0 {
                        dimmed.push((pm, cur_b));
                        continue;
                    }
                }
                // 未压暗的句柄立即释放，避免句柄泄漏。
                // SAFETY: pm 为单个有效 PhysicalMonitor。
                let _ = unsafe { destroy_phys(1, &pm) };
            }
        }
        if dimmed.is_empty() {
            // SAFETY: module 有效。
            unsafe { FreeLibrary(module) };
            return None;
        }
        Some(Self {
            module,
            destroy_phys,
            set_bright,
            monitors: dimmed,
        })
    }
}

impl Drop for DdcBrightnessGuard {
    fn drop(&mut self) {
        for (pm, orig) in &self.monitors {
            // SAFETY: 恢复外接显示器原始 DDC/CI 亮度。
            let _ = unsafe { (self.set_bright)(pm.handle, *orig) };
            // SAFETY: 释放单个物理显示器句柄。
            let _ = unsafe { (self.destroy_phys)(1, pm) };
        }
        // SAFETY: 卸载 Dxva2.dll。
        unsafe { FreeLibrary(self.module) };
    }
}

fn virtual_desktop_bounds() -> (i32, i32, i32, i32) {
    // SAFETY: GetSystemMetrics 在 Per-Monitor-V2 线程上返回物理像素虚拟桌面坐标。
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    // SAFETY: 同上。
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    // SAFETY: 同上。
    let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
    // SAFETY: 同上。
    let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
    (x, y, w, h)
}

fn is_protected_system_class(class: &str) -> bool {
    matches!(
        class,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "#32768"
            | "tooltips_class32"
            | "MSCTFIME UI"
            | "Default IME"
            | "IME"
            | "Progman"
            | "WorkerW"
            | "Windows.UI.Core.CoreWindow"
            | "ThumbnailDeviceHelperWnd"
    )
}

/// 判断挤到幕布上方的一个外部可见窗口是否属于“主动抢置顶的桌面小浮窗”（如火绒流量球、加速球等）：
/// 仅命中 `WS_EX_TOPMOST | WS_EX_TOOLWINDOW`、面积小于虚拟桌面 15%、非前台焦点且非系统任务栏/菜单/输入法的小浮窗。
fn is_suppressible_floating_widget(win: HWND, desk_bounds: (i32, i32, i32, i32)) -> bool {
    if win.is_null() {
        return false;
    }
    // SAFETY: 只读查询当前前台焦点窗口。
    if unsafe { GetForegroundWindow() } == win {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: 只读查询窗口所属进程编号。
    let _ = unsafe { GetWindowThreadProcessId(win, &mut pid) };
    // SAFETY: 只读查询当前进程编号。
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return false;
    }
    // SAFETY: 只读查询窗口扩展样式。
    let ex = unsafe { GetWindowLongW(win, GWL_EXSTYLE) } as u32;
    if (ex & WS_EX_TOPMOST) == 0 || (ex & WS_EX_TOOLWINDOW) == 0 {
        return false;
    }
    let mut rc = RECT::default();
    // SAFETY: rc 为本栈帧可写矩形。
    if unsafe { GetWindowRect(win, &mut rc) } == 0 {
        return false;
    }
    let ww = i64::from(rc.right - rc.left);
    let wh = i64::from(rc.bottom - rc.top);
    if ww <= 2 || wh <= 2 {
        return false;
    }
    let desk_area = i64::from(desk_bounds.2.max(1)) * i64::from(desk_bounds.3.max(1));
    if ww * wh * 100 >= desk_area * 15 {
        return false;
    }
    let mut buf = [0u16; 96];
    // SAFETY: buf 长度为 96 个 UTF-16 单元。
    let len = unsafe { GetClassNameW(win, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    !is_protected_system_class(&cls)
}

fn restore_hidden_widgets() {
    let saved: Vec<usize> = HIDDEN_WIDGETS.with(|list| std::mem::take(&mut *list.borrow_mut()));
    for raw in saved {
        let h = raw as HWND;
        // SAFETY: 仅对仍存活的窗口句柄调用非阻塞恢复显示，不抢焦点。
        if !h.is_null() && unsafe { IsWindow(h) } != 0 {
            // SAFETY: ShowWindowAsync 跨进程非阻塞恢复原悬浮窗，不触发焦点切换。
            let _ = unsafe { ShowWindowAsync(h, SW_SHOWNOACTIVATE) };
        }
    }
}

/// 扫描 Z-order 中位于幕布上方的可见窗口：
/// - 若发现主动抢占置顶的外部小浮窗（如火绒 `HRNETFLOWTRAY` 每 500ms 强抢置顶导致一闪一闪），
///   立即将其非阻塞隐藏并登记，待解除黑屏时原样恢复，彻底消除周期性闪烁；
/// - 返回幕布上方是否存在任何其他可见窗口（用于决定是否立刻将幕布拉回顶层）。
fn scan_and_suppress_windows_above(hwnd: HWND) -> bool {
    let desk_bounds = LAST_BOUNDS.get();
    let mut any_visible = false;
    let mut cur = hwnd;
    for _ in 0..24 {
        // SAFETY: 只读查询 Z-order 中位于 cur 之前的一个窗口句柄。
        let prev = unsafe { GetWindow(cur, GW_HWNDPREV) };
        if prev.is_null() {
            return any_visible;
        }
        // SAFETY: 只读查询窗口可见态。
        if unsafe { IsWindowVisible(prev) } != 0 {
            any_visible = true;
            if is_suppressible_floating_widget(prev, desk_bounds) {
                let raw = prev as usize;
                // SAFETY: 非阻塞隐藏反复抢占置顶的桌面小浮窗，退出黑屏时通过 restore_hidden_widgets 恢复。
                if unsafe { ShowWindowAsync(prev, SW_HIDE) } != 0 {
                    HIDDEN_WIDGETS.with(|list| {
                        let mut v = list.borrow_mut();
                        if !v.contains(&raw) {
                            v.push(raw);
                        }
                    });
                }
            }
        }
        cur = prev;
    }
    true
}

fn ensure_topmost(hwnd: HWND, sync_bounds: bool) {
    if hwnd.is_null() {
        return;
    }
    if sync_bounds {
        let bounds = virtual_desktop_bounds();
        if LAST_BOUNDS.get() != bounds {
            LAST_BOUNDS.set(bounds);
            // SAFETY: hwnd 为本线程创建的幕布窗口，同步最新物理虚拟桌面尺寸并重绘置顶，不抢焦点。
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    bounds.0,
                    bounds.1,
                    bounds.2,
                    bounds.3,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            return;
        }
    }
    if scan_and_suppress_windows_above(hwnd) {
        // SAFETY: 仅在存在可见窗口挤到幕布上方时立刻拉回顶层，保持纯黑不闪烁。
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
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
    let relevant = if (EVENT_SYSTEM_FOREGROUND..=EVENT_SYSTEM_SWITCHEND).contains(&event) {
        true
    } else if (EVENT_OBJECT_CREATE..=EVENT_OBJECT_REORDER).contains(&event)
        || event == EVENT_OBJECT_FOCUS
    {
        id_object == OBJID_WINDOW
    } else {
        false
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
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: hwnd 有效，与下方 EndPaint 严格配对。
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            if !hdc.is_null() {
                // SAFETY: 获取系统共享纯黑画刷。
                let brush = unsafe { GetStockObject(BLACK_BRUSH) } as HBRUSH;
                // SAFETY: hdc 与 ps.rcPaint 均由 BeginPaint 提供。
                unsafe { FillRect(hdc, &ps.rcPaint, brush) };
                // SAFETY: 与 BeginPaint 配对。
                unsafe { EndPaint(hwnd, &ps) };
            }
            return 0;
        }
        WM_WINDOWPOSCHANGING if PRIVACY_ACTIVE.load(Ordering::Acquire) && lparam != 0 => {
            // SAFETY: WM_WINDOWPOSCHANGING 中 lparam 指向有效的 WINDOWPOS 结构。
            let wp = unsafe { &mut *(lparam as *mut WINDOWPOS) };
            wp.hwndInsertAfter = HWND_TOPMOST;
            wp.flags &= !SWP_HIDEWINDOW;
            return 0;
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            if msg == WM_DISPLAYCHANGE {
                MAG_EFFECT_PROBE_STATE.store(MAG_PROBE_UNKNOWN, Ordering::Release);
            }
            ensure_topmost(hwnd, true);
            MAG_HANDLE.with(|m| {
                if let Some(mag) = m.borrow().as_ref() {
                    mag.ensure_active();
                }
            });
            return 0;
        }
        WM_TIMER if wparam == TIMER_KEEP_ON_TOP => {
            let ticks = TIMER_TICKS.get().wrapping_add(1);
            TIMER_TICKS.set(ticks);
            let sync_bounds = ticks.is_multiple_of(BOUNDS_RECHECK_TICKS);
            ensure_topmost(hwnd, sync_bounds);
            if sync_bounds {
                MAG_HANDLE.with(|m| {
                    if let Some(mag) = m.borrow().as_ref() {
                        mag.ensure_active();
                    }
                });
            }
            return 0;
        }
        WM_CLOSE => {
            // SAFETY: 优雅退出本线程消息循环。
            unsafe { PostQuitMessage(0) };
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
                    let raw_hwnd = PRIVACY_HWND.load(Ordering::Acquire);
                    if raw_hwnd != 0 {
                        // SAFETY: raw_hwnd 为本线程活跃的隐私幕布窗口句柄。
                        unsafe { PostMessageW(raw_hwnd as HWND, WM_CLOSE, 0, 0) };
                    }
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

fn curtain_thread(my_gen: u64, ready: mpsc::Sender<Result<(), PlatformError>>) {
    // 强制本线程切入 Per-Monitor-V2 DPI 感知，确保 125%/150%/200% 高分屏下覆盖 100% 物理桌面。
    // SAFETY: 标准线程级 DPI 感知设置，无资源泄漏风险。
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // SAFETY: GetCurrentThreadId 返回本线程编号。
    let tid = unsafe { GetCurrentThreadId() };
    let mut msg = MSG::default();
    // SAFETY: 建立本线程消息队列，确保外部 PostThreadMessageW(WM_QUIT) 不会丢失。
    unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE) };

    // 1. 启用 Magnification 会话：独立隐藏物理硬件光标 + 探测性启用全屏颜色矩阵。
    let mag = MagSession::try_enable();
    if PRIVACY_GEN.load(Ordering::Acquire) != my_gen {
        drop(mag);
        return;
    }
    let mag_color_active = mag.as_ref().is_some_and(|m| m.color_active);
    MAG_HANDLE.with(|m| *m.borrow_mut() = mag);

    // 2. 创建 Per-Monitor-V2 `WDA_EXCLUDEFROMCAPTURE` 纯黑幕布窗口。
    // SAFETY: 传入空指针获取当前进程模块句柄。
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    // SAFETY: 获取系统内置纯黑画刷句柄（系统共享对象，不需释放）。
    let black_brush = unsafe { GetStockObject(BLACK_BRUSH) };
    let class_name: Vec<u16> = format!("RustFlowsPrivacyCurtain_{my_gen}\0")
        .encode_utf16()
        .collect();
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
    TIMER_TICKS.set(0);
    let ex_style =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
    // 先隐藏创建，完成 LWA_ALPHA 与 WDA_EXCLUDEFROMCAPTURE 校验后再显示，避免首帧闪入远端采集。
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
    // SAFETY: hwnd 有效；alpha=255 保证物理显示器呈现纯黑不透明，同时维持点击穿透。
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) };
    // SAFETY: hwnd 有效；WDA_EXCLUDEFROMCAPTURE 使窗口在 Win10 2004+ / Win11 下对 DXGI / GDI 隐身。
    let wda_ok = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } != 0;
    if !wda_ok && !mag_color_active {
        CURTAIN_HWND.set(std::ptr::null_mut());
        // SAFETY: hwnd 属于本线程。
        unsafe { DestroyWindow(hwnd) };
        // SAFETY: 注销本线程注册的窗口类。
        unsafe { UnregisterClassW(class_name.as_ptr(), module) };
        MAG_HANDLE.with(|m| *m.borrow_mut() = None);
        let _ = ready.send(Err(PlatformError::Failed(
            "当前 Windows 版本不支持免采集黑屏幕布（需 Windows 10 2004 及以上）".to_owned(),
        )));
        return;
    }

    // 3. 硬件纵深压黑层（仅在全屏颜色矩阵未启用时激活）：内置 LCD 背光 0% + 硬件伽马压暗。
    let lcd_guard = if !mag_color_active {
        LcdBacklightGuard::try_dim()
    } else {
        None
    };
    let gamma_guard = if !mag_color_active {
        Some(GammaDimGuard::try_dim())
    } else {
        None
    };

    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_ALT_DOWN.store(false, Ordering::Release);
    PRIVACY_HWND.store(hwnd as usize, Ordering::Release);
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
    // SAFETY: 监听前台切换、菜单、弹窗、对话框与 Alt+Tab，退出时配对 UnhookWinEvent。
    let ev_sys = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_SWITCHEND,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            hook_flags,
        )
    };
    // SAFETY: 监听顶层窗口创建、显示与重排，退出时配对 UnhookWinEvent。
    let ev_obj = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_REORDER,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            hook_flags,
        )
    };
    // SAFETY: 监听焦点转移至置顶窗，退出时配对 UnhookWinEvent。
    let ev_focus = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_FOCUS,
            EVENT_OBJECT_FOCUS,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            hook_flags,
        )
    };

    // SAFETY: hwnd 属于本线程；50ms 轻量检查可见窗口 Z-order 抢占。
    unsafe { SetTimer(hwnd, TIMER_KEEP_ON_TOP, TIMER_INTERVAL_MS, None) };

    // SAFETY: 回调是本模块中的低级鼠标钩子，由本线程消息循环管理并在退出时卸载。
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(privacy_mouse_proc), module, 0) };
    // SAFETY: 回调是本模块中的低级键盘钩子，由本线程消息循环管理并在退出时卸载。
    let kbd_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(privacy_kbd_proc), module, 0) };

    // 先通知调用方就绪（零阻塞），再在幕布线程内部补做外接屏 DDC/CI 亮度压暗。
    let _ = ready.send(Ok(()));

    let ddc_guard = if !mag_color_active && PRIVACY_ACTIVE.load(Ordering::Acquire) {
        DdcBrightnessGuard::try_dim()
    } else {
        None
    };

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

    if PRIVACY_GEN.load(Ordering::Acquire) == my_gen {
        PRIVACY_ACTIVE.store(false, Ordering::Release);
        PRIVACY_THREAD_ID.store(0, Ordering::Release);
        PRIVACY_HWND.store(0, Ordering::Release);
    }
    LOCAL_CTRL_DOWN.store(false, Ordering::Release);
    LOCAL_ALT_DOWN.store(false, Ordering::Release);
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
    if !ev_focus.is_null() {
        // SAFETY: ev_focus 是本线程安装的事件钩子。
        unsafe { UnhookWinEvent(ev_focus) };
    }
    // SAFETY: hwnd 属于本线程。
    unsafe { KillTimer(hwnd, TIMER_KEEP_ON_TOP) };
    // SAFETY: hwnd 属于本线程。
    unsafe { DestroyWindow(hwnd) };
    // SAFETY: 窗口已销毁，注销本线程注册的窗口类。
    unsafe { UnregisterClassW(class_name.as_ptr(), module) };
    // 严格按逆序恢复：曾临时隐藏的置顶小浮窗 → 外接屏 DDC 亮度 → 硬件伽马 → 内置 LCD 背光 → Magnification（光标与颜色矩阵）。
    restore_hidden_widgets();
    drop(ddc_guard);
    drop(gamma_guard);
    drop(lcd_guard);
    MAG_HANDLE.with(|m| *m.borrow_mut() = None);
}

fn join_privacy_thread(handle: thread::JoinHandle<()>, tid: u32, raw_hwnd: usize) {
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        if raw_hwnd != 0 {
            // SAFETY: raw_hwnd 为存活的幕布窗口句柄；WM_CLOSE 触发 PostQuitMessage。
            unsafe { PostMessageW(raw_hwnd as HWND, WM_CLOSE, 0, 0) };
        }
        if tid != 0 {
            // SAFETY: tid 为当前存活的隐私幕布线程编号；重复投递防模态循环丢失 WM_QUIT。
            unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
        }
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// 开启或关闭本机隐私黑屏防窥。
pub(crate) fn set_privacy_screen(enabled: bool) -> Result<(), PlatformError> {
    let mut guard = PRIVACY_WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !enabled {
        PRIVACY_GEN.fetch_add(1, Ordering::AcqRel);
        let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
        let raw_hwnd = PRIVACY_HWND.load(Ordering::Acquire);
        if let Some(handle) = guard.take() {
            join_privacy_thread(handle, tid, raw_hwnd);
        } else {
            if raw_hwnd != 0 {
                // SAFETY: raw_hwnd 为残留幕布窗口句柄，投递 WM_CLOSE 优雅销毁并触发硬件恢复。
                unsafe { PostMessageW(raw_hwnd as HWND, WM_CLOSE, 0, 0) };
            }
            if tid != 0 {
                // SAFETY: tid 为残留幕布线程编号。
                unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
            }
        }
        PRIVACY_ACTIVE.store(false, Ordering::Release);
        MAG_EFFECT_ACTIVE.store(false, Ordering::Release);
        CURSOR_HIDDEN_BY_MAG.store(false, Ordering::Release);
        PRIVACY_THREAD_ID.store(0, Ordering::Release);
        PRIVACY_HWND.store(0, Ordering::Release);
        return Ok(());
    }
    if PRIVACY_ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    // 若先前被本机紧急热键退出，先彻底回收旧线程句柄与硬件状态。
    if let Some(handle) = guard.take() {
        let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
        let raw_hwnd = PRIVACY_HWND.load(Ordering::Acquire);
        join_privacy_thread(handle, tid, raw_hwnd);
    }
    let generation = PRIVACY_GEN.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("rf-win-privacy".to_owned())
        .spawn(move || curtain_thread(generation, tx))
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => {
            *guard = Some(handle);
            Ok(())
        }
        Ok(Err(e)) => {
            join_privacy_thread(handle, 0, 0);
            Err(e)
        }
        Err(_) => {
            PRIVACY_GEN.fetch_add(1, Ordering::AcqRel);
            let tid = PRIVACY_THREAD_ID.load(Ordering::Acquire);
            let raw_hwnd = PRIVACY_HWND.load(Ordering::Acquire);
            join_privacy_thread(handle, tid, raw_hwnd);
            PRIVACY_ACTIVE.store(false, Ordering::Release);
            MAG_EFFECT_ACTIVE.store(false, Ordering::Release);
            Err(PlatformError::Failed("隐私黑屏线程未就绪".to_owned()))
        }
    }
}

/// 查询隐私黑屏是否处于激活态。
pub(crate) fn is_active() -> bool {
    PRIVACY_ACTIVE.load(Ordering::Acquire)
}

/// 仅当 DWM 全屏颜色矩阵处于启用态时，采集需回退到 GDI `BitBlt`；
/// 在 Win11 24H2+ 上使用 `WDA_EXCLUDEFROMCAPTURE` + 背光/伽马压黑时可保持 60 FPS DXGI。
pub(crate) fn needs_gdi_capture() -> bool {
    MAG_EFFECT_ACTIVE.load(Ordering::Acquire)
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

/// 将 Windows 快捷悬浮球窗口设为不出现在任务栏与 Alt+Tab 的置顶工具浮窗（不抢焦点）。
pub(crate) fn configure_orb_window(title: &str, order_front: bool) {
    if title.is_empty() {
        return;
    }
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide 为以 NUL 结尾的 UTF-16 窗口标题。
    let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
    if hwnd.is_null() {
        return;
    }
    // SAFETY: hwnd 属于本进程悬浮球窗口，读取扩展窗口样式安全。
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
    let desired =
        (ex | (WS_EX_TOOLWINDOW as i32) | (WS_EX_TOPMOST as i32)) & !(WS_EX_APPWINDOW as i32);
    if desired != ex {
        // SAFETY: hwnd 属于本进程悬浮球窗口，仅调整工具窗与置顶扩展样式位。
        unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, desired) };
    }
    let mut flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED;
    if order_front {
        flags |= SWP_SHOWWINDOW;
    }
    // SAFETY: hwnd 属于本进程悬浮球窗口，提升到 HWND_TOPMOST 且不抢焦点。
    unsafe {
        SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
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
