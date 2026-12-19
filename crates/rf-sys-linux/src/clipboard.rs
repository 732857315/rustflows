//! Linux 剪贴板：在 Wayland / X11 下通过参数数组调用系统剪贴板工具，不经过 shell。

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use rf_platform_api::PlatformError;

/// 剪贴板 PNG 图片大小上限（16 MiB）。
const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;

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

fn run_read_bytes(program: &str, args: &[&str], max_bytes: usize) -> Option<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut buf = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let limit = u64::try_from(max_bytes.saturating_add(1)).ok()?;
        if stdout.take(limit).read_to_end(&mut buf).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }
    if buf.len() > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = child.wait().ok()?;
    (status.success() && !buf.is_empty()).then_some(buf)
}

fn run_write(program: &str, args: &[&str], data: &[u8]) -> Result<(), PlatformError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| PlatformError::Failed(format!("无法启动 {program}：{e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(data);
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

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// 读取当前剪贴板中的 PNG 图片字节（上限 16 MiB）。
pub(crate) fn png() -> Option<Vec<u8>> {
    if has_wayland()
        && let Some(data) = run_read_bytes("wl-paste", &["--type", "image/png"], MAX_PNG_BYTES)
    {
        return Some(data);
    }
    if has_x11()
        && let Some(data) = run_read_bytes(
            "xclip",
            &["-o", "-selection", "clipboard", "-t", "image/png"],
            MAX_PNG_BYTES,
        )
    {
        return Some(data);
    }
    None
}

/// 使用内容的 FNV-1a 64 位摘要作为变化计数（Linux X11/Wayland 无全局单调计数 API）。
/// 优先对文字求摘要；无文字时对 PNG 图片的长度与首尾各 64 字节求摘要，以触发图片剪贴板同步。
pub(crate) fn change_count() -> Option<u64> {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    if let Some(content) = text() {
        let hash = fnv1a_update(OFFSET, b"T:");
        return Some(fnv1a_update(hash, content.as_bytes()));
    }
    let img = png()?;
    let head = &img[..img.len().min(64)];
    let tail = &img[img.len().saturating_sub(64)..];
    let mut hash = fnv1a_update(OFFSET, b"P:");
    hash = fnv1a_update(hash, &(img.len() as u64).to_le_bytes());
    hash = fnv1a_update(hash, head);
    hash = fnv1a_update(hash, tail);
    Some(hash)
}

/// 写入文字到剪贴板。
pub(crate) fn set_text(value: &str) -> Result<(), PlatformError> {
    let bytes = value.as_bytes();
    if has_wayland() && run_write("wl-copy", &["--type", "text/plain"], bytes).is_ok() {
        return Ok(());
    }
    if has_x11() {
        if run_write("xclip", &["-i", "-selection", "clipboard"], bytes).is_ok() {
            return Ok(());
        }
        if run_write("xsel", &["--clipboard", "--input"], bytes).is_ok() {
            return Ok(());
        }
    }
    Err(PlatformError::Unsupported)
}

/// 写入 PNG 图片字节到剪贴板（上限 16 MiB）。
pub(crate) fn set_png(bytes: &[u8]) -> Result<(), PlatformError> {
    if bytes.is_empty() || bytes.len() > MAX_PNG_BYTES {
        return Err(PlatformError::Failed(
            "剪贴板图片为空或超过 16 MiB 上限".to_owned(),
        ));
    }
    if has_wayland() && run_write("wl-copy", &["--type", "image/png"], bytes).is_ok() {
        return Ok(());
    }
    if has_x11()
        && run_write(
            "xclip",
            &["-i", "-selection", "clipboard", "-t", "image/png"],
            bytes,
        )
        .is_ok()
    {
        return Ok(());
    }
    Err(PlatformError::Unsupported)
}
