//! Linux Wayland `xdg-desktop-portal` 集成（`ScreenCast` 采集与 `RemoteDesktop` 输入注入）。
//!
//! 全部通过 `std::process::Command` 参数数组直接调用 `gdbus` 与 `gst-launch-1.0`
//! （不经过 shell、零 `unsafe`、无 glibc 动态库依赖），在 `gnu` 与 `musl` 目标上均可编译。
//!
//! - `ScreenCast`：`CreateSession` → `SelectSources`（`MONITOR`）→ `Start`（由合成器弹出原生授权框），
//!   获取 PipeWire `node_id` 后启动 `gst-launch-1.0` 输出紧凑 BGRA 帧；
//! - `RemoteDesktop`：按需发起 `CreateSession` → `SelectDevices` → `Start`，若用户拒绝或未授权
//!   则返回 `PermissionDenied(Permission::Accessibility)`，绝不静默成功。
//! - 注：当前通过独立 `gdbus` 子进程交互，不引入额外 D-Bus crate；部分桌面门户若在调用方断开
//!   总线连接时自动回收会话，会在 `Start` 或后续注入时返回错误。

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_platform_api::{InputInjector, Permission, PlatformError, ScreenFrame, ScreenStream};

use crate::audio::find_cmd;
use crate::convert::{scaled_size, wheel_clicks};
use crate::keymap::{EVDEV_TO_X11_OFFSET, hid_to_x11};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE_SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const IFACE_REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";
const IFACE_SESSION: &str = "org.freedesktop.portal.Session";

/// 等待用户确认门户授权弹窗的超时时间。
const PORTAL_TIMEOUT: Duration = Duration::from_secs(30);
/// 门户未返回 `size` 元数据时的默认采集分辨率。
const DEFAULT_WIDTH: u32 = 1920;
const DEFAULT_HEIGHT: u32 = 1080;
/// 单帧 BGRA 缓冲上限（256 MiB），防止异常维度导致内存过度分配。
const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// `gdbus monitor` 单行最大读取字节数（1 MiB）。
const MAX_MONITOR_LINE: usize = 1024 * 1024;

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct PortalCaps {
    screen_cast: bool,
    remote_desktop: bool,
}

/// 当前进程是否运行在 Wayland 会话中（`$WAYLAND_DISPLAY` 非空）。
pub(crate) fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn portal_caps() -> PortalCaps {
    static CAPS: OnceLock<PortalCaps> = OnceLock::new();
    *CAPS.get_or_init(|| {
        if !is_wayland_session() {
            return PortalCaps {
                screen_cast: false,
                remote_desktop: false,
            };
        }
        let Some(gdbus) = find_cmd("gdbus") else {
            return PortalCaps {
                screen_cast: false,
                remote_desktop: false,
            };
        };
        let out = Command::new(gdbus)
            .args([
                "introspect",
                "--session",
                "--dest",
                PORTAL_DEST,
                "--object-path",
                PORTAL_PATH,
            ])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else {
            return PortalCaps {
                screen_cast: false,
                remote_desktop: false,
            };
        };
        if !out.status.success() {
            return PortalCaps {
                screen_cast: false,
                remote_desktop: false,
            };
        }
        let text = String::from_utf8_lossy(&out.stdout);
        PortalCaps {
            screen_cast: text.contains("ScreenCast"),
            remote_desktop: text.contains("RemoteDesktop"),
        }
    })
}

/// 当前 Wayland 会话是否检测到 `xdg-desktop-portal` 的 `ScreenCast` 接口（结果缓存）。
pub(crate) fn portal_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| portal_caps().screen_cast)
}

fn remote_desktop_available() -> bool {
    portal_caps().remote_desktop
}

/// 是否具备 Wayland 屏幕采集条件（`ScreenCast` 门户 + `gst-launch-1.0`）。
pub(crate) fn capture_available() -> bool {
    portal_available() && find_cmd("gst-launch-1.0").is_some()
}

fn next_token(prefix: &str) -> String {
    let pid = std::process::id();
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("rf_{prefix}_{pid}_{seq}")
}

fn is_valid_dbus_object_path(path: &str) -> bool {
    if !path.starts_with('/') || path.len() < 2 || path.ends_with('/') {
        return false;
    }
    if path.contains("//") {
        return false;
    }
    path.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
}

fn skip_ws(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_ascii_whitespace())
}

fn extract_quoted(s: &str) -> Option<&str> {
    let s = skip_ws(s);
    let quote = s.as_bytes().first().copied()?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let rest = &s[1..];
    let end = rest.find(char::from(quote))?;
    Some(&rest[..end])
}

fn strip_gvariant_int_tag(s: &str) -> &str {
    let s = skip_ws(s);
    for tag in ["uint32", "int32", "uint64", "int64"] {
        if let Some(rest) = s.strip_prefix(tag)
            && rest.as_bytes().first().is_some_and(u8::is_ascii_whitespace)
        {
            return skip_ws(rest);
        }
    }
    s
}

fn take_u32(s: &str) -> Option<(u32, &str)> {
    let s = strip_gvariant_int_tag(s);
    let len = s
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    if len == 0 {
        return None;
    }
    let val = s[..len].parse::<u32>().ok()?;
    Some((val, &s[len..]))
}

fn find_dict_value<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let single = format!("'{key}'");
    let double = format!("\"{key}\"");
    let mut search = s;
    loop {
        let pos = match (search.find(&single), search.find(&double)) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => return None,
        };
        let key_len = key.len() + 2;
        let after_key = skip_ws(&search[pos + key_len..]);
        if let Some(after_colon) = after_key.strip_prefix(':') {
            return Some(skip_ws(after_colon));
        }
        search = &search[pos + key_len..];
    }
}

/// 从 `gdbus call` 返回文本中解析 `request_handle` 对象路径。
fn parse_request_handle(output: &str) -> Option<String> {
    let candidate = if let Some(idx) = output.find("objectpath") {
        let after = &output[idx + "objectpath".len()..];
        if after.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
            extract_quoted(after)?
        } else {
            return None;
        }
    } else {
        let trimmed = output.trim().trim_start_matches('(');
        extract_quoted(trimmed)?
    };
    is_valid_dbus_object_path(candidate).then(|| candidate.to_owned())
}

/// 从 `gdbus monitor` 输出行中解析 `org.freedesktop.portal.Request.Response` 的响应码与结果字典。
fn parse_response_line(line: &str) -> Option<(u32, String)> {
    let sig = format!("{IFACE_REQUEST}.Response");
    let idx = line.find(&sig)?;
    let after = &line[idx + sig.len()..];
    let open = after.find('(')?;
    let close = after.rfind(')')?;
    if close <= open {
        return None;
    }
    let inner = &after[open + 1..close];
    let (code, rest) = take_u32(inner)?;
    let rest = skip_ws(rest).strip_prefix(',')?;
    Some((code, rest.trim().to_owned()))
}

/// 从 `gdbus` GVariant 字典或响应行中提取 `session_handle`。
fn parse_session_handle(text: &str) -> Option<String> {
    let val = find_dict_value(text, "session_handle")?;
    let val = skip_ws(val.strip_prefix('<').unwrap_or(val));
    let val = if let Some(after) = val.strip_prefix("objectpath")
        && after.as_bytes().first().is_some_and(u8::is_ascii_whitespace)
    {
        skip_ws(after)
    } else {
        val
    };
    let handle = extract_quoted(val)?;
    is_valid_dbus_object_path(handle).then(|| handle.to_owned())
}

/// 从 `ScreenCast.Start` 结果中提取首个 PipeWire 流的 `node_id`。
fn parse_node_id(text: &str) -> Option<u32> {
    let val = find_dict_value(text, "streams")?;
    let open_bracket = val.find('[')?;
    let inner = skip_ws(&val[open_bracket + 1..]);
    if inner.starts_with(']') {
        return None;
    }
    let tuple = inner.strip_prefix('(')?;
    let (node_id, rest) = take_u32(tuple)?;
    if !skip_ws(rest).starts_with(',') {
        return None;
    }
    Some(node_id)
}

/// 从 `ScreenCast.Start` 结果中提取首个流的 `size` `(width, height)`。
fn parse_stream_size(text: &str) -> Option<(u32, u32)> {
    let streams = find_dict_value(text, "streams")?;
    let open_bracket = streams.find('[')?;
    let size_val = find_dict_value(&streams[open_bracket + 1..], "size")?;
    let open_paren = size_val.find('(')?;
    let inner = &size_val[open_paren + 1..];
    let (w, rest) = take_u32(inner)?;
    let rest = skip_ws(rest).strip_prefix(',')?;
    let (h, _) = take_u32(rest)?;
    Some((w, h))
}

/// 从 `RemoteDesktop.Start` 结果中提取已授权设备掩码 `devices`。
fn parse_devices(text: &str) -> Option<u32> {
    let val = find_dict_value(text, "devices")?;
    let val = skip_ws(val.strip_prefix('<').unwrap_or(val));
    let (mask, _) = take_u32(val)?;
    Some(mask)
}

/// 等比缩放至不超过 `max_width`，并将宽高向下对齐为不小于 2 的偶数（满足 NV12/H.264 对齐要求）。
fn even_scaled_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let (w, h) = scaled_size(width, height, max_width);
    ((w & !1).max(2), (h & !1).max(2))
}

/// RustFlows 鼠标按钮（1 左、2 右、3 中、4 后退、5 前进）→ Linux evdev 按钮码。
fn button_to_evdev(button: u8) -> Option<i32> {
    match button {
        1 => Some(0x110), // BTN_LEFT (272)
        2 => Some(0x111), // BTN_RIGHT (273)
        3 => Some(0x112), // BTN_MIDDLE (274)
        4 => Some(0x113), // BTN_SIDE (275)
        5 => Some(0x114), // BTN_EXTRA (276)
        _ => None,
    }
}

fn gdbus_call(
    gdbus: &Path,
    object_path: &str,
    method: &str,
    args: &[&str],
) -> Result<String, String> {
    let out = Command::new(gdbus)
        .args([
            "call",
            "--session",
            "--dest",
            PORTAL_DEST,
            "--object-path",
            object_path,
            "--method",
            method,
            "--",
        ])
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("无法执行 gdbus：{e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(if err.is_empty() {
            format!("gdbus 调用 {method} 失败（非零退出）")
        } else {
            err
        })
    }
}

fn close_session(gdbus: &Path, session_handle: &str) {
    if !is_valid_dbus_object_path(session_handle) {
        return;
    }
    let _ = Command::new(gdbus)
        .args([
            "call",
            "--session",
            "--dest",
            PORTAL_DEST,
            "--object-path",
            session_handle,
            "--method",
            &format!("{IFACE_SESSION}.Close"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct SessionGuard<'a> {
    gdbus: &'a Path,
    handle: Option<String>,
}

impl<'a> SessionGuard<'a> {
    fn new(gdbus: &'a Path, handle: String) -> Self {
        Self {
            gdbus,
            handle: Some(handle),
        }
    }

    fn disarm(mut self) -> String {
        self.handle.take().unwrap_or_default()
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(ref handle) = self.handle {
            close_session(self.gdbus, handle);
        }
    }
}

fn wait_portal_response(
    gdbus: &Path,
    request_handle: &str,
    timeout: Duration,
) -> Result<(u32, String), String> {
    let mut child = Command::new(gdbus)
        .args([
            "monitor",
            "--session",
            "--dest",
            PORTAL_DEST,
            "--object-path",
            request_handle,
        ])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("无法启动 gdbus monitor：{e}"))?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("无法获取 gdbus monitor 输出管道".to_owned());
    };

    let (tx, rx) = mpsc::channel::<String>();
    let reader = thread::Builder::new()
        .name("rf-portal-mon".to_owned())
        .spawn(move || {
            let mut br = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                let mut chunk = (&mut br).take((MAX_MONITOR_LINE + 1) as u64);
                match chunk.read_until(b'\n', &mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&raw).into_owned();
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    let reader = match reader {
        Ok(h) => h,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("无法创建门户监听线程：{e}"));
        }
    };

    let deadline = Instant::now() + timeout;
    let mut result = Err("等待桌面门户响应超时".to_owned());
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(parsed) = parse_response_line(&line) {
                    result = Ok(parsed);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                result = Err("gdbus monitor 在收到响应前退出".to_owned());
                break;
            }
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    result
}

fn call_portal_request(
    gdbus: &Path,
    method: &str,
    args: &[&str],
) -> Result<(u32, String), String> {
    let reply = gdbus_call(gdbus, PORTAL_PATH, method, args)?;
    let handle = parse_request_handle(&reply)
        .ok_or_else(|| format!("无法从 {method} 返回值解析 request_handle"))?;
    wait_portal_response(gdbus, &handle, PORTAL_TIMEOUT)
}

/// Wayland `ScreenCast` 屏幕采集流（经 PipeWire + GStreamer 输出紧凑 BGRA）。
struct WaylandScreenStream {
    latest: Arc<Mutex<Option<ScreenFrame>>>,
    stop: Arc<AtomicBool>,
    child: Option<Child>,
    thread: Option<JoinHandle<()>>,
    gdbus: PathBuf,
    session_handle: String,
}

impl std::fmt::Debug for WaylandScreenStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandScreenStream")
            .finish_non_exhaustive()
    }
}

impl ScreenStream for WaylandScreenStream {
    fn latest(&mut self) -> Option<ScreenFrame> {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl Drop for WaylandScreenStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        close_session(&self.gdbus, &self.session_handle);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 启动 Wayland `xdg-desktop-portal` `ScreenCast` 采集流（会触发合成器原生共享确认框）。
pub(crate) fn start_screen_stream(max_width: u32) -> Result<Box<dyn ScreenStream>, PlatformError> {
    if !capture_available() {
        return Err(PlatformError::Unsupported);
    }
    let gdbus = find_cmd("gdbus").ok_or(PlatformError::Unsupported)?;
    let gst = find_cmd("gst-launch-1.0").ok_or(PlatformError::Unsupported)?;

    let req1 = next_token("sc_create");
    let sess_tok = next_token("sc_sess");
    let create_opts = format!("{{'handle_token': <'{req1}'>, 'session_handle_token': <'{sess_tok}'>}}");
    let (code, results) =
        call_portal_request(&gdbus, &format!("{IFACE_SCREEN_CAST}.CreateSession"), &[&create_opts])
            .map_err(PlatformError::Failed)?;
    if code != 0 {
        return Err(PlatformError::PermissionDenied(Permission::ScreenCapture));
    }
    let session_handle = parse_session_handle(&results)
        .ok_or_else(|| PlatformError::Failed("ScreenCast.CreateSession 未返回 session_handle".to_owned()))?;
    let guard = SessionGuard::new(&gdbus, session_handle.clone());

    let req2 = next_token("sc_select");
    let select_opts = format!("{{'handle_token': <'{req2}'>, 'types': <uint32 1>}}");
    let (code, _) = call_portal_request(
        &gdbus,
        &format!("{IFACE_SCREEN_CAST}.SelectSources"),
        &[&session_handle, &select_opts],
    )
    .map_err(PlatformError::Failed)?;
    if code != 0 {
        return Err(PlatformError::PermissionDenied(Permission::ScreenCapture));
    }

    let req3 = next_token("sc_start");
    let start_opts = format!("{{'handle_token': <'{req3}'>}}");
    let (code, results) = call_portal_request(
        &gdbus,
        &format!("{IFACE_SCREEN_CAST}.Start"),
        &[&session_handle, "", &start_opts],
    )
    .map_err(PlatformError::Failed)?;
    if code != 0 {
        return Err(PlatformError::PermissionDenied(Permission::ScreenCapture));
    }

    let node_id = parse_node_id(&results)
        .ok_or_else(|| PlatformError::Failed("ScreenCast.Start 未返回 PipeWire node_id".to_owned()))?;
    let (raw_w, raw_h) = parse_stream_size(&results)
        .filter(|&(w, h)| w > 0 && h > 0)
        .unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT));
    let (w, h) = even_scaled_size(raw_w, raw_h, max_width);
    let stride = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Failed("采集帧行宽溢出".to_owned()))?;
    let frame_bytes = stride
        .checked_mul(h as usize)
        .filter(|&n| n <= MAX_FRAME_BYTES)
        .ok_or_else(|| PlatformError::Failed("采集帧尺寸超出上限".to_owned()))?;

    let path_arg = format!("path={node_id}");
    let caps = format!("video/x-raw,format=BGRA,width={w},height={h}");
    let mut child = Command::new(gst)
        .args([
            "-q",
            "pipewiresrc",
            &path_arg,
            "do-timestamp=true",
            "!",
            "videoconvert",
            "!",
            "videoscale",
            "!",
            &caps,
            "!",
            "fdsink",
            "fd=1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| PlatformError::Failed(format!("无法启动 gst-launch-1.0：{e}")))?;

    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(PlatformError::Failed("无法获取 GStreamer 标准输出管道".to_owned()));
    };

    let latest = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let latest_bg = Arc::clone(&latest);
    let stop_bg = Arc::clone(&stop);

    let thread = match thread::Builder::new()
        .name("rf-wayland-cap".to_owned())
        .spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                let mut data = vec![0u8; frame_bytes];
                if stdout.read_exact(&mut data).is_err() {
                    break;
                }
                let frame = ScreenFrame {
                    width: w,
                    height: h,
                    stride,
                    data,
                };
                *latest_bg.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PlatformError::Failed(format!("无法创建 Wayland 采集线程：{e}")));
        }
    };

    let session_handle = guard.disarm();
    Ok(Box::new(WaylandScreenStream {
        latest,
        stop,
        child: Some(child),
        thread: Some(thread),
        gdbus,
        session_handle,
    }))
}

/// Wayland `RemoteDesktop` 输入注入器（尽力通过 `gdbus call` 转发键鼠事件）。
pub(crate) struct WaylandInputInjector {
    gdbus: PathBuf,
    session_handle: String,
    stream_id: u32,
    width: u32,
    height: u32,
    held_buttons: Vec<i32>,
    held_keys: Vec<i32>,
    last_err: Option<String>,
}

impl std::fmt::Debug for WaylandInputInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandInputInjector")
            .field("stream_id", &self.stream_id)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl WaylandInputInjector {
    fn notify(&mut self, method: &str, args: &[&str]) {
        let full = format!("{IFACE_REMOTE_DESKTOP}.{method}");
        let mut call_args = Vec::with_capacity(args.len() + 2);
        call_args.push(self.session_handle.as_str());
        call_args.push("{}");
        call_args.extend_from_slice(args);
        match gdbus_call(&self.gdbus, PORTAL_PATH, &full, &call_args) {
            Ok(_) => self.last_err = None,
            Err(e) => self.last_err = Some(e),
        }
    }

    fn send_button(&mut self, code: i32, pressed: bool) {
        let c = code.to_string();
        let s = if pressed { "1" } else { "0" };
        self.notify("NotifyPointerButton", &[&c, s]);
    }

    fn send_key(&mut self, code: i32, pressed: bool) {
        let c = code.to_string();
        let s = if pressed { "1" } else { "0" };
        self.notify("NotifyKeyboardKeycode", &[&c, s]);
    }
}

impl InputInjector for WaylandInputInjector {
    fn pointer_absolute(&mut self, _display: u32, x: u16, y: u16) {
        let max_x = f64::from(self.width.saturating_sub(1).max(1));
        let max_y = f64::from(self.height.saturating_sub(1).max(1));
        let px = (f64::from(x) / 65535.0) * max_x;
        let py = (f64::from(y) / 65535.0) * max_y;
        let stream = self.stream_id.to_string();
        let xs = format!("{px:.3}");
        let ys = format!("{py:.3}");
        self.notify("NotifyPointerMotionAbsolute", &[&stream, &xs, &ys]);
    }

    fn pointer_relative(&mut self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let dxs = format!("{dx}.0");
        let dys = format!("{dy}.0");
        self.notify("NotifyPointerMotion", &[&dxs, &dys]);
    }

    fn button(&mut self, button: u8, pressed: bool) {
        let Some(code) = button_to_evdev(button) else {
            return;
        };
        if pressed {
            if !self.held_buttons.contains(&code) {
                self.held_buttons.push(code);
            }
        } else {
            self.held_buttons.retain(|&c| c != code);
        }
        self.send_button(code, pressed);
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        if let Some((_, count)) = wheel_clicks(dy, 4, 5) {
            // Wayland 纵轴（axis=0）正方向为向下滚动，与 X11（dy>0 向上）相反。
            let steps = if dy > 0 {
                -(count as i32)
            } else {
                count as i32
            };
            let s = steps.to_string();
            self.notify("NotifyPointerAxisDiscrete", &["0", &s]);
        }
        if let Some((_, count)) = wheel_clicks(dx, 7, 6) {
            let steps = if dx > 0 {
                count as i32
            } else {
                -(count as i32)
            };
            let s = steps.to_string();
            self.notify("NotifyPointerAxisDiscrete", &["1", &s]);
        }
    }

    fn key(&mut self, usage: u16, pressed: bool) {
        let Some(evdev) = hid_to_x11(usage).and_then(|k| k.checked_sub(EVDEV_TO_X11_OFFSET)) else {
            return;
        };
        let code = i32::from(evdev);
        if pressed {
            if !self.held_keys.contains(&code) {
                self.held_keys.push(code);
            }
        } else {
            self.held_keys.retain(|&c| c != code);
        }
        self.send_key(code, pressed);
    }

    fn last_error(&self) -> Option<String> {
        self.last_err.clone()
    }
}

impl Drop for WaylandInputInjector {
    fn drop(&mut self) {
        for code in std::mem::take(&mut self.held_buttons) {
            self.send_button(code, false);
        }
        for code in std::mem::take(&mut self.held_keys) {
            self.send_key(code, false);
        }
        close_session(&self.gdbus, &self.session_handle);
    }
}

/// 请求 Wayland `RemoteDesktop` 门户会话并创建输入注入器；未获授权时返回 `PermissionDenied(Accessibility)`。
pub(crate) fn start_input_injector() -> Result<Box<dyn InputInjector>, PlatformError> {
    if !is_wayland_session() || !remote_desktop_available() {
        return Err(PlatformError::Unsupported);
    }
    let gdbus = find_cmd("gdbus").ok_or(PlatformError::Unsupported)?;

    let req1 = next_token("rd_create");
    let sess_tok = next_token("rd_sess");
    let create_opts = format!("{{'handle_token': <'{req1}'>, 'session_handle_token': <'{sess_tok}'>}}");
    let (code, results) = call_portal_request(
        &gdbus,
        &format!("{IFACE_REMOTE_DESKTOP}.CreateSession"),
        &[&create_opts],
    )
    .map_err(|_| PlatformError::PermissionDenied(Permission::Accessibility))?;
    if code != 0 {
        return Err(PlatformError::PermissionDenied(Permission::Accessibility));
    }
    let session_handle = parse_session_handle(&results)
        .ok_or(PlatformError::PermissionDenied(Permission::Accessibility))?;
    let guard = SessionGuard::new(&gdbus, session_handle.clone());

    let req2 = next_token("rd_select");
    // 1 = KEYBOARD, 2 = POINTER -> 3 = KEYBOARD | POINTER
    let select_opts = format!("{{'handle_token': <'{req2}'>, 'types': <uint32 3>}}");
    let (code, _) = call_portal_request(
        &gdbus,
        &format!("{IFACE_REMOTE_DESKTOP}.SelectDevices"),
        &[&session_handle, &select_opts],
    )
    .map_err(|_| PlatformError::PermissionDenied(Permission::Accessibility))?;
    if code != 0 {
        return Err(PlatformError::PermissionDenied(Permission::Accessibility));
    }

    let req3 = next_token("rd_start");
    let start_opts = format!("{{'handle_token': <'{req3}'>}}");
    let (code, results) = call_portal_request(
        &gdbus,
        &format!("{IFACE_REMOTE_DESKTOP}.Start"),
        &[&session_handle, "", &start_opts],
    )
    .map_err(|_| PlatformError::PermissionDenied(Permission::Accessibility))?;
    if code != 0 || parse_devices(&results) == Some(0) {
        return Err(PlatformError::PermissionDenied(Permission::Accessibility));
    }

    let stream_id = parse_node_id(&results).unwrap_or(0);
    let (width, height) = parse_stream_size(&results)
        .filter(|&(w, h)| w > 0 && h > 0)
        .unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT));
    let session_handle = guard.disarm();

    Ok(Box::new(WaylandInputInjector {
        gdbus,
        session_handle,
        stream_id,
        width,
        height,
        held_buttons: Vec::new(),
        held_keys: Vec::new(),
        last_err: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_handle_variants() {
        assert_eq!(
            parse_request_handle("(objectpath '/org/freedesktop/portal/desktop/request/1_42/rf_1',)\n"),
            Some("/org/freedesktop/portal/desktop/request/1_42/rf_1".to_owned())
        );
        assert_eq!(
            parse_request_handle("('/org/freedesktop/portal/desktop/request/1_7/tok',)\n"),
            Some("/org/freedesktop/portal/desktop/request/1_7/tok".to_owned())
        );
        assert_eq!(
            parse_request_handle("(objectpath 'not/a/path',)\n"),
            None
        );
        assert_eq!(
            parse_request_handle("(objectpath '/org/bad;rm',)\n"),
            None
        );
    }

    #[test]
    fn parses_session_handle_from_gvariant() {
        let s1 = "{'session_handle': <'/org/freedesktop/portal/desktop/session/1_42/rf_s1'>}";
        assert_eq!(
            parse_session_handle(s1),
            Some("/org/freedesktop/portal/desktop/session/1_42/rf_s1".to_owned())
        );
        let s2 = "{'session_handle': <objectpath '/org/freedesktop/portal/desktop/session/1_9/s2'>}";
        assert_eq!(
            parse_session_handle(s2),
            Some("/org/freedesktop/portal/desktop/session/1_9/s2".to_owned())
        );
        assert_eq!(parse_session_handle("{'other': <'x'>}"), None);
        assert_eq!(parse_session_handle("{'session_handle': <'/trailing/'>}"), None);
    }

    #[test]
    fn parses_response_node_id_and_size() {
        let line = "/org/freedesktop/portal/desktop/request/1_42/rf_3: org.freedesktop.portal.Request.Response (uint32 0, {'streams': <[(uint32 52, {'position': <(0, 0)>, 'size': <(1920, 1080)>, 'source_type': <uint32 1>})]>})";
        let parsed = parse_response_line(line);
        assert!(parsed.is_some());
        if let Some((code, body)) = parsed {
            assert_eq!(code, 0);
            assert_eq!(parse_node_id(&body), Some(52));
            assert_eq!(parse_stream_size(&body), Some((1920, 1080)));
        }

        let untyped = "{'streams': <@a(ua{sv}) [(42, {'size': <(int32 2560, int32 1440)>})]>}";
        assert_eq!(parse_node_id(untyped), Some(42));
        assert_eq!(parse_stream_size(untyped), Some((2560, 1440)));

        let no_size = "{'streams': <[(77, {})]>}";
        assert_eq!(parse_node_id(no_size), Some(77));
        assert_eq!(parse_stream_size(no_size), None);

        assert_eq!(parse_node_id("{'streams': <@a(ua{sv}) []>}"), None);
        assert_eq!(
            parse_response_line(
                "/p: org.freedesktop.portal.Request.Response (uint32 1, @a{sv} {})"
            ),
            Some((1, "@a{sv} {}".to_owned()))
        );
    }

    #[test]
    fn parses_remote_desktop_devices_and_evdev_buttons() {
        assert_eq!(parse_devices("{'devices': <uint32 3>}"), Some(3));
        assert_eq!(parse_devices("{'devices': <uint32 0>}"), Some(0));
        assert_eq!(parse_devices("{}"), None);
        assert_eq!(button_to_evdev(1), Some(272));
        assert_eq!(button_to_evdev(2), Some(273));
        assert_eq!(button_to_evdev(3), Some(274));
        assert_eq!(button_to_evdev(0), None);
    }

    #[test]
    fn computes_even_scaled_size() {
        assert_eq!(even_scaled_size(1920, 1080, 1280), (1280, 720));
        assert_eq!(even_scaled_size(1920, 1080, 0), (1920, 1080));
        assert_eq!(even_scaled_size(1921, 1081, 0), (1920, 1080));
        assert_eq!(even_scaled_size(1920, 1080, 1365), (1364, 766));
        assert_eq!(even_scaled_size(3, 3, 0), (2, 2));
        assert_eq!(even_scaled_size(0, 1080, 1280), (2, 2));
    }
}
