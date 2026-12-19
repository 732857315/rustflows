//! 屏幕采集（优先 DXGI 1.2 Desktop Duplication，异常或隐私防窥启用时透明回退 GDI）。
//!
//! - 在独立线程中采集目标显示器并按需缩小到 `max_width`，再叠加鼠标指针；
//! - DXGI 路径在画面与光标均无更新时由 `DXGI_ERROR_WAIT_TIMEOUT` 直接跳过，零额外 CPU 开销；
//! - 画面与上一帧完全相同时不产出新帧，静止桌面不占用编码与带宽；
//! - 隐私防窥开启时主动切回 GDI，避免与 DWM 隐私黑屏自检冲突；关闭或显示器变更后自动重试 DXGI；
//! - 定期或在后端丢失时同步采集线程到当前输入桌面，在 SYSTEM 服务下可跟随 `Default` / `Winlogon`（锁屏、UAC）切换。

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::{PlatformError, ScreenFrame, ScreenStream};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetObjectW, HALFTONE, HBITMAP, HDC, HGDIOBJ,
    ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo,
    GetSystemMetrics, HCURSOR, ICONINFO, SM_CXCURSOR, SM_CYCURSOR,
};

use crate::convert::output_size;
use crate::display;
use crate::dxgi::{AcquireStatus, DxgiGrabber};
use crate::layout::Monitor;

const INTERVAL: Duration = Duration::from_millis(16);
const DXGI_TIMEOUT_MS: u32 = 16;
const DXGI_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const DXGI_BROKEN_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const DARK_RECHECK_INTERVAL: Duration = Duration::from_secs(2);
const DESKTOP_SYNC_INTERVAL: Duration = Duration::from_millis(500);
const MAX_CURSOR_DIM: i32 = 256;

/// 屏幕设备上下文与内存位图。只在创建它的采集线程中使用。
struct Grabber {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    source: Monitor,
    width: i32,
    height: i32,
    /// 缓存最近一次指针句柄对应的热点偏移，避免每帧重复 GetIconInfo + DeleteObject 分配 GDI 位图。
    cursor_hotspot: Option<(isize, i32, i32)>,
}

impl Grabber {
    fn new(source: Monitor, max_width: u32) -> Result<Self, PlatformError> {
        let fail = |what: &str| PlatformError::Failed(format!("无法采集屏幕：{what}"));
        let (width, height) = output_size(source.width, source.height, max_width);
        // SAFETY: 取整个屏幕的设备上下文；在 Drop 中释放。
        let screen = unsafe { GetDC(ptr::null_mut()) };
        if screen.is_null() {
            return Err(fail("GetDC"));
        }
        // SAFETY: screen 有效。
        let memory = unsafe { CreateCompatibleDC(screen) };
        if memory.is_null() {
            // SAFETY: screen 由 GetDC 取得，尚未释放。
            unsafe { ReleaseDC(ptr::null_mut(), screen) };
            return Err(fail("CreateCompatibleDC"));
        }
        let Some((bitmap, bits)) = create_top_down_dib(memory, width, height) else {
            // SAFETY: memory 由 CreateCompatibleDC 创建，尚未删除。
            unsafe { DeleteDC(memory) };
            // SAFETY: screen 由 GetDC 取得，尚未释放。
            unsafe { ReleaseDC(ptr::null_mut(), screen) };
            return Err(fail("CreateDIBSection"));
        };
        // SAFETY: 两者有效；返回值是之前选入的对象，在 Drop 中选回。
        let previous = unsafe { SelectObject(memory, bitmap) };
        Ok(Self {
            screen,
            memory,
            bitmap,
            previous,
            bits,
            source,
            width,
            height,
            cursor_hotspot: None,
        })
    }

    /// 复制一帧到内存位图（不绘制指针）。
    fn grab_raw(&self) -> bool {
        let m = self.source;
        // 不使用 CAPTUREBLT：Windows 10/11 DWM 下 CAPTUREBLT 会导致硬件光标每秒闪烁 30 次且帧率骤降。
        let rop = SRCCOPY;
        let ok = if (self.width, self.height) == (m.width, m.height) {
            // SAFETY: 两个设备上下文有效，目标区域在位图范围内。
            unsafe {
                BitBlt(
                    self.memory,
                    0,
                    0,
                    self.width,
                    self.height,
                    self.screen,
                    m.x,
                    m.y,
                    rop,
                )
            }
        } else {
            // SAFETY: memory 有效；HALFTONE 缩小时画质更好。
            unsafe { SetStretchBltMode(self.memory, HALFTONE) };
            // SAFETY: 设置 HALFTONE 后文档要求重设画刷原点。
            unsafe { SetBrushOrgEx(self.memory, 0, 0, ptr::null_mut()) };
            // SAFETY: 两个设备上下文有效，目标区域在位图范围内。
            unsafe {
                StretchBlt(
                    self.memory,
                    0,
                    0,
                    self.width,
                    self.height,
                    self.screen,
                    m.x,
                    m.y,
                    m.width,
                    m.height,
                    rop,
                )
            }
        };
        ok != 0
    }

    /// 复制一帧到内存位图并画上指针。
    fn grab(&mut self) -> bool {
        if !self.grab_raw() {
            return false;
        }
        self.draw_cursor();
        true
    }

    fn draw_cursor(&mut self) {
        let Some(ci) = active_cursor_info() else {
            return;
        };
        let cursor_key = ci.hCursor as isize;
        let (raw_hot_x, raw_hot_y) = match self.cursor_hotspot {
            Some((key, hx, hy)) if key == cursor_key => (hx, hy),
            _ => {
                let Some(metrics) = query_cursor_metrics(ci.hCursor) else {
                    return;
                };
                self.cursor_hotspot = Some((cursor_key, metrics.hot_x, metrics.hot_y));
                (metrics.hot_x, metrics.hot_y)
            }
        };
        let m = self.source;
        let sx = f64::from(self.width) / f64::from(m.width);
        let sy = f64::from(self.height) / f64::from(m.height);
        let hot_x = (f64::from(raw_hot_x) * sx).round() as i32;
        let hot_y = (f64::from(raw_hot_y) * sy).round() as i32;
        let x = (f64::from(ci.ptScreenPos.x - m.x) * sx).round() as i32 - hot_x;
        let y = (f64::from(ci.ptScreenPos.y - m.y) * sy).round() as i32 - hot_y;
        if x < -64 || y < -64 || x > self.width || y > self.height {
            return;
        }
        // 缩放采集时同步缩放指针尺寸，保持热点与画面比例一致。
        let (draw_w, draw_h) = if (self.width, self.height) == (m.width, m.height) {
            (0, 0)
        } else {
            let (base_w, base_h) = system_cursor_size();
            (
                (f64::from(base_w) * sx).round().max(8.0) as i32,
                (f64::from(base_h) * sy).round().max(8.0) as i32,
            )
        };
        // SAFETY: memory 有效，hCursor 有效；按对应缩放尺寸绘制指针。
        unsafe {
            DrawIconEx(
                self.memory,
                x,
                y,
                ci.hCursor,
                draw_w,
                draw_h,
                0,
                ptr::null_mut(),
                DI_NORMAL,
            )
        };
    }

    /// 原始位图切片（BGRA，尚未强制改写 alpha，用于零拷贝快速判重）。
    fn raw_slice(&self) -> &[u8] {
        let len = self.width as usize * self.height as usize * 4;
        // SAFETY: bits 指向 CreateDIBSection 分配的 width×height×4 字节，位图存活期间有效；
        // GDI 操作都在本线程同步完成，读取时没有并发写入。
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }

    /// 仅当画面变化时复制到新帧缓冲区（GPU 渲染与截图均强制不透明 alpha，省去每帧 200 万像素逐点循环）。
    fn copy_opaque_frame(&self, previous: &mut Vec<u8>) -> Option<ScreenFrame> {
        dedup_frame(self.raw_slice(), self.width, self.height, previous)
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        // SAFETY: 选回原来的对象后位图才能删除。
        unsafe { SelectObject(self.memory, self.previous) };
        // SAFETY: bitmap 由 CreateDIBSection 创建，已不再被选入。
        unsafe { DeleteObject(self.bitmap) };
        // SAFETY: memory 由 CreateCompatibleDC 创建。
        unsafe { DeleteDC(self.memory) };
        // SAFETY: screen 由 GetDC(NULL) 取得。
        unsafe { ReleaseDC(ptr::null_mut(), self.screen) };
    }
}

#[derive(Clone, Copy)]
struct CursorMetrics {
    hot_x: i32,
    hot_y: i32,
    width: i32,
    height: i32,
}

/// 面向 DXGI 帧的小尺寸临时 DIB 光标叠加器（仅拷贝光标矩形区域，保留 XOR/Alpha 细节）。
struct CursorOverlay {
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    cap_w: i32,
    cap_h: i32,
    cached: Option<(isize, CursorMetrics)>,
}

impl CursorOverlay {
    fn new() -> Self {
        Self {
            memory: ptr::null_mut(),
            bitmap: ptr::null_mut(),
            previous: ptr::null_mut(),
            bits: ptr::null_mut(),
            cap_w: 0,
            cap_h: 0,
            cached: None,
        }
    }

    fn ensure_surface(&mut self, min_w: i32, min_h: i32) -> bool {
        if !self.bits.is_null() && self.cap_w >= min_w && self.cap_h >= min_h {
            return true;
        }
        let target_w = min_w.clamp(64, MAX_CURSOR_DIM).max(self.cap_w);
        let target_h = min_h.clamp(64, MAX_CURSOR_DIM).max(self.cap_h);
        if self.memory.is_null() {
            // SAFETY: 传入 null 创建与当前屏幕兼容的内存设备上下文；在 Drop 中删除。
            self.memory = unsafe { CreateCompatibleDC(ptr::null_mut()) };
            if self.memory.is_null() {
                return false;
            }
        }
        let Some((bitmap, bits)) = create_top_down_dib(self.memory, target_w, target_h) else {
            return false;
        };
        if !self.bitmap.is_null() {
            // SAFETY: 选回先前对象后才能删除旧位图。
            unsafe { SelectObject(self.memory, self.previous) };
            // SAFETY: 旧位图已不再被选入。
            unsafe { DeleteObject(self.bitmap) };
        }
        // SAFETY: 两者有效；记录先前对象以便释放时选回。
        self.previous = unsafe { SelectObject(self.memory, bitmap) };
        self.bitmap = bitmap;
        self.bits = bits;
        self.cap_w = target_w;
        self.cap_h = target_h;
        true
    }

    fn draw_onto(&mut self, buf: &mut [u8], width: i32, height: i32, source: Monitor) {
        if width <= 0 || height <= 0 || source.width <= 0 || source.height <= 0 {
            return;
        }
        let Some(ci) = active_cursor_info() else {
            return;
        };
        let key = ci.hCursor as isize;
        let metrics = match self.cached {
            Some((k, m)) if k == key => m,
            _ => {
                let Some(m) = query_cursor_metrics(ci.hCursor) else {
                    return;
                };
                self.cached = Some((key, m));
                m
            }
        };
        let sx = f64::from(width) / f64::from(source.width);
        let sy = f64::from(height) / f64::from(source.height);
        let (draw_w, draw_h) = if (width, height) == (source.width, source.height) {
            (
                metrics.width.clamp(1, MAX_CURSOR_DIM),
                metrics.height.clamp(1, MAX_CURSOR_DIM),
            )
        } else {
            (
                (f64::from(metrics.width) * sx).round().clamp(8.0, f64::from(MAX_CURSOR_DIM))
                    as i32,
                (f64::from(metrics.height) * sy).round().clamp(8.0, f64::from(MAX_CURSOR_DIM))
                    as i32,
            )
        };
        let hot_x = (f64::from(metrics.hot_x) * sx).round() as i32;
        let hot_y = (f64::from(metrics.hot_y) * sy).round() as i32;
        let x = (f64::from(ci.ptScreenPos.x - source.x) * sx).round() as i32 - hot_x;
        let y = (f64::from(ci.ptScreenPos.y - source.y) * sy).round() as i32 - hot_y;

        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + draw_w).min(width);
        let y1 = (y + draw_h).min(height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let pw = x1 - x0;
        let ph = y1 - y0;
        if !self.ensure_surface(pw, ph) {
            return;
        }

        let frame_stride = width as usize * 4;
        let scratch_stride = self.cap_w as usize * 4;
        let scratch_len = scratch_stride * self.cap_h as usize;
        if buf.len() < frame_stride * height as usize {
            return;
        }
        let patch_bytes = pw as usize * 4;
        {
            // SAFETY: `bits` 指向 `cap_w × cap_h × 4` 字节的 DIB 内存，仅本线程独占访问。
            let scratch = unsafe { std::slice::from_raw_parts_mut(self.bits, scratch_len) };
            for row in 0..ph as usize {
                let src_off = (y0 as usize + row) * frame_stride + x0 as usize * 4;
                let dst_off = row * scratch_stride;
                scratch[dst_off..dst_off + patch_bytes]
                    .copy_from_slice(&buf[src_off..src_off + patch_bytes]);
            }
        }
        // SAFETY: `memory` 与 `hCursor` 均有效，GDI 自动裁剪超出位图边界的区域。
        let drawn = unsafe {
            DrawIconEx(
                self.memory,
                x - x0,
                y - y0,
                ci.hCursor,
                draw_w,
                draw_h,
                0,
                ptr::null_mut(),
                DI_NORMAL,
            )
        };
        if drawn == 0 {
            return;
        }
        // SAFETY: `DrawIconEx` 在内存 DIB 上同步完成，`bits` 在本线程可读且无并发写入。
        let scratch = unsafe { std::slice::from_raw_parts(self.bits, scratch_len) };
        for row in 0..ph as usize {
            let src_off = row * scratch_stride;
            let dst_off = (y0 as usize + row) * frame_stride + x0 as usize * 4;
            let s_row = &scratch[src_off..src_off + patch_bytes];
            let d_row = &mut buf[dst_off..dst_off + patch_bytes];
            for (d_px, s_px) in d_row.chunks_exact_mut(4).zip(s_row.chunks_exact(4)) {
                d_px[0] = s_px[0];
                d_px[1] = s_px[1];
                d_px[2] = s_px[2];
                d_px[3] = 0xFF;
            }
        }
    }
}

impl Drop for CursorOverlay {
    fn drop(&mut self) {
        if !self.bitmap.is_null() {
            // SAFETY: 选回旧对象后才能删除位图。
            unsafe { SelectObject(self.memory, self.previous) };
            // SAFETY: `bitmap` 由 `CreateDIBSection` 创建且已不再被选入。
            unsafe { DeleteObject(self.bitmap) };
        }
        if !self.memory.is_null() {
            // SAFETY: `memory` 由 `CreateCompatibleDC` 创建。
            unsafe { DeleteDC(self.memory) };
        }
    }
}

fn create_top_down_dib(memory: HDC, width: i32, height: i32) -> Option<(HBITMAP, *mut u8)> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // 负高度：自上而下的行顺序，与 ScreenFrame 一致。
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..BITMAPINFOHEADER::default()
        },
        ..BITMAPINFO::default()
    };
    let mut bits: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: info 描述 32 位自上而下位图；bits 接收系统分配的像素内存，随位图释放。
    let bitmap = unsafe {
        CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0)
    };
    if bitmap.is_null() || bits.is_null() {
        None
    } else {
        Some((bitmap, bits.cast()))
    }
}

fn active_cursor_info() -> Option<CURSORINFO> {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..CURSORINFO::default()
    };
    // SAFETY: ci 大小已设置。
    if unsafe { GetCursorInfo(&mut ci) } == 0
        || (ci.flags & CURSOR_SHOWING == 0 && !crate::privacy::cursor_hidden())
        || ci.hCursor.is_null()
    {
        return None;
    }
    Some(ci)
}

fn system_cursor_size() -> (i32, i32) {
    // SAFETY: SM_CXCURSOR 是只读系统指标。
    let w = unsafe { GetSystemMetrics(SM_CXCURSOR) }.max(16);
    // SAFETY: SM_CYCURSOR 是只读系统指标。
    let h = unsafe { GetSystemMetrics(SM_CYCURSOR) }.max(16);
    (w, h)
}

fn query_cursor_metrics(cursor: HCURSOR) -> Option<CursorMetrics> {
    let mut icon = ICONINFO::default();
    // SAFETY: `cursor` 是系统返回的当前指针；成功时 icon 中的位图归调用方所有。
    if unsafe { GetIconInfo(cursor, &mut icon) } == 0 {
        return None;
    }
    let (mut width, mut height) = system_cursor_size();
    let probe = if !icon.hbmColor.is_null() {
        (icon.hbmColor, false)
    } else {
        (icon.hbmMask, true)
    };
    if !probe.0.is_null() {
        let mut bmp = BITMAP::default();
        // SAFETY: `probe.0` 为有效 `HBITMAP`，`bmp` 大小正确。
        let got = unsafe {
            GetObjectW(
                probe.0,
                std::mem::size_of::<BITMAP>() as i32,
                (&raw mut bmp).cast(),
            )
        };
        if got > 0 && bmp.bmWidth > 0 && bmp.bmHeight != 0 {
            width = bmp.bmWidth;
            let raw_h = bmp.bmHeight.abs();
            height = if probe.1 { (raw_h / 2).max(1) } else { raw_h };
        }
    }
    for b in [icon.hbmMask, icon.hbmColor] {
        if !b.is_null() {
            // SAFETY: GetIconInfo 创建的位图由调用方删除。
            unsafe { DeleteObject(b) };
        }
    }
    Some(CursorMetrics {
        hot_x: icon.xHotspot as i32,
        hot_y: icon.yHotspot as i32,
        width: width.clamp(1, MAX_CURSOR_DIM),
        height: height.clamp(1, MAX_CURSOR_DIM),
    })
}

/// 在 BGRA 图像内部均匀采样 4×4 共 16 个像素点；若全部通道 `<= 2`（全黑）则返回 `true`。
fn all_samples_dark(bgra: &[u8], width: i32, height: i32) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let (w, h) = (width as usize, height as usize);
    if bgra.len() < w.saturating_mul(h).saturating_mul(4) {
        return false;
    }
    for row in 0..4usize {
        let y = ((row + 1) * h / 5).min(h - 1);
        for col in 0..4usize {
            let x = ((col + 1) * w / 5).min(w - 1);
            let off = (y * w + x) * 4;
            let (b, g, r) = (bgra[off], bgra[off + 1], bgra[off + 2]);
            if r > 2 || g > 2 || b > 2 {
                return false;
            }
        }
    }
    true
}

/// 在 BGRA 图像内部均匀采样 4×4 共 16 个像素点；若任一点存在 `> 12` 的通道则返回 `true`。
fn any_sample_bright(bgra: &[u8], width: i32, height: i32) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let (w, h) = (width as usize, height as usize);
    if bgra.len() < w.saturating_mul(h).saturating_mul(4) {
        return false;
    }
    for row in 0..4usize {
        let y = ((row + 1) * h / 5).min(h - 1);
        for col in 0..4usize {
            let x = ((col + 1) * w / 5).min(w - 1);
            let off = (y * w + x) * 4;
            let (b, g, r) = (bgra[off], bgra[off + 1], bgra[off + 2]);
            if r > 12 || g > 12 || b > 12 {
                return true;
            }
        }
    }
    false
}

/// 刚打开 DXGI 且尚未发布过帧时，做一次 GDI 首帧种子采集，避免静止桌面等待首个 DWM 呈现。
fn seed_gdi_if_empty(shared: &Shared, source: Monitor, max_width: u32, previous: &mut Vec<u8>) {
    if !previous.is_empty() {
        return;
    }
    if let Ok(mut gdi) = Grabber::new(source, max_width)
        && gdi.grab()
        && let Some(frame) = gdi.copy_opaque_frame(previous)
    {
        shared.publish(frame);
    }
}

fn prepare_dxgi_if_active(
    backend: &Option<CaptureBackend>,
    shared: &Shared,
    source: Monitor,
    max_width: u32,
    previous: &mut Vec<u8>,
    first_dxgi_verified: &mut bool,
    dark_checked_at: &mut Option<Instant>,
) {
    if matches!(backend, Some(CaptureBackend::Dxgi(_))) {
        *first_dxgi_verified = false;
        *dark_checked_at = None;
        seed_gdi_if_empty(shared, source, max_width, previous);
    }
}

fn dedup_frame(src: &[u8], width: i32, height: i32, previous: &mut Vec<u8>) -> Option<ScreenFrame> {
    if src == previous.as_slice() {
        return None;
    }
    previous.resize(src.len(), 0);
    previous.copy_from_slice(src);
    Some(ScreenFrame {
        width: width as u32,
        height: height as u32,
        stride: width as usize * 4,
        data: src.to_vec(),
    })
}

enum CaptureBackend {
    Dxgi(DxgiGrabber),
    Gdi(Grabber),
}

fn open_backend(
    source: Monitor,
    max_width: u32,
    privacy_on: bool,
    dxgi_retry_at: &mut Option<Instant>,
) -> Result<CaptureBackend, PlatformError> {
    if !privacy_on && dxgi_retry_at.is_none_or(|t| Instant::now() >= t) {
        if let Ok(dxgi) = DxgiGrabber::new(source, max_width) {
            *dxgi_retry_at = None;
            return Ok(CaptureBackend::Dxgi(dxgi));
        }
        *dxgi_retry_at = Some(Instant::now() + DXGI_RETRY_INTERVAL);
    }
    Grabber::new(source, max_width).map(CaptureBackend::Gdi)
}

struct Shared {
    stop: AtomicBool,
    frame: Mutex<Option<ScreenFrame>>,
}

impl Shared {
    fn publish(&self, frame: ScreenFrame) {
        *self.frame.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
    }
}

/// 正在采集的显示器。
pub(crate) struct CaptureStream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl ScreenStream for CaptureStream {
    fn latest(&mut self) -> Option<ScreenFrame> {
        self.shared
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_millis(250);
            while !t.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

fn find(display: u32) -> Option<Monitor> {
    display::layout().monitor(display).copied()
}

fn run(
    shared: &Shared,
    display: u32,
    max_width: u32,
    mut source: Monitor,
    initial: CaptureBackend,
    mut dxgi_retry_at: Option<Instant>,
    mut previous: Vec<u8>,
) {
    let mut backend = Some(initial);
    let mut cursor = CursorOverlay::new();
    let mut work_buf: Vec<u8> = Vec::new();
    let mut last_dxgi_raw: Vec<u8> = Vec::new();
    let mut last_dxgi_dims: (i32, i32) = (0, 0);
    let mut last_cursor_pos: Option<(i32, i32)> = None;
    let mut checked = Instant::now();
    let mut desktop_checked = Instant::now();
    let mut was_gdi_privacy = crate::privacy::needs_gdi_capture();
    let mut first_dxgi_verified = false;
    let mut dark_checked_at: Option<Instant> = None;

    while !shared.stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        let privacy_gdi = crate::privacy::needs_gdi_capture();
        if privacy_gdi {
            if matches!(backend, Some(CaptureBackend::Dxgi(_))) {
                drop(backend.take());
                previous.clear();
                last_dxgi_raw.clear();
                backend = Grabber::new(source, max_width).ok().map(CaptureBackend::Gdi);
            }
            was_gdi_privacy = true;
        } else if was_gdi_privacy {
            was_gdi_privacy = false;
            dxgi_retry_at = Some(Instant::now());
        }

        // 每 500ms 或后端缺失时同步到当前输入桌面（如 Default <-> Winlogon 锁屏/UAC 切换）。
        if backend.is_none() || desktop_checked.elapsed() >= DESKTOP_SYNC_INTERVAL {
            desktop_checked = Instant::now();
            if crate::service::sync_thread_to_input_desktop() {
                drop(backend.take());
                cursor = CursorOverlay::new();
                previous.clear();
                dxgi_retry_at = None;
                if let Some(m) = find(display) {
                    source = m;
                }
                backend = open_backend(source, max_width, privacy_gdi, &mut dxgi_retry_at).ok();
                prepare_dxgi_if_active(
                    &backend,
                    shared,
                    source,
                    max_width,
                    &mut previous,
                    &mut first_dxgi_verified,
                    &mut dark_checked_at,
                );
            }
        }

        // 每两秒检查一次显示器是否改变了分辨率或位置。
        if checked.elapsed() > Duration::from_secs(2) {
            checked = Instant::now();
            if let Some(m) = find(display)
                && m != source
            {
                source = m;
                previous.clear();
                drop(backend.take());
                dxgi_retry_at = None;
                backend = open_backend(source, max_width, privacy_gdi, &mut dxgi_retry_at).ok();
                prepare_dxgi_if_active(
                    &backend,
                    shared,
                    source,
                    max_width,
                    &mut previous,
                    &mut first_dxgi_verified,
                    &mut dark_checked_at,
                );
            }
        }

        // 若当前处于 GDI 回退且重试间隔已到，尝试切回 DXGI。
        if !privacy_gdi
            && matches!(backend, Some(CaptureBackend::Gdi(_)))
            && dxgi_retry_at.is_some_and(|t| Instant::now() >= t)
        {
            match DxgiGrabber::new(source, max_width) {
                Ok(dxgi) => {
                    backend = Some(CaptureBackend::Dxgi(dxgi));
                    dxgi_retry_at = None;
                    prepare_dxgi_if_active(
                        &backend,
                        shared,
                        source,
                        max_width,
                        &mut previous,
                        &mut first_dxgi_verified,
                        &mut dark_checked_at,
                    );
                }
                Err(_) => {
                    dxgi_retry_at = Some(Instant::now() + DXGI_RETRY_INTERVAL);
                }
            }
        }

        match backend.as_mut() {
            Some(CaptureBackend::Dxgi(dxgi)) => match dxgi.acquire(DXGI_TIMEOUT_MS, &mut work_buf) {
                AcquireStatus::Timeout => {
                    // 隐私防窥隐藏物理硬件光标时，静止桌面上单纯移动鼠标可能不会触发 DXGI 新帧，
                    // 此处按需基于最近一帧纯净画面重绘光标，确保远端指针始终 60 FPS 跟手。
                    if crate::privacy::is_active()
                        && !last_dxgi_raw.is_empty()
                        && let Some(ci) = active_cursor_info()
                    {
                        let pos = (ci.ptScreenPos.x, ci.ptScreenPos.y);
                        if last_cursor_pos != Some(pos) {
                            last_cursor_pos = Some(pos);
                            work_buf.resize(last_dxgi_raw.len(), 0);
                            work_buf.copy_from_slice(&last_dxgi_raw);
                            let (w, h) = last_dxgi_dims;
                            cursor.draw_onto(&mut work_buf, w, h, source);
                            if let Some(frame) = dedup_frame(&work_buf, w, h, &mut previous) {
                                shared.publish(frame);
                            }
                        }
                    }
                    continue;
                }
                AcquireStatus::Lost => {
                    drop(backend.take());
                    desktop_checked = Instant::now();
                    if crate::service::sync_thread_to_input_desktop() {
                        cursor = CursorOverlay::new();
                        previous.clear();
                        dxgi_retry_at = None;
                        if let Some(m) = find(display) {
                            source = m;
                        }
                        backend =
                            open_backend(source, max_width, privacy_gdi, &mut dxgi_retry_at).ok();
                        prepare_dxgi_if_active(
                            &backend,
                            shared,
                            source,
                            max_width,
                            &mut previous,
                            &mut first_dxgi_verified,
                            &mut dark_checked_at,
                        );
                    } else {
                        dxgi_retry_at = Some(Instant::now() + DXGI_RETRY_INTERVAL);
                        backend = Grabber::new(source, max_width).ok().map(CaptureBackend::Gdi);
                    }
                    continue;
                }
                AcquireStatus::Frame => {
                    let (w, h, has_base) = (dxgi.width(), dxgi.height(), dxgi.has_base());
                    if !first_dxgi_verified && has_base {
                        if all_samples_dark(&work_buf, w, h) {
                            let due = dark_checked_at
                                .is_none_or(|t| t.elapsed() >= DARK_RECHECK_INTERVAL);
                            if due
                                && let Ok(mut gdi) = Grabber::new(source, max_width)
                                && gdi.grab_raw()
                            {
                                dark_checked_at = Some(Instant::now());
                                if any_sample_bright(gdi.raw_slice(), gdi.width, gdi.height) {
                                    gdi.draw_cursor();
                                    if let Some(frame) = gdi.copy_opaque_frame(&mut previous) {
                                        shared.publish(frame);
                                    }
                                    drop(backend.take());
                                    dxgi_retry_at =
                                        Some(Instant::now() + DXGI_BROKEN_RETRY_INTERVAL);
                                    backend = Some(CaptureBackend::Gdi(gdi));
                                    continue;
                                }
                            }
                        } else {
                            first_dxgi_verified = true;
                            dark_checked_at = None;
                        }
                    }
                    if crate::privacy::is_active() {
                        last_dxgi_raw.resize(work_buf.len(), 0);
                        last_dxgi_raw.copy_from_slice(&work_buf);
                        last_dxgi_dims = (w, h);
                        last_cursor_pos =
                            active_cursor_info().map(|ci| (ci.ptScreenPos.x, ci.ptScreenPos.y));
                    } else if !last_dxgi_raw.is_empty() {
                        last_dxgi_raw.clear();
                        last_cursor_pos = None;
                    }
                    cursor.draw_onto(&mut work_buf, w, h, source);
                    if let Some(frame) = dedup_frame(&work_buf, w, h, &mut previous) {
                        shared.publish(frame);
                    }
                }
            },
            Some(CaptureBackend::Gdi(gdi)) => {
                if gdi.grab()
                    && let Some(frame) = gdi.copy_opaque_frame(&mut previous)
                {
                    shared.publish(frame);
                }
            }
            None => {
                thread::sleep(Duration::from_millis(50));
                if let Some(m) = find(display) {
                    source = m;
                }
                backend = open_backend(source, max_width, privacy_gdi, &mut dxgi_retry_at).ok();
                prepare_dxgi_if_active(
                    &backend,
                    shared,
                    source,
                    max_width,
                    &mut previous,
                    &mut first_dxgi_verified,
                    &mut dark_checked_at,
                );
                continue;
            }
        }
        thread::sleep(INTERVAL.saturating_sub(started.elapsed()));
    }
}

/// 开始采集显示器 `display`。
pub(crate) fn start(display: u32, max_width: u32) -> Result<Box<dyn ScreenStream>, PlatformError> {
    let source = find(display).ok_or_else(|| PlatformError::Failed("没有显示器".to_owned()))?;
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        frame: Mutex::new(None),
    });
    let s = shared.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    // DXGI/GDI 对象均在采集线程中创建与销毁，并把结果告诉调用方。
    let thread = thread::Builder::new()
        .name("rf-win-capture".to_owned())
        .spawn(move || {
            let _ = crate::service::sync_thread_to_input_desktop();
            let mut dxgi_retry_at = None;
            let privacy_gdi = crate::privacy::needs_gdi_capture();
            match open_backend(source, max_width, privacy_gdi, &mut dxgi_retry_at) {
                Ok(b) => {
                    let mut previous = Vec::new();
                    if matches!(b, CaptureBackend::Dxgi(_)) {
                        seed_gdi_if_empty(&s, source, max_width, &mut previous);
                    }
                    let _ = ready_tx.send(Ok(()));
                    run(&s, display, max_width, source, b, dxgi_retry_at, previous);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(Box::new(CaptureStream {
            shared,
            thread: Some(thread),
        })),
        Ok(Err(e)) => {
            shared.stop.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(200);
            while !thread.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
            Err(e)
        }
        Err(_) => {
            shared.stop.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(200);
            while !thread.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
            Err(PlatformError::Failed("采集线程初始化超时或未就绪".to_owned()))
        }
    }
}
