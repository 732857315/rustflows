//! Linux 剪贴板：在 Wayland / X11 下通过参数数组调用系统剪贴板工具，不经过 shell。

use std::io::Write;
use std::process::{Command, Stdio};

use rf_platform_api::PlatformError;

fn has_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn has_x11() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

fn run_read(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).ok())
        .flatten()
}

fn run_write(program: &str, args: &[&str], text: &str) -> Result<(), PlatformError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| PlatformError::Failed(format!("无法启动 {program}：{e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let status = child
        .wait()
        .map_err(|e| PlatformError::Failed(format!("{program} 执行失败：{e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(PlatformError::Failed(format!("{program} 返回非零状态")))
    }
}

/// 读取当前剪贴板文字。
pub(crate) fn text() -> Option<String> {
    if has_wayland()
        && let Some(t) = run_read("wl-paste", &["--no-newline", "--type", "text/plain"])
    {
        return Some(t);
    }
    if has_x11() {
        if let Some(t) = run_read("xclip", &["-o", "-selection", "clipboard"]) {
            return Some(t);
        }
        if let Some(t) = run_read("xsel", &["--clipboard", "--output"]) {
            return Some(t);
        }
    }
    None
}

/// 使用内容的 FNV-1a 64 位摘要作为变化计数（Linux X11/Wayland 无全局单调计数 API）。
pub(crate) fn change_count() -> Option<u64> {
    let content = text()?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(hash)
}

/// 写入文字到剪贴板。
pub(crate) fn set_text(value: &str) -> Result<(), PlatformError> {
    if has_wayland() && run_write("wl-copy", &["--type", "text/plain"], value).is_ok() {
        return Ok(());
    }
    if has_x11() {
        if run_write("xclip", &["-i", "-selection", "clipboard"], value).is_ok() {
            return Ok(());
        }
        if run_write("xsel", &["--clipboard", "--input"], value).is_ok() {
            return Ok(());
        }
    }
    Err(PlatformError::Unsupported)
}
