//! 内置受控远程命令行（PTY 交互与单次命令执行），运行在 `ChannelKind::Terminal` 上，魔数 `b"RFSH"`。
//!
//! 安全边界（默认关闭、最小权限）：
//! - 仅当被控端显式开启 `Prefs::allow_remote_shell = true` 且连接方为 **同一 Git 账号下的本人设备**
//!   （`same_account == true`）时，`Agent::decide` 才会授予 `Capability::Terminal`；
//! - 交互式 PTY 复用 `portable-pty`（Windows ConPTY / macOS & Linux `openpty`）；
//! - 单次命令执行（`Exec`）直接管道捕获 stdout/stderr（无 ANSI 转义噪音，Windows 强制 UTF-8 输出）；
//! - 断开连接或丢弃 `AgentShellHub` 时立即终止所有仍在运行的子进程。

use rf_link::{ChannelKind, Link};

const MAGIC: &[u8; 4] = b"RFSH";
const OP_OPEN_PTY: u8 = 1;
const OP_EXEC: u8 = 2;
const OP_STDIN: u8 = 3;
const OP_STDOUT: u8 = 4;
const OP_RESIZE: u8 = 5;
const OP_CLOSE: u8 = 6;
const OP_EXIT: u8 = 7;

/// 单帧最大读写块大小（`ChannelKind::Terminal` 上限为 64 KiB，留出帧头余量）。
pub const SHELL_CHUNK_BYTES: usize = 16 * 1024;
/// 单条命令或输入帧的最大字节数。
const MAX_FRAME_BYTES: usize = 60 * 1024;
/// 单条连接最多并发运行的终端/命令会话数。
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "windows",
    target_os = "android"
))]
const MAX_CONCURRENT_SHELLS: usize = 8;

/// `RFSH` 协议消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellMsg {
    /// 打开交互式 PTY 会话（`shell` 为空时使用系统默认 Shell）。
    OpenPty {
        id: u32,
        cols: u16,
        rows: u16,
        shell: String,
    },
    /// 执行一条非交互式命令，流式回传 stdout/stderr，结束后回传 `Exit`。
    Exec { id: u32, command: String },
    /// 控制端写入标准输入字节。
    Stdin { id: u32, data: Vec<u8> },
    /// 被控端回传标准输出/标准错误字节。
    Stdout { id: u32, data: Vec<u8> },
    /// 调整交互式 PTY 窗口大小。
    Resize { id: u32, cols: u16, rows: u16 },
    /// 主动关闭会话并终止子进程。
    Close { id: u32 },
    /// 会话已退出。
    Exit { id: u32, code: i32, error: String },
}

/// 判断帧载荷是否属于 `RFSH` 内置命令行协议。
pub fn is_shell_message(payload: &[u8]) -> bool {
    payload.starts_with(MAGIC)
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&b[..usize::from(len)]);
}

fn read_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let lb = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    let len = usize::from(u16::from_be_bytes([lb[0], lb[1]]));
    let raw = buf.get(*pos..*pos + len)?;
    *pos += len;
    std::str::from_utf8(raw).ok()
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let b = buf.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    let b = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

/// 编码一条 `RFSH` 消息。
pub fn encode_shell(msg: &ShellMsg) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(MAGIC);
    match msg {
        ShellMsg::OpenPty {
            id,
            cols,
            rows,
            shell,
        } => {
            out.push(OP_OPEN_PTY);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&cols.to_be_bytes());
            out.extend_from_slice(&rows.to_be_bytes());
            push_str(&mut out, shell);
        }
        ShellMsg::Exec { id, command } => {
            out.push(OP_EXEC);
            out.extend_from_slice(&id.to_be_bytes());
            push_str(&mut out, command);
        }
        ShellMsg::Stdin { id, data } => {
            out.push(OP_STDIN);
            out.extend_from_slice(&id.to_be_bytes());
            let take = data.len().min(SHELL_CHUNK_BYTES);
            out.extend_from_slice(&data[..take]);
        }
        ShellMsg::Stdout { id, data } => {
            out.push(OP_STDOUT);
            out.extend_from_slice(&id.to_be_bytes());
            let take = data.len().min(SHELL_CHUNK_BYTES);
            out.extend_from_slice(&data[..take]);
        }
        ShellMsg::Resize { id, cols, rows } => {
            out.push(OP_RESIZE);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&cols.to_be_bytes());
            out.extend_from_slice(&rows.to_be_bytes());
        }
        ShellMsg::Close { id } => {
            out.push(OP_CLOSE);
            out.extend_from_slice(&id.to_be_bytes());
        }
        ShellMsg::Exit { id, code, error } => {
            out.push(OP_EXIT);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&code.to_be_bytes());
            push_str(&mut out, error);
        }
    }
    out
}

/// 解码一条 `RFSH` 消息。
pub fn decode_shell(payload: &[u8]) -> Option<ShellMsg> {
    if payload.len() > MAX_FRAME_BYTES {
        return None;
    }
    let rest = payload.strip_prefix(MAGIC.as_slice())?;
    let (&op, body) = rest.split_first()?;
    let mut pos = 0;
    let id = read_u32(body, &mut pos)?;
    match op {
        OP_OPEN_PTY => {
            let cols = read_u16(body, &mut pos)?.max(1);
            let rows = read_u16(body, &mut pos)?.max(1);
            let shell = read_str(body, &mut pos)?.to_owned();
            Some(ShellMsg::OpenPty {
                id,
                cols,
                rows,
                shell,
            })
        }
        OP_EXEC => {
            let command = read_str(body, &mut pos)?.to_owned();
            Some(ShellMsg::Exec { id, command })
        }
        OP_STDIN => Some(ShellMsg::Stdin {
            id,
            data: body.get(pos..)?.to_vec(),
        }),
        OP_STDOUT => Some(ShellMsg::Stdout {
            id,
            data: body.get(pos..)?.to_vec(),
        }),
        OP_RESIZE => {
            let cols = read_u16(body, &mut pos)?.max(1);
            let rows = read_u16(body, &mut pos)?.max(1);
            Some(ShellMsg::Resize { id, cols, rows })
        }
        OP_CLOSE => Some(ShellMsg::Close { id }),
        OP_EXIT => {
            let cb = body.get(pos..pos + 4)?;
            pos += 4;
            let code = i32::from_be_bytes([cb[0], cb[1], cb[2], cb[3]]);
            let error = read_str(body, &mut pos)?.to_owned();
            Some(ShellMsg::Exit { id, code, error })
        }
        _ => None,
    }
}

fn send_exit(link: &Link, id: u32, code: i32, error: impl Into<String>) {
    let _ = link.send(
        ChannelKind::Terminal,
        encode_shell(&ShellMsg::Exit {
            id,
            code,
            error: error.into(),
        }),
    );
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod host {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread;

    use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use rf_link::{ChannelKind, Link};

    use super::{MAX_CONCURRENT_SHELLS, SHELL_CHUNK_BYTES, ShellMsg, encode_shell, send_exit};

    enum ActiveShell {
        Pty {
            master: std::sync::Weak<Mutex<Box<dyn MasterPty + Send>>>,
            writer: Box<dyn Write + Send>,
            killer: Box<dyn ChildKiller + Send + Sync>,
            done: Arc<AtomicBool>,
        },
        Exec {
            child: Arc<Mutex<Child>>,
            done: Arc<AtomicBool>,
        },
    }

    impl ActiveShell {
        fn is_done(&self) -> bool {
            match self {
                Self::Pty { done, .. } | Self::Exec { done, .. } => done.load(Ordering::Acquire),
            }
        }

        fn terminate(&mut self) {
            match self {
                Self::Pty { killer, .. } => {
                    let _ = killer.kill();
                }
                Self::Exec { child, .. } => {
                    if let Ok(mut g) = child.lock() {
                        let _ = g.kill();
                    }
                }
            }
        }
    }

    /// 被控端内置命令行会话管理器（连接断开时自动终止所有子进程）。
    pub(crate) struct AgentShellHub {
        link: Arc<Link>,
        sessions: BTreeMap<u32, ActiveShell>,
    }

    impl std::fmt::Debug for AgentShellHub {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("AgentShellHub")
                .field("active", &self.sessions.len())
                .finish()
        }
    }

    impl AgentShellHub {
        pub(crate) fn new(link: Arc<Link>) -> Self {
            Self {
                link,
                sessions: BTreeMap::new(),
            }
        }

        pub(crate) fn on_message(&mut self, msg: ShellMsg) {
            self.sessions.retain(|_, s| !s.is_done());
            match msg {
                ShellMsg::OpenPty {
                    id,
                    cols,
                    rows,
                    shell,
                } => self.open_pty(id, cols, rows, &shell),
                ShellMsg::Exec { id, command } => self.exec_once(id, &command),
                ShellMsg::Stdin { id, data } => {
                    if let Some(ActiveShell::Pty { writer, .. }) = self.sessions.get_mut(&id) {
                        let _ = writer.write_all(&data);
                        let _ = writer.flush();
                    }
                }
                ShellMsg::Resize { id, cols, rows } => {
                    if let Some(ActiveShell::Pty { master, .. }) = self.sessions.get(&id)
                        && let Some(handle) = master.upgrade()
                    {
                        let master = handle.lock().unwrap_or_else(PoisonError::into_inner);
                        let _ = master.resize(PtySize {
                            rows: rows.max(1),
                            cols: cols.max(1),
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                }
                ShellMsg::Close { id } => {
                    if let Some(mut s) = self.sessions.remove(&id) {
                        s.terminate();
                    }
                }
                ShellMsg::Stdout { .. } | ShellMsg::Exit { .. } => {}
            }
        }

        fn open_pty(&mut self, id: u32, cols: u16, rows: u16, shell_override: &str) {
            if self.sessions.len() >= MAX_CONCURRENT_SHELLS && !self.sessions.contains_key(&id) {
                send_exit(&self.link, id, -1, "并发命令行会话数已达上限");
                return;
            }
            if let Some(mut old) = self.sessions.remove(&id) {
                old.terminate();
            }
            let pair = match native_pty_system().openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            }) {
                Ok(p) => p,
                Err(e) => {
                    send_exit(&self.link, id, -1, format!("无法创建伪终端：{e}"));
                    return;
                }
            };
            let mut cmd = default_pty_command(shell_override);
            if let Some(home) = crate::file_browser::user_home_dir() {
                cmd.cwd(home);
            }
            cmd.env("TERM", "xterm-256color");
            let mut child = match pair.slave.spawn_command(cmd) {
                Ok(c) => c,
                Err(e) => {
                    send_exit(&self.link, id, -1, format!("无法启动 Shell：{e}"));
                    return;
                }
            };
            drop(pair.slave);
            let mut killer = child.clone_killer();
            let mut reader = match pair.master.try_clone_reader() {
                Ok(r) => r,
                Err(e) => {
                    let _ = child.kill();
                    send_exit(&self.link, id, -1, format!("无法读取伪终端输出：{e}"));
                    return;
                }
            };
            let writer = match pair.master.take_writer() {
                Ok(w) => w,
                Err(e) => {
                    let _ = child.kill();
                    send_exit(&self.link, id, -1, format!("无法打开伪终端输入：{e}"));
                    return;
                }
            };
            // ConPTY 的输出管道要等伪控制台释放才会 EOF。并行排空输出和等待子进程，
            // 由等待线程持有 master，退出时先关闭它，再等最后一段输出发送完毕。
            let output_link = self.link.clone();
            let Ok(output) = thread::Builder::new()
                .name(format!("rf-pty-read-{id}"))
                .spawn(move || pipe_stream(&mut reader, &output_link, id))
            else {
                let _ = child.kill();
                send_exit(&self.link, id, -1, "无法启动伪终端读取线程");
                return;
            };
            let master = Arc::new(Mutex::new(pair.master));
            let resize_handle = Arc::downgrade(&master);
            let done = Arc::new(AtomicBool::new(false));
            let done_bg = done.clone();
            let link_bg = self.link.clone();
            if thread::Builder::new()
                .name(format!("rf-pty-wait-{id}"))
                .spawn(move || {
                    let code = child.wait().map(|s| s.exit_code() as i32).unwrap_or(-1);
                    drop(master);
                    let _ = output.join();
                    send_exit(&link_bg, id, code, "");
                    done_bg.store(true, Ordering::Release);
                })
                .is_err()
            {
                let _ = killer.kill();
                send_exit(&self.link, id, -1, "无法启动伪终端等待线程");
                return;
            }
            self.sessions.insert(
                id,
                ActiveShell::Pty {
                    master: resize_handle,
                    writer,
                    killer,
                    done,
                },
            );
        }

        fn exec_once(&mut self, id: u32, command: &str) {
            if self.sessions.len() >= MAX_CONCURRENT_SHELLS && !self.sessions.contains_key(&id) {
                send_exit(&self.link, id, -1, "并发命令行会话数已达上限");
                return;
            }
            if let Some(mut old) = self.sessions.remove(&id) {
                old.terminate();
            }
            let mut cmd = build_exec_command(command);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(home) = crate::file_browser::user_home_dir() {
                cmd.current_dir(home);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    send_exit(&self.link, id, -1, format!("无法执行命令：{e}"));
                    return;
                }
            };
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let child_arc = Arc::new(Mutex::new(child));
            let done = Arc::new(AtomicBool::new(false));
            let done_bg = done.clone();
            let link_bg = self.link.clone();
            let child_bg = child_arc.clone();
            let _ = thread::Builder::new()
                .name(format!("rf-exec-{id}"))
                .spawn(move || {
                    let link_err = link_bg.clone();
                    let err_handle = stderr.map(|mut r| {
                        thread::spawn(move || pipe_stream(&mut r, &link_err, id))
                    });
                    if let Some(mut r) = stdout {
                        pipe_stream(&mut r, &link_bg, id);
                    }
                    if let Some(h) = err_handle {
                        let _ = h.join();
                    }
                    let code = child_bg
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .wait()
                        .ok()
                        .and_then(|s| s.code())
                        .unwrap_or(-1);
                    done_bg.store(true, Ordering::Release);
                    send_exit(&link_bg, id, code, "");
                });
            self.sessions.insert(
                id,
                ActiveShell::Exec {
                    child: child_arc,
                    done,
                },
            );
        }
    }

    impl Drop for AgentShellHub {
        fn drop(&mut self) {
            for (_, mut s) in std::mem::take(&mut self.sessions) {
                s.terminate();
            }
        }
    }

    fn pipe_stream(reader: &mut dyn Read, link: &Link, id: u32) {
        let mut buf = vec![0u8; SHELL_CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if link
                        .send(
                            ChannelKind::Terminal,
                            encode_shell(&ShellMsg::Stdout {
                                id,
                                data: buf[..n].to_vec(),
                            }),
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }

    fn default_pty_command(override_shell: &str) -> CommandBuilder {
        let trimmed = override_shell.trim();
        if !trimmed.is_empty() {
            return CommandBuilder::new(trimmed);
        }
        #[cfg(target_os = "windows")]
        {
            let mut cmd = CommandBuilder::new("powershell.exe");
            cmd.arg("-NoLogo");
            cmd
        }
        #[cfg(not(target_os = "windows"))]
        {
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "/bin/sh".to_owned());
            CommandBuilder::new(shell)
        }
    }

    fn build_exec_command(script: &str) -> Command {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = Command::new("powershell.exe");
            let wrapped = format!(
                "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
                 $OutputEncoding = [Console]::OutputEncoding; {script}"
            );
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped])
                .creation_flags(CREATE_NO_WINDOW);
            cmd
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            cmd
        }
    }
}

#[cfg(target_os = "android")]
mod host {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread;

    use rf_link::{ChannelKind, Link};

    use super::{MAX_CONCURRENT_SHELLS, SHELL_CHUNK_BYTES, ShellMsg, encode_shell, send_exit};

    struct ActiveAndroidShell {
        child: Arc<Mutex<Child>>,
        stdin: Option<ChildStdin>,
        done: Arc<AtomicBool>,
    }

    impl ActiveAndroidShell {
        fn is_done(&self) -> bool {
            self.done.load(Ordering::Acquire)
        }

        fn terminate(&mut self) {
            self.stdin = None;
            if let Ok(mut g) = self.child.lock() {
                let _ = g.kill();
            }
        }
    }

    /// Android / Meta Quest 被控端受控命令行（复用系统 `/system/bin/sh`，支持交互管道与单次 `ctl exec`）。
    pub(crate) struct AgentShellHub {
        link: Arc<Link>,
        sessions: BTreeMap<u32, ActiveAndroidShell>,
    }

    impl std::fmt::Debug for AgentShellHub {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("AgentShellHub")
                .field("active", &self.sessions.len())
                .finish()
        }
    }

    impl AgentShellHub {
        pub(crate) fn new(link: Arc<Link>) -> Self {
            Self {
                link,
                sessions: BTreeMap::new(),
            }
        }

        pub(crate) fn on_message(&mut self, msg: ShellMsg) {
            self.sessions.retain(|_, s| !s.is_done());
            match msg {
                ShellMsg::OpenPty { id, shell, .. } => self.open_shell(id, &shell),
                ShellMsg::Exec { id, command } => self.exec_once(id, &command),
                ShellMsg::Stdin { id, data } => {
                    if let Some(s) = self.sessions.get_mut(&id)
                        && let Some(stdin) = s.stdin.as_mut()
                    {
                        let _ = stdin.write_all(&data);
                        let _ = stdin.flush();
                    }
                }
                ShellMsg::Close { id } => {
                    if let Some(mut s) = self.sessions.remove(&id) {
                        s.terminate();
                    }
                }
                ShellMsg::Resize { .. } | ShellMsg::Stdout { .. } | ShellMsg::Exit { .. } => {}
            }
        }

        fn spawn_shell_cmd(shell_override: &str) -> Command {
            let trimmed = shell_override.trim();
            let bin = if !trimmed.is_empty() {
                trimmed
            } else {
                "/system/bin/sh"
            };
            let mut cmd = Command::new(bin);
            let cwd = crate::file_browser::default_browse_dir();
            if cwd.is_dir() {
                cmd.current_dir(cwd);
            }
            cmd.env("TERM", "xterm-256color");
            cmd
        }

        fn open_shell(&mut self, id: u32, shell_override: &str) {
            if self.sessions.len() >= MAX_CONCURRENT_SHELLS && !self.sessions.contains_key(&id) {
                send_exit(&self.link, id, -1, "并发命令行会话数已达上限");
                return;
            }
            if let Some(mut old) = self.sessions.remove(&id) {
                old.terminate();
            }
            let mut cmd = Self::spawn_shell_cmd(shell_override);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    send_exit(&self.link, id, -1, format!("无法启动 Android Shell：{e}"));
                    return;
                }
            };
            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let child_arc = Arc::new(Mutex::new(child));
            let done = Arc::new(AtomicBool::new(false));
            self.spawn_readers(id, child_arc.clone(), stdout, stderr, done.clone());
            self.sessions.insert(
                id,
                ActiveAndroidShell {
                    child: child_arc,
                    stdin,
                    done,
                },
            );
        }

        fn exec_once(&mut self, id: u32, command: &str) {
            if self.sessions.len() >= MAX_CONCURRENT_SHELLS && !self.sessions.contains_key(&id) {
                send_exit(&self.link, id, -1, "并发命令数已达上限");
                return;
            }
            if let Some(mut old) = self.sessions.remove(&id) {
                old.terminate();
            }
            let mut cmd = Self::spawn_shell_cmd("");
            cmd.args(["-c", command])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    send_exit(&self.link, id, -1, format!("无法执行 Android 命令：{e}"));
                    return;
                }
            };
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let child_arc = Arc::new(Mutex::new(child));
            let done = Arc::new(AtomicBool::new(false));
            self.spawn_readers(id, child_arc.clone(), stdout, stderr, done.clone());
            self.sessions.insert(
                id,
                ActiveAndroidShell {
                    child: child_arc,
                    stdin: None,
                    done,
                },
            );
        }

        fn spawn_readers(
            &self,
            id: u32,
            child_arc: Arc<Mutex<Child>>,
            stdout: Option<std::process::ChildStdout>,
            stderr: Option<std::process::ChildStderr>,
            done: Arc<AtomicBool>,
        ) {
            let link_out = self.link.clone();
            let link_err = self.link.clone();
            let link_wait = self.link.clone();
            let err_thread = stderr.map(|mut err| {
                thread::Builder::new()
                    .name(format!("rf-and-sh-err-{id}"))
                    .spawn(move || pump_reader(&link_err, id, &mut err))
                    .ok()
            });
            let _ = thread::Builder::new()
                .name(format!("rf-and-sh-out-{id}"))
                .spawn(move || {
                    if let Some(mut out) = stdout {
                        pump_reader(&link_out, id, &mut out);
                    }
                    if let Some(Some(t)) = err_thread {
                        let _ = t.join();
                    }
                    let code = child_arc
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .wait()
                        .ok()
                        .and_then(|s| s.code())
                        .unwrap_or(0);
                    done.store(true, Ordering::Release);
                    send_exit(&link_wait, id, code, "");
                });
        }
    }

    impl Drop for AgentShellHub {
        fn drop(&mut self) {
            for (_, mut s) in std::mem::take(&mut self.sessions) {
                s.terminate();
            }
        }
    }

    fn pump_reader<R: Read>(link: &Link, id: u32, reader: &mut R) {
        let mut buf = [0u8; SHELL_CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if link
                        .send(
                            ChannelKind::Terminal,
                            encode_shell(&ShellMsg::Stdout {
                                id,
                                data: buf[..n].to_vec(),
                            }),
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "windows",
    target_os = "android"
)))]
mod host {
    use std::sync::Arc;

    use rf_link::Link;

    use super::{ShellMsg, send_exit};

    #[derive(Debug)]
    pub(crate) struct AgentShellHub {
        link: Arc<Link>,
    }

    impl AgentShellHub {
        pub(crate) fn new(link: Arc<Link>) -> Self {
            Self { link }
        }

        pub(crate) fn on_message(&mut self, msg: ShellMsg) {
            match msg {
                ShellMsg::OpenPty { id, .. } | ShellMsg::Exec { id, .. } => {
                    send_exit(&self.link, id, -1, "当前移动平台不支持远程命令行");
                }
                _ => {}
            }
        }
    }
}

pub(crate) use host::AgentShellHub;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_codec_roundtrips() {
        let cases = [
            ShellMsg::OpenPty {
                id: 1,
                cols: 120,
                rows: 40,
                shell: String::new(),
            },
            ShellMsg::Exec {
                id: 2,
                command: "echo hi".into(),
            },
            ShellMsg::Stdin {
                id: 1,
                data: b"ls\n".to_vec(),
            },
            ShellMsg::Stdout {
                id: 2,
                data: b"hi\n".to_vec(),
            },
            ShellMsg::Resize {
                id: 1,
                cols: 100,
                rows: 30,
            },
            ShellMsg::Close { id: 1 },
            ShellMsg::Exit {
                id: 2,
                code: 0,
                error: String::new(),
            },
        ];
        for m in cases {
            let raw = encode_shell(&m);
            assert!(is_shell_message(&raw));
            assert_eq!(decode_shell(&raw), Some(m));
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    fn run_shell_test(open: ShellMsg, input: Option<&[u8]>, expected: i32) -> Vec<u8> {
        use std::sync::Arc;
        use std::time::Duration;
        use rf_link::{Identity, LinkEvent, Listener, connect};

        let sid = Identity::generate().unwrap();
        let cid = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &sid).unwrap();
        let addr = listener.local_addr().unwrap();
        let exp = sid.fingerprint();
        let h = std::thread::spawn(move || listener.accept(None).unwrap());
        let client = connect(&addr.to_string(), &cid, Some(exp), None).unwrap();
        let server = Arc::new(h.join().unwrap());

        let mut hub = AgentShellHub::new(server);
        hub.on_message(open);
        let mut pending = input;
        if !cfg!(windows) && let Some(data) = pending.take() {
            hub.on_message(ShellMsg::Stdin { id: 7, data: data.to_vec() });
        }
        let mut out = Vec::new();
        let mut exit = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && exit.is_none() {
            if let Some(LinkEvent::Frame {
                kind: ChannelKind::Terminal,
                payload,
            }) = client.recv_timeout(Duration::from_millis(50))
            {
                match decode_shell(&payload) {
                    Some(ShellMsg::Stdout { id: 7, data }) => {
                        out.extend_from_slice(&data);
                        if out.windows(4).any(|w| w == b"\x1b[6n")
                            && let Some(command) = pending.take()
                        {
                            // ConPTY 启动时先查询终端光标位置。
                            hub.on_message(ShellMsg::Stdin {
                                id: 7,
                                data: [b"\x1b[1;1R".as_slice(), command].concat(),
                            });
                        }
                    }
                    Some(ShellMsg::Exit { id: 7, code, .. }) => exit = Some(code),
                    _ => {}
                }
            }
        }
        assert_eq!(exit, Some(expected), "pty output: {:?}", String::from_utf8_lossy(&out));
        out
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[test]
    fn exec_once_streams_output_and_exit_code() {
        let out = run_shell_test(
            ShellMsg::Exec { id: 7, command: "echo rf-shell-ok; exit 13".into() },
            None,
            13,
        );
        assert!(String::from_utf8_lossy(&out).contains("rf-shell-ok"));
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[test]
    fn pty_exit_flushes_output_without_waiting_for_controller_close() {
        let (shell, command) = if cfg!(windows) {
            ("cmd.exe", "set /a 814*37 & exit 7\r")
        } else {
            ("/bin/sh", "echo $((814*37)); exit 7\n")
        };
        let out = run_shell_test(
            ShellMsg::OpenPty { id: 7, cols: 90, rows: 30, shell: shell.into() },
            Some(command.as_bytes()),
            7,
        );
        assert!(String::from_utf8_lossy(&out).contains("30118"));
    }
}
