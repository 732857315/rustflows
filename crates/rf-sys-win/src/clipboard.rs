//! 剪贴板文字（CF_UNICODETEXT）。
//!
//! - 变化计数用 `GetClipboardSequenceNumber`，每次剪贴板内容改变都会增加；
//! - 写入时用一个仅消息窗口作为剪贴板所有者（以空所有者清空剪贴板后，文档规定写入会失败）；
//! - Windows 剪贴板约定用 `\r\n` 换行，线上统一用 `\n`，读写时转换。

use std::thread;
use std::time::Duration;

use rf_platform_api::PlatformError;
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

use crate::convert::{from_crlf, to_crlf};

const CF_UNICODETEXT: u32 = 13;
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
