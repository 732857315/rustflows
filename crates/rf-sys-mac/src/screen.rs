//! 屏幕采集：CGDisplayStream 在系统的派发队列上回调，交出已按目标尺寸缩放的 IOSurface 帧。
//!
//! - 回调是一个 Objective-C block。这里按 block ABI 构造一个“全局 block”：系统复制它时直接
//!   返回同一个指针、从不释放，block 的内存由 [`MacScreenStream`] 拥有；
//! - 回调把 IOSurface 的像素复制到共享缓冲区，采集方通过 [`ScreenStream::latest`] 取最新一帧；
//! - 停止时先 `CGDisplayStreamStop`，等系统交出“已停止”回调后才释放 block 与共享状态；
//!   超时等不到时宁可泄漏这一小块内存，也不在回调可能仍在执行时释放。

use std::ffi::{c_char, c_int, c_ulong, c_void};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use rf_platform_api::{PlatformError, ScreenFrame, ScreenStream};

use crate::ffi;

type CFTypeRef = *const c_void;
type IOSurfaceRef = *mut c_void;
type DispatchQueue = *mut c_void;

const BGRA: i32 = 0x4247_5241; // 'BGRA'
const FRAME_COMPLETE: i32 = 0;
const FRAME_STOPPED: i32 = 3;
const LOCK_READ_ONLY: u32 = 1;
const NUMBER_DOUBLE: c_int = 13; // kCFNumberDoubleType
const BLOCK_IS_GLOBAL: c_int = 1 << 28;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayStreamCreateWithDispatchQueue(
        display: u32,
        output_width: usize,
        output_height: usize,
        pixel_format: i32,
        properties: CFTypeRef,
        queue: DispatchQueue,
        handler: *const HandlerBlock,
    ) -> *mut c_void;
    fn CGDisplayStreamStart(stream: *mut c_void) -> i32;
    fn CGDisplayStreamStop(stream: *mut c_void) -> i32;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGDisplayPixelsHigh(display: u32) -> usize;
    static kCGDisplayStreamMinimumFrameTime: CFTypeRef;
    static kCGDisplayStreamShowCursor: CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFNumberCreate(allocator: CFTypeRef, kind: c_int, value: *const c_void) -> CFTypeRef;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceLock(surface: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(surface: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(surface: IOSurfaceRef) -> *const u8;
    fn IOSurfaceGetBytesPerRow(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetWidth(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetHeight(surface: IOSurfaceRef) -> usize;
}

// libdispatch 与 block 运行时都在 libSystem 中。
unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_release(object: *mut c_void);
    static _NSConcreteGlobalBlock: [*const c_void; 32];
}

/// 回调共享的状态。
struct Shared {
    display_rect: ffi::CGRect,
    frame: Mutex<Option<ScreenFrame>>,
    /// 复用上一帧未被消费而被覆盖的像素缓冲，避免 60Hz 采集时反复分配 8MB+ 内存块。
    spare: Mutex<Vec<u8>>,
    stopped: Mutex<bool>,
    stopped_cv: Condvar,
}

impl Shared {
    fn new(display_rect: ffi::CGRect) -> Self {
        Self {
            display_rect,
            frame: Mutex::new(None),
            spare: Mutex::new(Vec::new()),
            stopped: Mutex::new(false),
            stopped_cv: Condvar::new(),
        }
    }
}

#[repr(C)]
struct BlockDescriptor {
    reserved: c_ulong,
    size: c_ulong,
}

/// block 的内存布局（Apple Block ABI），末尾是捕获的上下文指针。
#[repr(C)]
struct HandlerBlock {
    isa: *const c_void,
    flags: c_int,
    reserved: c_int,
    invoke: unsafe extern "C" fn(*const HandlerBlock, i32, u64, IOSurfaceRef, *mut c_void),
    descriptor: *const BlockDescriptor,
    /// 捕获的上下文：`*const Shared`（对系统不透明）。
    shared: *const c_void,
}

static DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<HandlerBlock>() as c_ulong,
};

/// 帧回调：在系统派发队列上执行。
unsafe extern "C" fn on_frame(
    block: *const HandlerBlock,
    status: i32,
    _time: u64,
    surface: IOSurfaceRef,
    _update: *mut c_void,
) {
    // SAFETY: block 指向 MacScreenStream 拥有的 HandlerBlock；它在“已停止”回调之前一直有效。
    let shared_ptr = unsafe { (*block).shared }.cast::<Shared>();
    // SAFETY: shared 由 Arc::into_raw 得到，与 block 同生命周期。
    let shared = unsafe { &*shared_ptr };
    if status == FRAME_STOPPED {
        *shared
            .stopped
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        shared.stopped_cv.notify_all();
        return;
    }
    if status != FRAME_COMPLETE || surface.is_null() {
        return;
    }
    // SAFETY: surface 在回调期间由系统保证有效；只读锁定以读取像素。
    if unsafe { IOSurfaceLock(surface, LOCK_READ_ONLY, std::ptr::null_mut()) } != 0 {
        return;
    }
    // SAFETY: surface 已锁定。
    let base = unsafe { IOSurfaceGetBaseAddress(surface) };
    // SAFETY: 同上。
    let stride = unsafe { IOSurfaceGetBytesPerRow(surface) };
    // SAFETY: 同上。
    let width = unsafe { IOSurfaceGetWidth(surface) };
    // SAFETY: 同上。
    let height = unsafe { IOSurfaceGetHeight(surface) };
    if !base.is_null() && width > 0 && height > 0 && stride >= width * 4 {
        let len = stride * height;
        // SAFETY: 锁定期间 base 指向 stride × height 字节的像素。
        let bytes = unsafe { std::slice::from_raw_parts(base, len) };
        let mut data = std::mem::take(
            &mut *shared.spare.lock().unwrap_or_else(PoisonError::into_inner),
        );
        data.resize(len, 0);
        data.copy_from_slice(bytes);
        let frame = ScreenFrame {
            width: width as u32,
            height: height as u32,
            stride,
            data,
        };
        let replaced = shared
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(frame);
        if let Some(old) = replaced {
            *shared.spare.lock().unwrap_or_else(PoisonError::into_inner) = old.data;
        }
    }
    // SAFETY: 与上面的 IOSurfaceLock 配对。
    unsafe { IOSurfaceUnlock(surface, LOCK_READ_ONLY, std::ptr::null_mut()) };
}

/// 一块显示器的持续采集。
pub(crate) struct MacScreenStream {
    stream: *mut c_void,
    queue: DispatchQueue,
    block: *mut HandlerBlock,
    shared: *const Shared,
    /// 隐私黑屏隐藏物理光标期间缓存最近一帧纯净画面，确保静止桌面上移动鼠标也能向远端实时更新软件光标。
    last_raw: Option<ScreenFrame>,
    last_cursor_px: Option<(i32, i32)>,
}

impl std::fmt::Debug for MacScreenStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacScreenStream").finish_non_exhaustive()
    }
}

// SAFETY: 指针只在 Drop 中使用一次；共享状态通过互斥锁访问，系统对象可跨线程停止与释放。
unsafe impl Send for MacScreenStream {}

fn properties(fps: f64) -> CFTypeRef {
    let interval = 1.0 / fps;
    // SAFETY: 传入 f64 的地址与对应的类型常量，返回新建的 CFNumber。
    let number = unsafe {
        CFNumberCreate(
            std::ptr::null(),
            NUMBER_DOUBLE,
            (&raw const interval).cast(),
        )
    };
    // SAFETY: 读取 CoreGraphics 导出的常量。
    let k_frame_time = unsafe { kCGDisplayStreamMinimumFrameTime };
    // SAFETY: 同上。
    let k_cursor = unsafe { kCGDisplayStreamShowCursor };
    // SAFETY: 读取 CoreFoundation 导出的常量。
    let yes = unsafe { kCFBooleanTrue };
    let keys = [k_frame_time, k_cursor];
    let values = [number, yes];
    // SAFETY: 键值数组各 2 项且都是有效的 CF 对象；回调表为 CoreFoundation 提供的标准表。
    let dict = unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            2,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        )
    };
    if !number.is_null() {
        // SAFETY: 字典已持有 number 的引用，这里释放我们创建时的引用。
        unsafe { CFRelease(number) };
    }
    dict
}

/// 开始采集。输出尺寸为显示器的逻辑尺寸（不超过 `max_width`，保持比例）。
pub(crate) fn start(display: u32, max_width: u32) -> Result<MacScreenStream, PlatformError> {
    if !ffi::screen_capture_allowed() && !ffi::request_screen_capture_access_once() {
        return Err(PlatformError::PermissionDenied(
            rf_platform_api::Permission::ScreenCapture,
        ));
    }
    let rect = ffi::active_displays()
        .into_iter()
        .find(|(id, _, _)| *id == display)
        .map(|(_, r, _)| r)
        .ok_or_else(|| PlatformError::Failed(format!("显示器 {display} 不存在")))?;
    // SAFETY: display 来自当前活动显示器列表；优先取物理像素分辨率以在 Retina 屏上获得锐利画面。
    let phys_w = unsafe { CGDisplayPixelsWide(display) } as f64;
    // SAFETY: 同上。
    let phys_h = unsafe { CGDisplayPixelsHigh(display) } as f64;
    let (w, h) = if phys_w >= rect.size.width && phys_h >= rect.size.height {
        (phys_w.max(1.0), phys_h.max(1.0))
    } else {
        (rect.size.width.max(1.0), rect.size.height.max(1.0))
    };
    let scale = (f64::from(max_width.max(64)) / w).min(1.0);
    // 宽高取偶数：H.264 编码要求。
    let even = |v: f64| ((v.round() as usize) & !1).max(2);
    let (out_w, out_h) = (even(w * scale), even(h * scale));

    let shared = Arc::into_raw(Arc::new(Shared::new(rect)));
    // 全局 block 的 isa：取符号地址不需要 unsafe。
    let isa = (&raw const _NSConcreteGlobalBlock).cast::<c_void>();
    let block = Box::into_raw(Box::new(HandlerBlock {
        isa,
        flags: BLOCK_IS_GLOBAL,
        reserved: 0,
        invoke: on_frame,
        descriptor: &raw const DESCRIPTOR,
        shared: shared.cast(),
    }));
    // SAFETY: 标签为以 NUL 结尾的静态字符串，attr 为空表示串行队列。
    let queue = unsafe { dispatch_queue_create(c"rustflows.screen".as_ptr(), std::ptr::null()) };
    let props = properties(60.0);
    // SAFETY: 参数均有效；block 在流停止前一直有效（见 Drop）。
    let stream = unsafe {
        CGDisplayStreamCreateWithDispatchQueue(display, out_w, out_h, BGRA, props, queue, block)
    };
    if !props.is_null() {
        // SAFETY: 流已复制所需的属性，释放我们创建的字典。
        unsafe { CFRelease(props) };
    }
    let cleanup = |queue: DispatchQueue| {
        if !queue.is_null() {
            // SAFETY: 队列由 dispatch_queue_create 创建，释放一次。
            unsafe { dispatch_release(queue) };
        }
        // SAFETY: 流没有创建或启动，block 与共享状态不会再被使用，按创建方式释放。
        drop(unsafe { Box::from_raw(block) });
        // SAFETY: 同上。
        drop(unsafe { Arc::from_raw(shared) });
    };
    if stream.is_null() {
        cleanup(queue);
        return Err(PlatformError::Failed("无法创建屏幕采集".to_owned()));
    }
    // SAFETY: stream 为刚创建的有效对象。
    if unsafe { CGDisplayStreamStart(stream) } != 0 {
        // SAFETY: 释放创建的流，它从未启动。
        unsafe { CFRelease(stream) };
        cleanup(queue);
        return Err(PlatformError::Failed("无法开始屏幕采集".to_owned()));
    }
    Ok(MacScreenStream {
        stream,
        queue,
        block,
        shared,
        last_raw: None,
        last_cursor_px: None,
    })
}

/// 12×18 高对比度经典箭头光标位图（0=透明, 1=黑描边, 2=白填充），供物理光标隐藏期间向远端叠绘。
const ARROW_CURSOR: [&[u8; 12]; 18] = [
    b"100000000000",
    b"110000000000",
    b"121000000000",
    b"122100000000",
    b"122210000000",
    b"122221000000",
    b"122222100000",
    b"122222210000",
    b"122222221000",
    b"122222222100",
    b"122222222210",
    b"122222111111",
    b"122122100000",
    b"121012210000",
    b"110012210000",
    b"100001221000",
    b"000001221000",
    b"000000110000",
];

fn cursor_pixel_on_frame(rect: ffi::CGRect, width: u32, height: u32) -> Option<(i32, i32)> {
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 || width == 0 || height == 0 {
        return None;
    }
    let pt = ffi::cursor_location();
    let rx = pt.x - rect.origin.x;
    let ry = pt.y - rect.origin.y;
    if rx < 0.0 || ry < 0.0 || rx >= rect.size.width || ry >= rect.size.height {
        return None;
    }
    let px = ((rx / rect.size.width) * f64::from(width)).round() as i32;
    let py = ((ry / rect.size.height) * f64::from(height)).round() as i32;
    Some((px, py))
}

fn stamp_arrow_cursor(frame: &mut ScreenFrame, px: i32, py: i32) {
    let scale = if frame.width >= 2000 { 2i32 } else { 1i32 };
    let w = frame.width as i32;
    let h = frame.height as i32;
    for (gy, row) in ARROW_CURSOR.iter().enumerate() {
        for (gx, &ch) in row.iter().enumerate() {
            let color: [u8; 4] = match ch {
                b'1' => [0, 0, 0, 255],
                b'2' => [255, 255, 255, 255],
                _ => continue,
            };
            for sy in 0..scale {
                let y = py + (gy as i32) * scale + sy;
                if y < 0 || y >= h {
                    continue;
                }
                let row_off = (y as usize) * frame.stride;
                for sx in 0..scale {
                    let x = px + (gx as i32) * scale + sx;
                    if x < 0 || x >= w {
                        continue;
                    }
                    let off = row_off + (x as usize) * 4;
                    if off + 4 <= frame.data.len() {
                        frame.data[off..off + 4].copy_from_slice(&color);
                    }
                }
            }
        }
    }
}

impl ScreenStream for MacScreenStream {
    fn latest(&mut self) -> Option<ScreenFrame> {
        // SAFETY: shared 在本对象存活期间有效。
        let shared = unsafe { &*self.shared };
        let next = shared
            .frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if !crate::privacy::cursor_hidden() {
            if self.last_raw.is_some() {
                self.last_raw = None;
                self.last_cursor_px = None;
            }
            return next;
        }
        if let Some(raw) = next {
            let mut out = raw.clone();
            self.last_raw = Some(raw);
            let pos = cursor_pixel_on_frame(shared.display_rect, out.width, out.height);
            self.last_cursor_px = pos;
            if let Some((px, py)) = pos {
                stamp_arrow_cursor(&mut out, px, py);
            }
            return Some(out);
        }
        if let Some(raw) = &self.last_raw {
            let pos = cursor_pixel_on_frame(shared.display_rect, raw.width, raw.height);
            if pos != self.last_cursor_px {
                self.last_cursor_px = pos;
                let mut out = raw.clone();
                if let Some((px, py)) = pos {
                    stamp_arrow_cursor(&mut out, px, py);
                }
                return Some(out);
            }
        }
        None
    }
}

impl Drop for MacScreenStream {
    fn drop(&mut self) {
        // SAFETY: stream 有效且已启动；停止后系统会在队列上交出“已停止”回调。
        unsafe { CGDisplayStreamStop(self.stream) };
        // SAFETY: shared 有效。
        let shared = unsafe { &*self.shared };
        let stopped = {
            let guard = shared
                .stopped
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let (guard, _) = shared
                .stopped_cv
                .wait_timeout_while(guard, Duration::from_secs(2), |s| !*s)
                .unwrap_or_else(PoisonError::into_inner);
            *guard
        };
        // SAFETY: 流由 Create 函数创建，释放一次。
        unsafe { CFRelease(self.stream) };
        // SAFETY: 队列由 dispatch_queue_create 创建，释放一次。
        unsafe { dispatch_release(self.queue) };
        if stopped {
            // SAFETY: 已收到“已停止”回调，不会再有回调使用 block 与共享状态。
            drop(unsafe { Box::from_raw(self.block) });
            // SAFETY: 同上。
            drop(unsafe { Arc::from_raw(self.shared) });
        } else if let Ok(mut f) = shared.frame.lock() {
            // 没等到停止回调：不释放 block（可能仍被使用），只丢掉最大的那块画面内存。
            *f = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn software_arrow_cursor_stamps_black_outline_and_white_fill() {
        let mut frame = ScreenFrame {
            width: 64,
            height: 64,
            stride: 64 * 4,
            data: vec![0x80; 64 * 64 * 4],
        };
        stamp_arrow_cursor(&mut frame, 10, 10);
        // (10, 10) 为箭头尖端黑描边。
        let tip = (10 * 64 + 10) * 4;
        assert_eq!(&frame.data[tip..tip + 4], &[0, 0, 0, 255]);
        // (11, 12) 为箭头内部白填充（ARROW_CURSOR[2][1] == b'2'）。
        let fill = (12 * 64 + 11) * 4;
        assert_eq!(&frame.data[fill..fill + 4], &[255, 255, 255, 255]);
        // 边界外绘制不越界不 panic。
        stamp_arrow_cursor(&mut frame, 60, 60);
        stamp_arrow_cursor(&mut frame, -5, -5);
    }

    /// 需要“屏幕录制”权限，手动运行：`cargo test -p rf-sys-mac screen -- --ignored --nocapture`。
    #[test]
    #[ignore]
    fn streams_main_display_frames() {
        let main = ffi::active_displays()
            .into_iter()
            .find(|(_, _, primary)| *primary)
            .map(|(id, _, _)| id)
            .unwrap();
        let t0 = Instant::now();
        let mut s = start(main, 1280).unwrap();
        let mut frames = 0;
        let mut size = (0, 0);
        while t0.elapsed() < Duration::from_secs(2) {
            if let Some(f) = s.latest() {
                frames += 1;
                size = (f.width, f.height);
                assert!(f.stride >= f.width as usize * 4);
                assert_eq!(f.data.len(), f.stride * f.height as usize);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let t1 = Instant::now();
        drop(s);
        println!("frames={frames} size={size:?} stop={:?}", t1.elapsed());
        assert!(frames >= 1, "至少应收到第一帧");
        assert!(size.0 <= 1280 && size.0 > 0);
    }
}
