//! 剪贴板（NSPasteboard，经 Objective-C 运行时调用）。
//!
//! 每次调用都在自己的自动释放池中进行，返回的 Objective-C 对象不会泄漏到调用方。

use std::ffi::{CStr, c_char, c_void};

use rf_platform_api::PlatformError;

type Id = *mut c_void;
type Sel = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardTypeString: Id;
    static NSPasteboardTypePNG: Id;
    static NSPasteboardTypeTIFF: Id;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        len: isize,
        encoding: u32,
        external: u8,
    ) -> Id;
    fn CFRelease(cf: *const c_void);
}

const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8
/// 剪贴板 PNG 图片大小上限（16 MiB）。
const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
/// `NSBitmapImageFileTypePNG`。
const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;

type MsgId = unsafe extern "C" fn(Id, Sel) -> Id;
type MsgI64 = unsafe extern "C" fn(Id, Sel) -> i64;
type MsgUsize = unsafe extern "C" fn(Id, Sel) -> usize;
type MsgIdId = unsafe extern "C" fn(Id, Sel, Id) -> Id;
type MsgIdPtrUsize = unsafe extern "C" fn(Id, Sel, *const c_void, usize) -> Id;
type MsgIdUsizeId = unsafe extern "C" fn(Id, Sel, usize, Id) -> Id;
type MsgPtr = unsafe extern "C" fn(Id, Sel) -> *const c_char;
type MsgBytes = unsafe extern "C" fn(Id, Sel) -> *const c_void;
type MsgBoolIdId = unsafe extern "C" fn(Id, Sel, Id, Id) -> i8;

/// objc_msgSend 按调用的方法签名转换为具体的函数指针类型（标准做法）。
fn msg<F: Copy>() -> F {
    let f = objc_msgSend as unsafe extern "C" fn();
    // SAFETY: F 是与被调用方法签名一致的 extern "C" 函数指针类型，大小与 f 相同。
    unsafe { std::mem::transmute_copy(&f) }
}

fn sel(name: &CStr) -> Sel {
    // SAFETY: name 为以 NUL 结尾的选择子名称。
    unsafe { sel_registerName(name.as_ptr()) }
}

/// 在自动释放池中执行。
fn pooled<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: 与下面的 Pop 配对。
    let pool = unsafe { objc_autoreleasePoolPush() };
    let out = f();
    // SAFETY: pool 来自上面的 Push。
    unsafe { objc_autoreleasePoolPop(pool) };
    out
}

/// 系统剪贴板；`name` 不为空时使用指定名称的私有剪贴板（测试用，不影响用户的剪贴板）。
fn board(name: Option<&str>) -> Option<Id> {
    // SAFETY: 类名为以 NUL 结尾的字符串。
    let class = unsafe { objc_getClass(c"NSPasteboard".as_ptr()) };
    if class.is_null() {
        return None;
    }
    let pb = match name {
        None => {
            let send: MsgId = msg();
            // SAFETY: +[NSPasteboard generalPasteboard] 返回 NSPasteboard *。
            unsafe { send(class, sel(c"generalPasteboard")) }
        }
        Some(n) => {
            // SAFETY: 由 UTF-8 字节创建 CFString，下面释放。
            let s = unsafe {
                CFStringCreateWithBytes(std::ptr::null(), n.as_ptr(), n.len() as isize, UTF8, 0)
            };
            if s.is_null() {
                return None;
            }
            let send: MsgIdId = msg();
            // SAFETY: +[NSPasteboard pasteboardWithName:] 返回 NSPasteboard *。
            let pb = unsafe { send(class, sel(c"pasteboardWithName:"), s) };
            // SAFETY: 释放上面创建的名称。
            unsafe { CFRelease(s.cast_const()) };
            pb
        }
    };
    (!pb.is_null()).then_some(pb)
}

pub(crate) fn change_count() -> Option<u64> {
    change_count_of(None)
}

fn change_count_of(name: Option<&str>) -> Option<u64> {
    pooled(|| {
        let pb = board(name)?;
        let send: MsgI64 = msg();
        // SAFETY: -[NSPasteboard changeCount] 返回 NSInteger。
        let n = unsafe { send(pb, sel(c"changeCount")) };
        u64::try_from(n).ok()
    })
}

pub(crate) fn text() -> Option<String> {
    text_of(None)
}

fn text_of(name: Option<&str>) -> Option<String> {
    pooled(|| {
        let pb = board(name)?;
        // SAFETY: 读取 AppKit 导出的常量。
        let kind = unsafe { NSPasteboardTypeString };
        let send: MsgIdId = msg();
        // SAFETY: -[NSPasteboard stringForType:] 返回自动释放的 NSString * 或 nil。
        let s = unsafe { send(pb, sel(c"stringForType:"), kind) };
        if s.is_null() {
            return None;
        }
        let utf8: MsgPtr = msg();
        // SAFETY: -[NSString UTF8String] 返回在自动释放池内有效的 C 字符串。
        let p = unsafe { utf8(s, sel(c"UTF8String")) };
        if p.is_null() {
            return None;
        }
        // SAFETY: p 为以 NUL 结尾的 UTF-8 字符串，在池内有效；立即复制。
        Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    })
}

pub(crate) fn set_text(text: &str) -> Result<(), PlatformError> {
    set_text_of(None, text)
}

fn set_text_of(name: Option<&str>, text: &str) -> Result<(), PlatformError> {
    pooled(|| {
        let pb = board(name).ok_or_else(|| PlatformError::Failed("无法访问剪贴板".to_owned()))?;
        // SAFETY: 由 UTF-8 字节创建 CFString（与 NSString 可互换），需释放。
        let s = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                text.as_ptr(),
                text.len() as isize,
                UTF8,
                0,
            )
        };
        if s.is_null() {
            return Err(PlatformError::Failed("剪贴板文字无效".to_owned()));
        }
        let clear: MsgI64 = msg();
        // SAFETY: -[NSPasteboard clearContents] 返回新的 changeCount。
        unsafe { clear(pb, sel(c"clearContents")) };
        // SAFETY: 读取 AppKit 导出的常量。
        let kind = unsafe { NSPasteboardTypeString };
        let set: MsgBoolIdId = msg();
        // SAFETY: -[NSPasteboard setString:forType:] 返回 BOOL。
        let ok = unsafe { set(pb, sel(c"setString:forType:"), s, kind) };
        // SAFETY: 释放上面创建的字符串（剪贴板已持有自己的引用）。
        unsafe { CFRelease(s.cast_const()) };
        if ok != 0 {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法写入剪贴板".to_owned()))
        }
    })
}

/// 将非空 `NSData *` 复制为 `Vec<u8>`（空数据或超过 16 MiB 返回 `None`）。
///
/// # Safety
/// 调用方须保证 `data` 为当前自动释放池内有效的非空 `NSData *`。
unsafe fn ns_data_to_vec(data: Id) -> Option<Vec<u8>> {
    let len_fn: MsgUsize = msg();
    // SAFETY: data 为合法非空 NSData，-[NSData length] 返回 NSUInteger。
    let len = unsafe { len_fn(data, sel(c"length")) };
    if len == 0 || len > MAX_PNG_BYTES {
        return None;
    }
    let bytes_fn: MsgBytes = msg();
    // SAFETY: data 为合法非空 NSData，-[NSData bytes] 返回在自动释放池内有效的只读指针。
    let ptr = unsafe { bytes_fn(data, sel(c"bytes")) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr 非空且至少包含 len 字节（0 < len <= MAX_PNG_BYTES），在当前池内有效。
    let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    Some(slice.to_vec())
}

/// 将 TIFF 格式 `NSData *` 转为 PNG 格式自动释放 `NSData *`。
///
/// # Safety
/// 调用方须保证 `tiff_data` 为当前自动释放池内有效的非空 `NSData *`。
unsafe fn tiff_to_png(tiff_data: Id) -> Option<Id> {
    // SAFETY: 类名为以 NUL 结尾的合法字符串。
    let rep_cls = unsafe { objc_getClass(c"NSBitmapImageRep".as_ptr()) };
    // SAFETY: 类名为以 NUL 结尾的合法字符串。
    let dict_cls = unsafe { objc_getClass(c"NSDictionary".as_ptr()) };
    if rep_cls.is_null() || dict_cls.is_null() {
        return None;
    }
    let from_data: MsgIdId = msg();
    // SAFETY: +[NSBitmapImageRep imageRepWithData:] 返回自动释放对象或 nil。
    let rep = unsafe { from_data(rep_cls, sel(c"imageRepWithData:"), tiff_data) };
    if rep.is_null() {
        return None;
    }
    let empty: MsgId = msg();
    // SAFETY: +[NSDictionary dictionary] 返回自动释放的空字典。
    let props = unsafe { empty(dict_cls, sel(c"dictionary")) };
    if props.is_null() {
        return None;
    }
    let encode: MsgIdUsizeId = msg();
    // SAFETY: rep 为合法 NSBitmapImageRep，props 为合法空 NSDictionary，返回自动释放 NSData 或 nil。
    let png_data = unsafe {
        encode(
            rep,
            sel(c"representationUsingType:properties:"),
            NS_BITMAP_IMAGE_FILE_TYPE_PNG,
            props,
        )
    };
    (!png_data.is_null()).then_some(png_data)
}

pub(crate) fn png() -> Option<Vec<u8>> {
    png_of(None)
}

fn png_of(name: Option<&str>) -> Option<Vec<u8>> {
    pooled(|| {
        let pb = board(name)?;
        let data_for_type: MsgIdId = msg();
        // SAFETY: 读取 AppKit 导出的常量。
        let png_type = unsafe { NSPasteboardTypePNG };
        // SAFETY: -[NSPasteboard dataForType:] 返回自动释放的 NSData * 或 nil。
        let mut data = unsafe { data_for_type(pb, sel(c"dataForType:"), png_type) };
        if data.is_null() {
            // SAFETY: 读取 AppKit 导出的常量。
            let tiff_type = unsafe { NSPasteboardTypeTIFF };
            // SAFETY: -[NSPasteboard dataForType:] 返回自动释放的 NSData * 或 nil。
            let tiff = unsafe { data_for_type(pb, sel(c"dataForType:"), tiff_type) };
            if tiff.is_null() {
                return None;
            }
            // SAFETY: tiff 为当前自动释放池内的非空 NSData。
            data = unsafe { tiff_to_png(tiff) }?;
        }
        // SAFETY: data 为当前自动释放池内的非空 NSData。
        unsafe { ns_data_to_vec(data) }
    })
}

pub(crate) fn set_png(bytes: &[u8]) -> Result<(), PlatformError> {
    set_png_of(None, bytes)
}

fn set_png_of(name: Option<&str>, bytes: &[u8]) -> Result<(), PlatformError> {
    if bytes.is_empty() || bytes.len() > MAX_PNG_BYTES {
        return Err(PlatformError::Failed(
            "剪贴板图片为空或超过 16 MiB 上限".to_owned(),
        ));
    }
    pooled(|| {
        let pb = board(name).ok_or_else(|| PlatformError::Failed("无法访问剪贴板".to_owned()))?;
        // SAFETY: 类名为以 NUL 结尾的合法字符串。
        let ns_data_cls = unsafe { objc_getClass(c"NSData".as_ptr()) };
        if ns_data_cls.is_null() {
            return Err(PlatformError::Failed("无法访问 NSData".to_owned()));
        }
        let make_data: MsgIdPtrUsize = msg();
        // SAFETY: +[NSData dataWithBytes:length:] 复制传入的只读切片，返回自动释放 NSData * 或 nil。
        let data = unsafe {
            make_data(
                ns_data_cls,
                sel(c"dataWithBytes:length:"),
                bytes.as_ptr().cast(),
                bytes.len(),
            )
        };
        if data.is_null() {
            return Err(PlatformError::Failed("剪贴板图片数据无效".to_owned()));
        }
        let clear: MsgI64 = msg();
        // SAFETY: -[NSPasteboard clearContents] 返回新的 changeCount。
        unsafe { clear(pb, sel(c"clearContents")) };
        // SAFETY: 读取 AppKit 导出的常量。
        let kind = unsafe { NSPasteboardTypePNG };
        let set: MsgBoolIdId = msg();
        // SAFETY: -[NSPasteboard setData:forType:] 复制/保留自动释放的 data，返回 BOOL。
        let ok = unsafe { set(pb, sel(c"setData:forType:"), data, kind) };
        if ok != 0 {
            Ok(())
        } else {
            Err(PlatformError::Failed("无法写入剪贴板图片".to_owned()))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在私有剪贴板上读写，不影响用户的系统剪贴板。
    #[test]
    fn private_pasteboard_roundtrip() {
        let name = format!("dev.rustflows.test.{}", std::process::id());
        let before = change_count_of(Some(&name)).unwrap();
        set_text_of(Some(&name), "你好 RustFlows 📋").unwrap();
        assert_eq!(text_of(Some(&name)).as_deref(), Some("你好 RustFlows 📋"));
        assert!(change_count_of(Some(&name)).unwrap() > before);
        // 系统剪贴板只读访问可用。
        assert!(change_count().is_some());
    }

    /// 在私有剪贴板上读写 PNG，不影响用户的系统剪贴板。
    #[test]
    fn private_pasteboard_png_roundtrip() {
        const TINY_PNG: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        let name = format!("dev.rustflows.test.png.{}", std::process::id());
        let Some(before) = change_count_of(Some(&name)) else {
            panic!("无法读取私有剪贴板变化计数");
        };
        assert_eq!(set_png_of(Some(&name), TINY_PNG), Ok(()));
        assert_eq!(png_of(Some(&name)).as_deref(), Some(TINY_PNG));
        let Some(after) = change_count_of(Some(&name)) else {
            panic!("无法读取私有剪贴板更新后的变化计数");
        };
        assert!(after > before);
        assert!(set_png_of(Some(&name), &[]).is_err());
    }
}
