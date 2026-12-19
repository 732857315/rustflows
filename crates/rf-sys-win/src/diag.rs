//! Windows 主线程卡顿无锁采样器（仅在看门狗检测到 GUI 卡死超过阈值时按需触发）。
//!
//! 为彻底规避加载器锁/堆锁死锁与悬空栈解引用：
//! 1. 仅在短暂挂起目标主线程期间执行纯内核调用（`GetThreadContext` + `ReadProcessMemory`）；
//! 2. 立即调用 `ResumeThread` 恢复主线程后，再在看门狗线程内通过 `GetModuleHandleExW`
//!    解析指令指针与栈上返回地址所属模块与偏移，输出如 `rip=win32u.dll+0x1234 stack=[...]`。

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, GetThreadContext, ReadProcessMemory,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread,
    THREAD_GET_CONTEXT, THREAD_SUSPEND_RESUME,
};

/// 16 字节对齐的 `CONTEXT` 包装，满足 Windows `GetThreadContext` 对齐要求。
#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

struct OwnedThreadHandle(HANDLE);

// SAFETY: Windows 线程句柄可在不同线程间安全传递并由 `SuspendThread`/`GetThreadContext`/`CloseHandle` 使用。
unsafe impl Send for OwnedThreadHandle {}
// SAFETY: `OwnedThreadHandle` 仅存储只读句柄值，且仅由单一看门狗线程顺序调用采样。
unsafe impl Sync for OwnedThreadHandle {}

impl Drop for OwnedThreadHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由 `OpenThread` 拥有，仅在 Drop 时释放一次。
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// 在当前线程（GUI 主线程）上创建一个可供后台看门狗调用的卡顿采样闭包。
pub(crate) fn make_current_thread_stall_sampler()
-> Option<Arc<dyn Fn() -> Option<String> + Send + Sync>> {
    // SAFETY: `GetCurrentThreadId` 读取当前线程编号，无前置条件。
    let tid = unsafe { GetCurrentThreadId() };
    // SAFETY: 仅请求当前进程自身主线程的挂起/读取上下文权限。
    let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT, 0, tid) };
    if handle.is_null() {
        return None;
    }
    let owned = Arc::new(OwnedThreadHandle(handle));
    Some(Arc::new(move || sample_thread(owned.0)))
}

fn sample_thread(handle: HANDLE) -> Option<String> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let mut ctx = AlignedContext(CONTEXT::default());
        #[cfg(target_arch = "x86_64")]
        {
            use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_AMD64;
            ctx.0.ContextFlags = CONTEXT_CONTROL_AMD64;
        }
        #[cfg(target_arch = "aarch64")]
        {
            use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT_CONTROL_ARM64;
            ctx.0.ContextFlags = CONTEXT_CONTROL_ARM64;
        }

        // SAFETY: `handle` 为已打开的主线程句柄；若返回 `u32::MAX` 说明挂起失败。
        let prev_suspend = unsafe { SuspendThread(handle) };
        if prev_suspend == u32::MAX {
            return None;
        }

        // SAFETY: 目标线程当前已挂起且 `ctx` 按 16 字节对齐。
        let got_ctx = unsafe { GetThreadContext(handle, &raw mut ctx.0) } != 0;

        let mut stack_words = [0u64; 96];
        let mut bytes_read: usize = 0;
        let (ip, sp) = if got_ctx {
            #[cfg(target_arch = "x86_64")]
            let pair = (ctx.0.Rip, ctx.0.Rsp);
            #[cfg(target_arch = "aarch64")]
            let pair = (ctx.0.Pc, ctx.0.Sp);
            pair
        } else {
            (0, 0)
        };
        if got_ctx && sp != 0 {
            // SAFETY: `GetCurrentProcess` 返回伪句柄，无需关闭。
            let proc = unsafe { GetCurrentProcess() };
            // SAFETY: `ReadProcessMemory` 为纯内核读取，不会因页未映射触发异常，也不持加载器/堆锁。
            let _ = unsafe {
                ReadProcessMemory(
                    proc,
                    sp as *const c_void,
                    stack_words.as_mut_ptr().cast::<c_void>(),
                    stack_words.len() * size_of::<u64>(),
                    &raw mut bytes_read,
                )
            };
        }

        // SAFETY: 与上方成功的 `SuspendThread` 严格成对调用，立即恢复主线程后再做符号/模块解析。
        unsafe { ResumeThread(handle) };

        if !got_ctx {
            return None;
        }

        let rip_label = format_addr(ip);
        let word_count = (bytes_read / size_of::<u64>()).min(stack_words.len());
        let mut frames: Vec<String> = Vec::new();
        for &w in &stack_words[..word_count] {
            if w < 0x10000 {
                continue;
            }
            if let Some(lbl) = resolve_module_addr(w)
                && frames.last().map(String::as_str) != Some(lbl.as_str())
                && lbl != rip_label
            {
                frames.push(lbl);
                if frames.len() >= 10 {
                    break;
                }
            }
        }
        if frames.is_empty() {
            Some(format!("rip={rip_label}"))
        } else {
            Some(format!("rip={rip_label} stack=[{}]", frames.join(",")))
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = handle;
        None
    }
}

fn format_addr(addr: u64) -> String {
    resolve_module_addr(addr).unwrap_or_else(|| format!("0x{addr:x}"))
}

fn resolve_module_addr(addr: u64) -> Option<String> {
    let mut module: HMODULE = ptr::null_mut();
    let flags =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    // SAFETY: 使用 `FROM_ADDRESS | UNCHANGED_REFCOUNT` 查询地址所属模块，不增减引用计数也不解引用该地址。
    let ok = unsafe { GetModuleHandleExW(flags, addr as usize as *const u16, &raw mut module) };
    if ok == 0 || module.is_null() {
        return None;
    }
    let base = module as usize as u64;
    let offset = addr.saturating_sub(base);
    let mut buf = [0u16; 260];
    // SAFETY: `module` 为本进程有效模块句柄，`buf` 长度 260 足以容纳常规路径。
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 {
        return Some(format!("mod+0x{offset:x}"));
    }
    let full = String::from_utf16_lossy(&buf[..len.min(buf.len())]);
    let name = full
        .rsplit(['\\', '/'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("mod");
    Some(format!("{name}+0x{offset:x}"))
}
