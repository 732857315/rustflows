//! 移动平台（Android / Meta Quest / iOS）内置纯 Rust SSH 客户端。
//!
//! - 基于 `russh`（`ring` 后端）与独立单线程 Tokio 运行时，完全不使用外部进程，无 `unsafe`；
//! - 主机密钥严格按 `<data_dir>/terminal/known_hosts.txt`（`<alias> <sha256-hex>`）校验：
//!   匹配放行；变化时直接拒绝并输出红色告警；首次连接需在终端中输入精确 `yes` 后才持久化并继续；
//! - 密码直接在终端内以不回显方式读取（最多 3 次重试），不落盘，用完即覆写并释放；
//! - 复用 [`Session`] 的 `Backend::Remote` 通道与唤醒器。

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rf_plugin::Waker;
use rf_terminal::TerminalSize;
use russh::client::{self, AuthResult, Handler};
use russh::keys::{HashAlg, PublicKey};
use russh::{ChannelMsg, Disconnect, MethodKind};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::session::{CHANNEL_CHUNKS, RemoteCmd, Session};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HOST_KEY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_LINE_BYTES: usize = 512;
const MAX_PASSWORD_ATTEMPTS: usize = 3;

#[derive(Clone)]
struct OutputSink {
    tx: SyncSender<Vec<u8>>,
    waker: Option<Waker>,
}

impl OutputSink {
    fn wake(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    async fn send_bytes(&self, mut data: Vec<u8>) -> bool {
        loop {
            match self.tx.try_send(data) {
                Ok(()) => {
                    self.wake();
                    return true;
                }
                Err(TrySendError::Full(returned)) => {
                    data = returned;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }

    async fn send_text(&self, text: &str) {
        let _ = self.send_bytes(text.as_bytes().to_vec()).await;
    }

    fn send_blocking(&self, text: &str) {
        let _ = self.tx.send(text.as_bytes().to_vec());
        self.wake();
    }
}

#[derive(Clone)]
struct SharedSize(Arc<AtomicU32>);

impl SharedSize {
    fn new(cols: u16, rows: u16) -> Self {
        Self(Arc::new(AtomicU32::new(
            (u32::from(cols) << 16) | u32::from(rows),
        )))
    }

    fn store(&self, cols: u16, rows: u16) {
        self.0.store(
            (u32::from(cols) << 16) | u32::from(rows),
            Ordering::Release,
        );
    }

    fn load(&self) -> (u16, u16) {
        let packed = self.0.load(Ordering::Acquire);
        ((packed >> 16) as u16, (packed & 0xffff) as u16)
    }
}

#[derive(Clone)]
struct SharedExitNote(Arc<Mutex<Option<String>>>);

impl SharedExitNote {
    fn set_if_empty(&self, note: String) {
        if let Ok(mut guard) = self.0.lock()
            && guard.is_none()
        {
            *guard = Some(note);
        }
    }

    fn set(&self, note: String) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(note);
        }
    }
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        *b = 0;
    }
    std::hint::black_box(bytes);
}

fn pop_utf8_char(buf: &mut Vec<u8>) -> bool {
    let Some(mut last) = buf.pop() else {
        return false;
    };
    while (last & 0b1100_0000) == 0b1000_0000 {
        match buf.pop() {
            Some(prev) => last = prev,
            None => break,
        }
    }
    true
}

enum LineOutcome {
    Line(String),
    Cancelled,
    TimedOut,
}

async fn read_line(
    cmd_rx: &mut UnboundedReceiver<RemoteCmd>,
    out: &OutputSink,
    size: &SharedSize,
    echo: bool,
    timeout: Option<Duration>,
    skip_next_lf: &mut bool,
) -> LineOutcome {
    let fut = async {
        let mut buf: Vec<u8> = Vec::new();
        loop {
            match cmd_rx.recv().await {
                Some(RemoteCmd::Resize(c, r)) => {
                    size.store(c, r);
                }
                Some(RemoteCmd::Kill) | None => {
                    zeroize_bytes(&mut buf);
                    return LineOutcome::Cancelled;
                }
                Some(RemoteCmd::Write(bytes)) => {
                    let mut echo_buf: Vec<u8> = Vec::new();
                    for b in bytes {
                        match b {
                            0x03 => {
                                if !echo_buf.is_empty() {
                                    let _ = out.send_bytes(echo_buf).await;
                                }
                                out.send_text("^C\r\n").await;
                                zeroize_bytes(&mut buf);
                                return LineOutcome::Cancelled;
                            }
                            b'\r' => {
                                *skip_next_lf = true;
                                echo_buf.extend_from_slice(b"\r\n");
                                let _ = out.send_bytes(echo_buf).await;
                                let line = String::from_utf8(buf).unwrap_or_else(|e| {
                                    let mut raw = e.into_bytes();
                                    let text = String::from_utf8_lossy(&raw).into_owned();
                                    zeroize_bytes(&mut raw);
                                    text
                                });
                                return LineOutcome::Line(line);
                            }
                            b'\n' => {
                                if buf.is_empty() && *skip_next_lf {
                                    *skip_next_lf = false;
                                    continue;
                                }
                                echo_buf.extend_from_slice(b"\r\n");
                                let _ = out.send_bytes(echo_buf).await;
                                let line = String::from_utf8(buf).unwrap_or_else(|e| {
                                    let mut raw = e.into_bytes();
                                    let text = String::from_utf8_lossy(&raw).into_owned();
                                    zeroize_bytes(&mut raw);
                                    text
                                });
                                return LineOutcome::Line(line);
                            }
                            0x7f | 0x08 => {
                                *skip_next_lf = false;
                                if pop_utf8_char(&mut buf) && echo {
                                    echo_buf.extend_from_slice(b"\x08 \x08");
                                }
                            }
                            b if b < 0x20 => {
                                // 忽略其余控制字符（如方向键 ESC 序列起始字节）。
                            }
                            b => {
                                *skip_next_lf = false;
                                if buf.len() < MAX_LINE_BYTES {
                                    buf.push(b);
                                    if echo {
                                        echo_buf.push(b);
                                    }
                                }
                            }
                        }
                    }
                    if !echo_buf.is_empty() {
                        let _ = out.send_bytes(echo_buf).await;
                    }
                }
            }
        }
    };

    match timeout {
        Some(dur) => tokio::time::timeout(dur, fut)
            .await
            .unwrap_or(LineOutcome::TimedOut),
        None => fut.await,
    }
}

fn known_hosts_path(data_dir: &Path) -> PathBuf {
    data_dir.join("terminal").join("known_hosts.txt")
}

fn sanitize_alias(alias: &str) -> String {
    let cleaned: String = alias
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

enum HostKeyStatus {
    Matched,
    Mismatch { expected: String },
    Unknown,
}

fn lookup_known_host(path: &Path, alias: &str, fp_hex: &str) -> HostKeyStatus {
    let Ok(content) = std::fs::read_to_string(path) else {
        return HostKeyStatus::Unknown;
    };
    let mut first_expected: Option<String> = None;
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((entry_alias, entry_fp)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if entry_alias != alias {
            continue;
        }
        let entry_fp = entry_fp.trim();
        if entry_fp.eq_ignore_ascii_case(fp_hex) {
            return HostKeyStatus::Matched;
        }
        if first_expected.is_none() && !entry_fp.is_empty() {
            first_expected = Some(entry_fp.to_owned());
        }
    }
    match first_expected {
        Some(expected) => HostKeyStatus::Mismatch { expected },
        None => HostKeyStatus::Unknown,
    }
}

fn append_known_host(path: &Path, alias: &str, fp_hex: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目录：{e}"))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("无法打开 known_hosts：{e}"))?;
    writeln!(file, "{alias} {fp_hex}").map_err(|e| format!("无法写入 known_hosts：{e}"))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

struct SshClientHandler {
    alias: String,
    known_hosts: Option<PathBuf>,
    trusted_fp: Option<String>,
    cmd_rx: Arc<AsyncMutex<UnboundedReceiver<RemoteCmd>>>,
    out: OutputSink,
    size: SharedSize,
    exit_note: SharedExitNote,
}

impl Handler for SshClientHandler {
    type Error = russh::Error;

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if !banner.is_empty() {
            let normalized = banner.replace("\r\n", "\n").replace('\n', "\r\n");
            self.out.send_text(&normalized).await;
            if !normalized.ends_with("\r\n") {
                self.out.send_text("\r\n").await;
            }
        }
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        let fp = server_public_key.fingerprint(HashAlg::Sha256);
        let fp_hex = hex_encode(fp.as_bytes());
        let alg = server_public_key.algorithm();

        // 若本会话已确认过同一主机密钥，重协商密钥（rekey）时直接放行；若变化则立即拒绝。
        if let Some(trusted) = &self.trusted_fp {
            if trusted.eq_ignore_ascii_case(&fp_hex) {
                return Ok(true);
            }
            self.out
                .send_text("\r\n\x1b[31m警告：主机密钥已变化，已拒绝连接\x1b[0m\r\n")
                .await;
            self.exit_note
                .set("主机密钥已变化，已拒绝连接".to_owned());
            return Ok(false);
        }

        if let Some(path) = &self.known_hosts {
            match lookup_known_host(path, &self.alias, &fp_hex) {
                HostKeyStatus::Matched => {
                    self.trusted_fp = Some(fp_hex);
                    return Ok(true);
                }
                HostKeyStatus::Mismatch { expected } => {
                    self.out
                        .send_text(&format!(
                            "\r\n\x1b[31m警告：主机密钥已变化，已拒绝连接\x1b[0m\r\n\
                             主机：{}\r\n已记录 SHA-256：{expected}\r\n当前收到 SHA-256：{fp_hex}\r\n",
                            self.alias
                        ))
                        .await;
                    self.exit_note
                        .set("主机密钥已变化，已拒绝连接".to_owned());
                    return Ok(false);
                }
                HostKeyStatus::Unknown => {}
            }
        }

        self.out
            .send_text(&format!(
                "\r\n\x1b[33m无法验证主机 {} 的真实性。\x1b[0m\r\n\
                 密钥类型：{alg}\r\n\
                 SHA-256 指纹：{fp_hex}\r\n\
                 首次连接，输入 yes 信任此主机指纹并回车：",
                self.alias
            ))
            .await;

        let mut guard = self.cmd_rx.lock().await;
        let mut skip_lf = false;
        let outcome = read_line(
            &mut guard,
            &self.out,
            &self.size,
            true,
            Some(HOST_KEY_CONFIRM_TIMEOUT),
            &mut skip_lf,
        )
        .await;
        drop(guard);

        match outcome {
            LineOutcome::Line(answer) if answer.trim() == "yes" => {
                if let Some(path) = &self.known_hosts {
                    if let Err(e) = append_known_host(path, &self.alias, &fp_hex) {
                        self.out
                            .send_text(&format!(
                                "\x1b[33m提示：已信任本次连接，但保存 known_hosts 失败（{e}）\x1b[0m\r\n"
                            ))
                            .await;
                    }
                } else {
                    self.out
                        .send_text(
                            "\x1b[33m提示：缺少数据目录，本次信任不会持久化到 known_hosts\x1b[0m\r\n",
                        )
                        .await;
                }
                self.trusted_fp = Some(fp_hex);
                Ok(true)
            }
            LineOutcome::TimedOut => {
                self.out
                    .send_text("\r\n\x1b[31m确认主机指纹超时（60 秒），已取消连接。\x1b[0m\r\n")
                    .await;
                self.exit_note
                    .set("主机指纹确认超时".to_owned());
                Ok(false)
            }
            LineOutcome::Cancelled | LineOutcome::Line(_) => {
                self.out
                    .send_text("\r\n\x1b[33m未信任主机指纹，已取消连接。\x1b[0m\r\n")
                    .await;
                self.exit_note
                    .set("用户未信任主机密钥".to_owned());
                Ok(false)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ssh_session(
    host: String,
    port: u16,
    user: String,
    alias: String,
    data_dir: Option<PathBuf>,
    size: SharedSize,
    cmd_rx: Arc<AsyncMutex<UnboundedReceiver<RemoteCmd>>>,
    out: OutputSink,
    exit_note: SharedExitNote,
) {
    out.send_text(&format!(
        "\x1b[90m正在通过内置 SSH 连接 {user}@{host}:{port}…\x1b[0m\r\n"
    ))
    .await;

    let stream = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let msg = format!("TCP 连接失败：{e}");
            out.send_text(&format!("\r\n\x1b[31m{msg}\x1b[0m\r\n")).await;
            exit_note.set(msg);
            return;
        }
        Err(_) => {
            let msg = "连接超时（15 秒）".to_owned();
            out.send_text(&format!("\r\n\x1b[31m{msg}\x1b[0m\r\n")).await;
            exit_note.set(msg);
            return;
        }
    };
    let _ = stream.set_nodelay(true);

    let config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(300)),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        nodelay: true,
        ..client::Config::default()
    });
    let handler = SshClientHandler {
        alias: sanitize_alias(&alias),
        known_hosts: data_dir.as_deref().map(known_hosts_path),
        trusted_fp: None,
        cmd_rx: Arc::clone(&cmd_rx),
        out: out.clone(),
        size: size.clone(),
        exit_note: exit_note.clone(),
    };

    let mut handle = match client::connect_stream(config, stream, handler).await {
        Ok(h) => h,
        Err(e) => {
            let msg = format!("SSH 握手失败：{e}");
            out.send_text(&format!("\r\n\x1b[31m{msg}\x1b[0m\r\n")).await;
            exit_note.set_if_empty(msg);
            return;
        }
    };

    let mut rx = cmd_rx.lock().await;
    let mut skip_lf = false;
    let mut authenticated = false;

    for attempt in 1..=MAX_PASSWORD_ATTEMPTS {
        out.send_text("密码（输入不回显）：").await;
        let password = match read_line(&mut rx, &out, &size, false, None, &mut skip_lf).await {
            LineOutcome::Line(p) => p,
            LineOutcome::Cancelled => {
                let _ = handle
                    .disconnect(Disconnect::AuthCancelledByUser, "cancelled", "en")
                    .await;
                exit_note.set("已取消登录".to_owned());
                return;
            }
            LineOutcome::TimedOut => {
                let _ = handle
                    .disconnect(Disconnect::AuthCancelledByUser, "timeout", "en")
                    .await;
                exit_note.set("登录超时".to_owned());
                return;
            }
        };

        let auth_res = handle.authenticate_password(&user, password).await;
        match auth_res {
            Ok(AuthResult::Success) => {
                authenticated = true;
                break;
            }
            Ok(AuthResult::Failure {
                remaining_methods, ..
            }) => {
                if !remaining_methods.is_empty()
                    && !remaining_methods.contains(&MethodKind::Password)
                {
                    let msg = "服务器不支持密码认证（当前内置 SSH 仅支持密码登录）".to_owned();
                    out.send_text(&format!("\x1b[31m{msg}\x1b[0m\r\n")).await;
                    let _ = handle
                        .disconnect(Disconnect::NoMoreAuthMethodsAvailable, "no password", "en")
                        .await;
                    exit_note.set(msg);
                    return;
                }
                if attempt < MAX_PASSWORD_ATTEMPTS {
                    out.send_text("\x1b[31m认证失败，请重试。\x1b[0m\r\n").await;
                }
            }
            Err(e) => {
                let msg = format!("认证错误：{e}");
                out.send_text(&format!("\x1b[31m{msg}\x1b[0m\r\n")).await;
                exit_note.set(msg);
                return;
            }
        }
    }

    if !authenticated {
        let msg = "密码认证失败次数过多，已断开连接".to_owned();
        out.send_text(&format!("\x1b[31m{msg}\x1b[0m\r\n")).await;
        let _ = handle
            .disconnect(Disconnect::ByApplication, "auth failed", "en")
            .await;
        exit_note.set(msg);
        return;
    }

    let mut channel = match handle.channel_open_session().await {
        Ok(ch) => ch,
        Err(e) => {
            let msg = format!("打开 SSH 会话通道失败：{e}");
            out.send_text(&format!("\x1b[31m{msg}\x1b[0m\r\n")).await;
            exit_note.set(msg);
            return;
        }
    };

    let (cols, rows) = size.load();
    if let Err(e) = channel
        .request_pty(
            false,
            "xterm-256color",
            u32::from(cols),
            u32::from(rows),
            0,
            0,
            &[],
        )
        .await
    {
        let msg = format!("申请远端伪终端失败：{e}");
        out.send_text(&format!("\x1b[31m{msg}\x1b[0m\r\n")).await;
        exit_note.set(msg);
        return;
    }

    if let Err(e) = channel.request_shell(false).await {
        let msg = format!("启动远端 shell 失败：{e}");
        out.send_text(&format!("\x1b[31m{msg}\x1b[0m\r\n")).await;
        exit_note.set(msg);
        return;
    }

    let mut last_exit_code: Option<u32> = None;
    let mut disconnected_by_user = false;
    loop {
        tokio::select! {
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                        if !out.send_bytes(data.to_vec()).await {
                            disconnected_by_user = true;
                            break;
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        last_exit_code = Some(exit_status);
                    }
                    Some(ChannelMsg::Eof) => {}
                    Some(ChannelMsg::Close) | None => break,
                    Some(_) => {}
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(RemoteCmd::Write(bytes)) => {
                        if channel.data(&bytes[..]).await.is_err() {
                            break;
                        }
                    }
                    Some(RemoteCmd::Resize(c, r)) => {
                        size.store(c, r);
                        let _ = channel.window_change(u32::from(c), u32::from(r), 0, 0).await;
                    }
                    Some(RemoteCmd::Kill) | None => {
                        disconnected_by_user = true;
                        let _ = channel.eof().await;
                        let _ = handle
                            .disconnect(Disconnect::ByApplication, "closed", "en")
                            .await;
                        break;
                    }
                }
            }
        }
    }

    if disconnected_by_user {
        exit_note.set("已断开".to_owned());
    } else {
        let _ = handle
            .disconnect(Disconnect::ByApplication, "done", "en")
            .await;
        let note = match last_exit_code {
            None | Some(0) => "已正常结束".to_owned(),
            Some(code) => format!("已结束，退出码 {code}"),
        };
        exit_note.set_if_empty(note);
    }
}

impl Session {
    /// 使用内置纯 Rust SSH 客户端连接 `host:port`（仅 Android / iOS）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_embedded_ssh(
        host: String,
        port: u16,
        user: String,
        known_hosts_alias: String,
        data_dir: Option<PathBuf>,
        cols: u16,
        rows: u16,
        waker: Option<Waker>,
    ) -> Result<Self, String> {
        let size = TerminalSize::new(rows, cols).map_err(|e| e.to_string())?;
        let (out_tx, out_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_CHUNKS);
        let (cmd_tx, std_cmd_rx) = mpsc::channel::<RemoteCmd>();
        let exit_note_raw: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let exit_note = SharedExitNote(Arc::clone(&exit_note_raw));
        let waker_done = waker.clone();
        let out = OutputSink { tx: out_tx, waker };
        let shared_size = SharedSize::new(size.cols, size.rows);

        let (acmd_tx, acmd_rx) = unbounded_channel::<RemoteCmd>();
        let cmd_rx = Arc::new(AsyncMutex::new(acmd_rx));

        // 将 `Backend::Remote` 的标准库通道桥接到 Tokio 异步通道，避免阻塞单线程运行时。
        thread::Builder::new()
            .name("rf-terminal-ssh-in".to_owned())
            .spawn(move || {
                loop {
                    match std_cmd_rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(cmd) => {
                            let is_kill = matches!(cmd, RemoteCmd::Kill);
                            if acmd_tx.send(cmd).is_err() || is_kill {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if acmd_tx.is_closed() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| format!("无法启动 SSH 输入桥接线程：{e}"))?;

        thread::Builder::new()
            .name("rf-terminal-ssh".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let msg = format!("无法初始化 SSH 异步运行时：{e}");
                        out.send_blocking(&format!("\r\n\x1b[31m{msg}\x1b[0m\r\n"));
                        exit_note.set(msg);
                        drop(out);
                        if let Some(w) = &waker_done {
                            w();
                        }
                        return;
                    }
                };
                rt.block_on(run_ssh_session(
                    host,
                    port,
                    user,
                    known_hosts_alias,
                    data_dir,
                    shared_size,
                    cmd_rx,
                    out,
                    exit_note,
                ));
                drop(rt);
                if let Some(w) = &waker_done {
                    w();
                }
            })
            .map_err(|e| format!("无法启动内置 SSH 线程：{e}"))?;

        Ok(Self::from_remote(size, cmd_tx, out_rx, exit_note_raw))
    }
}
