//! 屏幕采集（GDI）。
//!
//! - 在独立线程中约每秒 30 次把显示器画面复制到内存位图（需要时缩小到 `max_width`），并画上鼠标指针；
//! - 画面与上一帧完全相同时不产出新帧，静止的桌面不占用编码与带宽；
//! - 显示器分辨率或位置改变后自动按新尺寸重建；
//! - 已知限制：安全桌面（锁屏、UAC 确认框）不属于用户桌面，普通进程采集到的是旧画面或黑屏。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::{PlatformError, ScreenFrame, ScreenStream};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HALFTONE, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
    SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo,
    GetSystemMetrics, ICONINFO, SM_CXCURSOR, SM_CYCURSOR,
};

use crate::convert::output_size;
use crate::display;
use crate::layout::Monitor;

const INTERVAL: Duration = Duration::from_millis(16);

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
        let screen = unsafe { GetDC(std::ptr::null_mut()) };
        if screen.is_null() {
            return Err(fail("GetDC"));
        }
        // SAFETY: screen 有效。
        let memory = unsafe { CreateCompatibleDC(screen) };
        if memory.is_null() {
            // SAFETY: screen 由 GetDC 取得，尚未释放。
            unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
            return Err(fail("CreateCompatibleDC"));
        }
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
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: info 描述 32 位自上而下位图；bits 接收系统分配的像素内存，随位图释放。
        let bitmap = unsafe {
            CreateDIBSection(
                memory,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            )
        };
        if bitmap.is_null() || bits.is_null() {
            // SAFETY: memory 由 CreateCompatibleDC 创建，尚未删除。
            unsafe { DeleteDC(memory) };
            // SAFETY: screen 由 GetDC 取得，尚未释放。
            unsafe { ReleaseDC(std::ptr::null_mut(), screen) };
            return Err(fail("CreateDIBSection"));
        }
        // SAFETY: 两者有效；返回值是之前选入的对象，在 Drop 中选回。
        let previous = unsafe { SelectObject(memory, bitmap) };
        Ok(Self {
            screen,
            memory,
            bitmap,
            previous,
            bits: bits.cast(),
            source,
            width,
            height,
            cursor_hotspot: None,
        })
    }

    /// 复制一帧到内存位图并画上指针。
    fn grab(&mut self) -> bool {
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
            unsafe { SetBrushOrgEx(self.memory, 0, 0, std::ptr::null_mut()) };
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
        if ok == 0 {
            return false;
        }
        self.draw_cursor();
        true
    }

    fn draw_cursor(&mut self) {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..CURSORINFO::default()
        };
        // SAFETY: ci 大小已设置。
        if unsafe { GetCursorInfo(&mut ci) } == 0
            || (ci.flags & CURSOR_SHOWING == 0 && !crate::privacy::cursor_hidden())
            || ci.hCursor.is_null()
        {
            return;
        }
        let cursor_key = ci.hCursor as isize;
        let (raw_hot_x, raw_hot_y) = match self.cursor_hotspot {
            Some((key, hx, hy)) if key == cursor_key => (hx, hy),
            _ => {
                let mut icon = ICONINFO::default();
                // SAFETY: hCursor 是系统返回的当前指针；成功时 icon 中的两个位图归调用方所有。
                if unsafe { GetIconInfo(ci.hCursor, &mut icon) } == 0 {
                    return;
                }
                for b in [icon.hbmMask, icon.hbmColor] {
                    if !b.is_null() {
                        // SAFETY: GetIconInfo 创建的位图由调用方删除。
                        unsafe { DeleteObject(b) };
                    }
                }
                let hx = icon.xHotspot as i32;
                let hy = icon.yHotspot as i32;
                self.cursor_hotspot = Some((cursor_key, hx, hy));
                (hx, hy)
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
            // SAFETY: SM_CXCURSOR 是只读系统指标。
            let base_w = unsafe { GetSystemMetrics(SM_CXCURSOR) }.max(16);
            // SAFETY: SM_CYCURSOR 是只读系统指标。
            let base_h = unsafe { GetSystemMetrics(SM_CYCURSOR) }.max(16);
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
                std::ptr::null_mut(),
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
        let src = self.raw_slice();
        if src == previous.as_slice() {
            return None;
        }
        previous.resize(src.len(), 0);
        previous.copy_from_slice(src);
        Some(ScreenFrame {
            width: self.width as u32,
            height: self.height as u32,
            stride: self.width as usize * 4,
            data: src.to_vec(),
        })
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
        unsafe { ReleaseDC(std::ptr::null_mut(), self.screen) };
    }
}

struct Shared {
    stop: AtomicBool,
    frame: Mutex<Option<ScreenFrame>>,
}

/// 正在采集的显示器。
pub(crate) struct GdiStream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl ScreenStream for GdiStream {
    fn latest(&mut self) -> Option<ScreenFrame> {
        self.shared
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl Drop for GdiStream {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn find(display: u32) -> Option<Monitor> {
    display::layout().monitor(display).copied()
}

fn run(shared: &Shared, display: u32, max_width: u32, mut grabber: Grabber) {
    let mut previous: Vec<u8> = Vec::new();
    let mut checked = Instant::now();
    while !shared.stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        // 每两秒检查一次显示器是否改变了分辨率或位置。
        if checked.elapsed() > Duration::from_secs(2) {
            checked = Instant::now();
            if let Some(m) = find(display)
                && m != grabber.source
                && let Ok(g) = Grabber::new(m, max_width)
            {
                grabber = g;
                previous.clear();
            }
        }
        if grabber.grab()
            && let Some(frame) = grabber.copy_opaque_frame(&mut previous)
        {
            *shared
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(frame);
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
    // GDI 对象属于创建它的线程，所以在采集线程中创建，并把结果告诉调用方。
    let thread = thread::Builder::new()
        .name("rf-win-capture".to_owned())
        .spawn(move || match Grabber::new(source, max_width) {
            Ok(g) => {
                let _ = ready_tx.send(Ok(()));
                run(&s, display, max_width, g);
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
            }
        })
        .map_err(|e| PlatformError::Failed(e.to_string()))?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(GdiStream {
            shared,
            thread: Some(thread),
        })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => Err(PlatformError::Failed("采集线程未就绪".to_owned())),
    }
}
