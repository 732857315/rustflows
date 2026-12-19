//! Windows DPAPI 本地敏感数据封装与解封（`CryptProtectData` / `CryptUnprotectData`）。
//!
//! 绑定当前 Windows 用户凭据，并传入 `CRYPTPROTECT_UI_FORBIDDEN` 确保绝不弹出交互窗口。

use std::ffi::c_void;
use std::ptr;

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x01;

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptProtectData(
        p_data_in: *const DataBlob,
        sz_data_descr: *const u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut c_void,
        p_prompt_struct: *const c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;

    fn CryptUnprotectData(
        p_data_in: *const DataBlob,
        ppsz_data_descr: *mut *mut u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut c_void,
        p_prompt_struct: *const c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(hmem: *mut c_void) -> *mut c_void;
}

struct LocalAllocGuard(*mut u8);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 是由 `CryptProtectData` / `CryptUnprotectData` 通过 `LocalAlloc` 分配的有效缓冲区，仅在此释放一次。
            let _ = unsafe { LocalFree(self.0.cast::<c_void>()) };
        }
    }
}

fn copy_and_free_blob(blob: DataBlob) -> Result<Vec<u8>, String> {
    let _guard = LocalAllocGuard(blob.pb_data);
    let len = blob.cb_data as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    if blob.pb_data.is_null() {
        return Err("DPAPI 返回空输出缓冲区指针".to_owned());
    }
    // SAFETY: DPAPI 成功返回且已校验 `len > 0`、`!blob.pb_data.is_null()`，`blob.pb_data` 在 `_guard` 释放前指向至少 `len` 字节已初始化内存。
    let slice = unsafe { std::slice::from_raw_parts(blob.pb_data, len) };
    Ok(slice.to_vec())
}

/// 使用当前 Windows 用户的 DPAPI 密钥加密明文字节。
pub fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    if plaintext.is_empty() {
        return Err("DPAPI 待保护数据为空".to_owned());
    }
    let cb_data = u32::try_from(plaintext.len())
        .map_err(|_| "DPAPI 待保护数据超过 u32 长度上限".to_owned())?;
    let in_blob = DataBlob {
        cb_data,
        pb_data: plaintext.as_ptr().cast_mut(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };
    // SAFETY: `in_blob` 指向 `plaintext` 的有效只读字节（Win32 保证 `CryptProtectData` 不修改输入缓冲），
    // `out_blob` 为有效可写输出结构体；其余可选指针均为 NULL，且 `CRYPTPROTECT_UI_FORBIDDEN` 禁止弹窗。
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            ptr::null(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CryptProtectData 失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    copy_and_free_blob(out_blob)
}

/// 使用当前 Windows 用户的 DPAPI 密钥解密由 [`dpapi_protect`] 生成的密文字节。
pub fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if ciphertext.is_empty() {
        return Err("DPAPI 待解封密文为空".to_owned());
    }
    let cb_data = u32::try_from(ciphertext.len())
        .map_err(|_| "DPAPI 待解封密文超过 u32 长度上限".to_owned())?;
    let in_blob = DataBlob {
        cb_data,
        pb_data: ciphertext.as_ptr().cast_mut(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };
    // SAFETY: `in_blob` 指向 `ciphertext` 的有效只读字节（Win32 保证 `CryptUnprotectData` 不修改输入缓冲），
    // `out_blob` 为有效可写输出结构体；`ppsz_data_descr` 为 NULL 故不会分配额外描述字符串。
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            ptr::null_mut(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CryptUnprotectData 失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    copy_and_free_blob(out_blob)
}
