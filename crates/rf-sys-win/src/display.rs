//! 枚举显示器（每显示器 DPI 感知）。

use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows_sys::core::BOOL;

use crate::layout::{Layout, Monitor, display_number};

/// 让本进程以每显示器 DPI 感知运行：坐标、采集与注入都使用真实的物理像素。
/// 进程已设置过（例如窗口库已设置）时调用失败，不影响结果。
pub(crate) fn ensure_dpi_aware() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: 传入系统定义的伪句柄常量；失败只表示已经设置过。
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    });
}

unsafe extern "system" fn enum_proc(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: data 是 `enumerate` 传入的 `&mut Vec<Monitor>`，枚举期间独占且有效。
    let out = unsafe { &mut *(data as *mut Vec<Monitor>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: info 是大小正确的 MONITORINFOEXW，cbSize 已设置。
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) } == 0 {
        return 1;
    }
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    // SAFETY: monitor 是枚举回调给出的有效句柄，两个输出指针有效。
    let hr = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let scale = if hr == 0 && dpi_x > 0 {
        f64::from(dpi_x) / 96.0
    } else {
        1.0
    };
    let len = info
        .szDevice
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(info.szDevice.len());
    let name = String::from_utf16_lossy(&info.szDevice[..len]);
    let r = info.monitorInfo.rcMonitor;
    out.push(Monitor {
        // 设备名没有编号时用句柄值区分（同一配置下稳定）。
        id: display_number(&name).unwrap_or(monitor as usize as u32),
        x: r.left,
        y: r.top,
        width: r.right - r.left,
        height: r.bottom - r.top,
        scale,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    });
    1
}

fn enumerate() -> Layout {
    ensure_dpi_aware();
    let mut monitors: Vec<Monitor> = Vec::new();
    // SAFETY: 回调只在本次调用期间被同步调用，data 指向的 Vec 在此期间有效且不被其他代码访问。
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            (&raw mut monitors) as LPARAM,
        )
    };
    Layout::new(monitors)
}

static CACHE: Mutex<Option<(Instant, Layout)>> = Mutex::new(None);

/// 当前显示器布局。刷新时不持有缓存锁，由 UI 轮询与注入器按需刷新。
pub(crate) fn layout() -> Layout {
    {
        let cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, l)) = cache.as_ref()
            && at.elapsed() < Duration::from_secs(2)
        {
            return l.clone();
        }
    }
    let l = enumerate();
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *cache = Some((Instant::now(), l.clone()));
    l
}

/// 零阻塞读取已缓存的显示器布局（专供低级键鼠钩子线程 `rf-win-hooks` 使用）：
/// 一旦初始化后绝不在钩子回调中同步调用 `EnumDisplayMonitors` / `GetDpiForMonitor`，
/// 避免 DWM / 显卡驱动瞬时阻塞触发 Windows `LowLevelHooksTimeout` 导致钩子失效。
pub(crate) fn cached_layout() -> Layout {
    {
        let cache = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, l)) = cache.as_ref() {
            return l.clone();
        }
    }
    layout()
}
