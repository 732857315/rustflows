//! 剪贴板文字（`CF_UNICODETEXT`）与图片（`PNG` / `CF_DIB`）。
//!
//! - 变化计数用 `GetClipboardSequenceNumber`，每次剪贴板内容改变都会增加；
//! - 写入时用一个仅消息窗口作为剪贴板所有者（以空所有者清空剪贴板后，文档规定写入会失败）；
//! - Windows 剪贴板约定用 `\r\n` 换行，线上统一用 `\n`，读写时转换；
//! - 图片读取优先使用注册格式 `"PNG"`，缺失时回退到 `CF_DIB`（24/32 位 `BI_RGB`）并转码为 PNG；
//! - 图片写入同时写入 `"PNG"` 原字节与 32 位自底向上 `CF_DIB`（BGRA），兼顾现代与传统应用（如画图、微信）。

use std::io::{self, Cursor, Write};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use rf_platform_api::PlatformError;
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows_sys::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

use crate::convert::{from_crlf, to_crlf};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const BITMAPINFOHEADER_SIZE: usize = std::mem::size_of::<BITMAPINFOHEADER>();
/// PNG 输入与输出体积上限（16 MiB）。
const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
/// 剪贴板图片宽高上限（像素）。
const MAX_IMAGE_DIM: u32 = 8192;
/// 原始 `CF_DIB` 读取上限（8192×8192×4 另加头部与调色板余量）。
const MAX_DIB_BYTES: usize = (MAX_IMAGE_DIM as usize) * (MAX_IMAGE_DIM as usize) * 4 + 4096;
/// 剪贴板被其他程序占用时的重试次数（控制总耗时在 15ms 以内，绝不阻塞 UI / 钩子）。
const ATTEMPTS: u32 = 3;

/// 打开着的剪贴板。丢弃即关闭。
struct Open;

impl Open {
    fn new(owner: HWND) -> Option<Self> {
        for _ in 0..ATTEMPTS {
            // SAFETY: owner 为空或本线程创建的窗口。
            if unsafe { OpenClipboard(owner) } != 0 {
                return Some(Self);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: 本线程已打开剪贴板。
        unsafe { CloseClipboard() };
    }
}

/// 仅消息窗口，用作剪贴板所有者。丢弃即销毁。
struct Owner(HWND);

impl Owner {
    fn new() -> Option<Self> {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: STATIC 是系统预注册的窗口类；父窗口为 HWND_MESSAGE 时创建仅消息窗口。
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        (!hwnd.is_null()).then_some(Self(hwnd))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: 本线程创建的窗口。剪贴板中已放入的数据不随所有者窗口销毁。
        unsafe { DestroyWindow(self.0) };
    }
}

pub(crate) fn change_count() -> u64 {
    // SAFETY: 无参数。
    u64::from(unsafe { GetClipboardSequenceNumber() })
}

pub(crate) fn text() -> Option<String> {
    // SAFETY: 无指针参数。
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return None;
    }
    let _open = Open::new(std::ptr::null_mut())?;
    // SAFETY: 剪贴板已打开；返回的句柄归剪贴板所有，关闭前有效，调用方不能释放。
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: handle 是剪贴板中的全局内存。
    let ptr = unsafe { GlobalLock(handle) }.cast::<u16>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: handle 是有效的全局内存句柄。
    let size = unsafe { GlobalSize(handle) };
    // SAFETY: ptr 指向已锁定的 size 字节，解锁前有效；按 u16 读取，向下取整到完整的字符单元。
    let all = unsafe { std::slice::from_raw_parts(ptr, size / 2) };
    // 以 0 结尾的 UTF-16；没有结尾时取全部内容。
    let units = all.split(|u| *u == 0).next().unwrap_or(all);
    let text = String::from_utf16_lossy(units);
    // SAFETY: 与上面的 GlobalLock 配对。
    unsafe { GlobalUnlock(handle) };
    Some(from_crlf(&text))
}

pub(crate) fn set_text(text: &str) -> Result<(), PlatformError> {
    let fail = |what: &str| Err(PlatformError::Failed(format!("无法写入剪贴板：{what}")));
    let units: Vec<u16> = to_crlf(text).encode_utf16().chain(Some(0)).collect();
    let bytes = units.len() * 2;
    // SAFETY: 分配可移动的全局内存；成功放入剪贴板后归系统所有，否则由下面释放。
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
    if memory.is_null() {
        return fail("内存不足");
    }
    // SAFETY: memory 是刚分配的全局内存。
    let dst = unsafe { GlobalLock(memory) }.cast::<u16>();
    if dst.is_null() {
        // SAFETY: 尚未交给剪贴板，由本函数释放。
        unsafe { GlobalFree(memory) };
        return fail("GlobalLock");
    }
    // SAFETY: dst 指向至少 bytes 字节的可写内存，与 units 不重叠。
    unsafe { std::ptr::copy_nonoverlapping(units.as_ptr(), dst, units.len()) };
    // SAFETY: 与上面的 GlobalLock 配对。
    unsafe { GlobalUnlock(memory) };
    let owner = Owner::new();
    let hwnd = owner.as_ref().map_or(std::ptr::null_mut(), |o| o.0);
    let Some(_open) = Open::new(hwnd) else {
        // SAFETY: 尚未交给剪贴板，由本函数释放。
        unsafe { GlobalFree(memory) };
        return fail("剪贴板被其他程序占用");
    };
    // SAFETY: 剪贴板已由本线程打开。
    unsafe { EmptyClipboard() };
    // SAFETY: memory 是包含以 0 结尾 UTF-16 的可移动全局内存；成功后归系统所有。
    let placed: HANDLE = unsafe { SetClipboardData(CF_UNICODETEXT, memory) };
    if placed.is_null() {
        // SAFETY: 放入失败，内存仍归本函数所有。
        unsafe { GlobalFree(memory) };
        return fail("SetClipboardData");
    }
    Ok(())
}

/// 尚未移交给剪贴板的可移动全局内存。丢弃时自动调用 `GlobalFree`。
struct GlobalMem(HANDLE);

impl GlobalMem {
    fn from_slice(data: &[u8]) -> Result<Self, &'static str> {
        if data.is_empty() {
            return Err("数据为空");
        }
        // SAFETY: 分配可移动的全局内存；成功移交给剪贴板后由系统释放，否则由 Drop 释放。
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) };
        if memory.is_null() {
            return Err("内存不足");
        }
        let guard = Self(memory);
        // SAFETY: guard.0 是刚分配的有效全局内存句柄。
        let dst = unsafe { GlobalLock(guard.0) }.cast::<u8>();
        if dst.is_null() {
            return Err("GlobalLock");
        }
        // SAFETY: dst 指向至少 data.len() 字节的可写内存，与 data 不重叠。
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
        // SAFETY: 与上面的 GlobalLock 配对。
        unsafe { GlobalUnlock(guard.0) };
        Ok(guard)
    }
}

impl Drop for GlobalMem {
    fn drop(&mut self) {
        // SAFETY: 本内存块尚未成功移交给剪贴板，由本守卫独占释放。
        unsafe { GlobalFree(self.0) };
    }
}

fn png_format() -> Option<u32> {
    static FORMAT: OnceLock<u32> = OnceLock::new();
    let id = *FORMAT.get_or_init(|| {
        const NAME: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
        // SAFETY: NAME 为以 NUL 结尾的静态 UTF-16 字符串。
        unsafe { RegisterClipboardFormatW(NAME.as_ptr()) }
    });
    (id != 0).then_some(id)
}

fn is_format_available(format: u32) -> bool {
    // SAFETY: 无指针参数。
    unsafe { IsClipboardFormatAvailable(format) != 0 }
}

fn read_format(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    // SAFETY: 剪贴板已由调用方打开；返回的句柄归剪贴板所有，关闭前有效。
    let handle = unsafe { GetClipboardData(format) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: handle 是有效的剪贴板全局内存句柄。
    let size = unsafe { GlobalSize(handle) };
    if size == 0 || size > max_bytes {
        return None;
    }
    let mut out = Vec::new();
    out.try_reserve_exact(size).ok()?;
    // SAFETY: handle 是剪贴板中的全局内存。
    let ptr = unsafe { GlobalLock(handle) }.cast::<u8>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr 指向已锁定的 size 字节，在 GlobalUnlock 前有效；u8 对齐为 1。
    let src = unsafe { std::slice::from_raw_parts(ptr, size) };
    out.extend_from_slice(src);
    // SAFETY: 与上面的 GlobalLock 配对。
    unsafe { GlobalUnlock(handle) };
    Some(out)
}

fn place_in_clipboard(format: u32, mem: GlobalMem) -> bool {
    // SAFETY: 剪贴板已由本线程打开；mem 为已解锁的可移动全局内存，成功后归系统所有。
    let placed = unsafe { SetClipboardData(format, mem.0) };
    if placed.is_null() {
        false
    } else {
        std::mem::forget(mem);
        true
    }
}

fn is_valid_png_header(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_PNG_BYTES {
        return false;
    }
    let Ok(reader) = png::Decoder::new(Cursor::new(bytes)).read_info() else {
        return false;
    };
    let info = reader.info();
    (1..=MAX_IMAGE_DIM).contains(&info.width) && (1..=MAX_IMAGE_DIM).contains(&info.height)
}

fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let slice = buf.get(offset..offset + 2)?;
    let arr: [u8; 2] = slice.try_into().ok()?;
    Some(u16::from_le_bytes(arr))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset + 4)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

fn read_i32_le(buf: &[u8], offset: usize) -> Option<i32> {
    let slice = buf.get(offset..offset + 4)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(i32::from_le_bytes(arr))
}

struct BoundedWriter<'a> {
    buf: &'a mut Vec<u8>,
    max: usize,
}

impl Write for BoundedWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self
            .buf
            .len()
            .checked_add(data.len())
            .filter(|&n| n <= self.max)
            .ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, "PNG 超过大小上限"))?;
        self.buf
            .try_reserve(next - self.buf.len())
            .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "内存不足"))?;
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < BITMAPINFOHEADER_SIZE {
        return None;
    }
    let bi_size = usize::try_from(read_u32_le(dib, 0)?).ok()?;
    if bi_size < BITMAPINFOHEADER_SIZE || bi_size > dib.len() {
        return None;
    }
    let bi_width = read_i32_le(dib, 4)?;
    let bi_height = read_i32_le(dib, 8)?;
    let bi_planes = read_u16_le(dib, 12)?;
    let bi_bit_count = read_u16_le(dib, 14)?;
    let bi_compression = read_u32_le(dib, 16)?;
    let bi_clr_used = usize::try_from(read_u32_le(dib, 32)?).ok()?;

    if bi_planes != 1 || bi_compression != BI_RGB || (bi_bit_count != 24 && bi_bit_count != 32) {
        return None;
    }
    if bi_width <= 0 || bi_height == 0 {
        return None;
    }
    let width_u32 = bi_width as u32;
    let top_down = bi_height < 0;
    let height_u32 = bi_height.unsigned_abs();
    if width_u32 > MAX_IMAGE_DIM || height_u32 > MAX_IMAGE_DIM {
        return None;
    }

    let palette_bytes = bi_clr_used.checked_mul(4)?;
    let pixel_offset = bi_size.checked_add(palette_bytes)?;
    let width = width_u32 as usize;
    let height = height_u32 as usize;
    let bpp = usize::from(bi_bit_count / 8);
    let row_bytes = width.checked_mul(bpp)?;
    let stride = row_bytes.checked_add(3)? & !3;
    let pixel_bytes = stride.checked_mul(height)?;
    let pixel_end = pixel_offset.checked_add(pixel_bytes)?;
    let pixels = dib.get(pixel_offset..pixel_end)?;

    let rgba_len = width.checked_mul(height)?.checked_mul(4)?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(rgba_len).ok()?;

    let mut any_nonzero_alpha = false;
    for dst_y in 0..height {
        let src_y = if top_down { dst_y } else { height - 1 - dst_y };
        let row_start = src_y * stride;
        let src_row = &pixels[row_start..row_start + row_bytes];
        if bpp == 3 {
            for px in src_row.chunks_exact(3) {
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        } else {
            for px in src_row.chunks_exact(4) {
                if px[3] != 0 {
                    any_nonzero_alpha = true;
                }
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
    }
    // 部分 Windows 程序写入 32 位 BI_RGB DIB 时将 Alpha 通道全置为 0（BGRX），需还原为不透明。
    if bpp == 4 && !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    let mut out = Vec::new();
    {
        let writer_buf = BoundedWriter {
            buf: &mut out,
            max: MAX_PNG_BYTES,
        };
        let mut encoder = png::Encoder::new(writer_buf, width_u32, height_u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }
    (!out.is_empty() && out.len() <= MAX_PNG_BYTES).then_some(out)
}

fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    if png_bytes.is_empty() || png_bytes.len() > MAX_PNG_BYTES {
        return Err("PNG 大小超出限制");
    }
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().map_err(|_| "无效的 PNG 数据")?;
    let info = reader.info();
    if !(1..=MAX_IMAGE_DIM).contains(&info.width) || !(1..=MAX_IMAGE_DIM).contains(&info.height) {
        return Err("图片尺寸超出 8192×8192 限制");
    }
    let buf_size = reader.output_buffer_size().ok_or("图片缓冲区溢出")?;
    let max_rgba = (MAX_IMAGE_DIM as usize) * (MAX_IMAGE_DIM as usize) * 4;
    if buf_size > max_rgba {
        return Err("图片尺寸超出限制");
    }
    let mut decoded = Vec::new();
    decoded
        .try_reserve_exact(buf_size)
        .map_err(|_| "内存不足")?;
    decoded.resize(buf_size, 0);
    let frame = reader
        .next_frame(&mut decoded)
        .map_err(|_| "PNG 解码失败")?;
    decoded.truncate(frame.buffer_size());

    if frame.bit_depth != png::BitDepth::Eight
        || !(1..=MAX_IMAGE_DIM).contains(&frame.width)
        || !(1..=MAX_IMAGE_DIM).contains(&frame.height)
    {
        return Err("不支持的 PNG 格式或尺寸");
    }
    let width = frame.width as usize;
    let height = frame.height as usize;
    let src_bpp = match frame.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return Err("不支持的 PNG 颜色格式"),
    };
    let src_row_bytes = width.checked_mul(src_bpp).ok_or("图片尺寸溢出")?;
    let expected_src = src_row_bytes.checked_mul(height).ok_or("图片尺寸溢出")?;
    if decoded.len() < expected_src {
        return Err("PNG 像素数据不完整");
    }

    let image_bytes = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or("图片尺寸溢出")?;
    let total_bytes = BITMAPINFOHEADER_SIZE
        .checked_add(image_bytes)
        .ok_or("图片尺寸溢出")?;
    let mut dib = Vec::new();
    dib.try_reserve_exact(total_bytes).map_err(|_| "内存不足")?;

    // 写入 40 字节 BITMAPINFOHEADER（正高度表示自底向上，兼容 MSPaint / 微信等传统程序）。
    dib.extend_from_slice(&(BITMAPINFOHEADER_SIZE as u32).to_le_bytes()); // biSize
    dib.extend_from_slice(&(frame.width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(frame.height as i32).to_le_bytes()); // biHeight
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    dib.extend_from_slice(&(image_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    for dst_y in 0..height {
        let src_y = height - 1 - dst_y;
        let row_start = src_y * src_row_bytes;
        let src_row = &decoded[row_start..row_start + src_row_bytes];
        match frame.color_type {
            png::ColorType::Rgba => {
                for px in src_row.chunks_exact(4) {
                    dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            }
            png::ColorType::Rgb => {
                for px in src_row.chunks_exact(3) {
                    dib.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
            png::ColorType::GrayscaleAlpha => {
                for px in src_row.chunks_exact(2) {
                    dib.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            png::ColorType::Grayscale => {
                for &g in src_row {
                    dib.extend_from_slice(&[g, g, g, 255]);
                }
            }
            png::ColorType::Indexed => return Err("不支持的 PNG 颜色格式"),
        }
    }
    Ok(dib)
}

pub(crate) fn png() -> Option<Vec<u8>> {
    let png_fmt = png_format();
    let has_png = png_fmt.is_some_and(is_format_available);
    let has_dib = is_format_available(CF_DIB);
    if !has_png && !has_dib {
        return None;
    }
    let open = Open::new(std::ptr::null_mut())?;
    if let Some(fmt) = png_fmt
        && let Some(bytes) = read_format(fmt, MAX_PNG_BYTES)
        && is_valid_png_header(&bytes)
    {
        return Some(bytes);
    }
    let dib = read_format(CF_DIB, MAX_DIB_BYTES)?;
    // 先释放剪贴板锁再进行耗时的 PNG 编码。
    drop(open);
    dib_to_png(&dib)
}

pub(crate) fn set_png(png_bytes: &[u8]) -> Result<(), PlatformError> {
    let fail = |what: &str| Err(PlatformError::Failed(format!("无法写入剪贴板图片：{what}")));
    let png_fmt = match png_format() {
        Some(fmt) => fmt,
        None => return fail("RegisterClipboardFormatW"),
    };
    let dib_bytes = match png_to_dib(png_bytes) {
        Ok(dib) => dib,
        Err(reason) => return fail(reason),
    };
    let png_mem = match GlobalMem::from_slice(png_bytes) {
        Ok(mem) => mem,
        Err(reason) => return fail(reason),
    };
    let dib_mem = match GlobalMem::from_slice(&dib_bytes) {
        Ok(mem) => mem,
        Err(reason) => return fail(reason),
    };
    let owner = Owner::new();
    let hwnd = owner.as_ref().map_or(std::ptr::null_mut(), |o| o.0);
    let Some(_open) = Open::new(hwnd) else {
        return fail("剪贴板被其他程序占用");
    };
    // SAFETY: 剪贴板已由本线程打开。
    if unsafe { EmptyClipboard() } == 0 {
        return fail("EmptyClipboard");
    }
    if !place_in_clipboard(png_fmt, png_mem) {
        return fail("SetClipboardData(PNG)");
    }
    if !place_in_clipboard(CF_DIB, dib_mem) {
        return fail("SetClipboardData(CF_DIB)");
    }
    Ok(())
}
