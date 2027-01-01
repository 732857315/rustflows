//! 终端会话：桌面端本地伪终端（OpenSSH）、跨平台 `RFSH` 内置远程 PTY 与移动端内置 SSH。
//!
//! - 桌面端进程以参数数组启动（`rf_ssh::OpenSshCommand`），不经过 shell，不传密码或私钥内容；
//! - ssh 拿到真正的控制终端，因此密码提示、主机指纹确认都在终端里正常进行；
//! - 读取线程经有界通道把输出交给插件：通道满时读取阻塞，背压传回远端，不会无界增长；
//! - 会话结束或被丢弃时结束子进程或关闭远程会话。

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use rf_core::{ControllerOutput, ControllerSession};
use rf_link::{ChannelKind, Link, LinkEvent};
use rf_plugin::Waker;
use rf_proto::msg::CloseReason;
use rf_proto::{Capability, CapabilitySet};
use rf_session::{
    Connecting, RemoteSettingsMsg, RemoteSettingsPatch, SHELL_CHUNK_BYTES, ShellMsg, close_text,
    controller_config_for, decode_remote_settings, decode_shell, encode_remote_settings_update,
    encode_shell, is_remote_settings_message, is_shell_message, wire,
};
use rf_terminal::{Terminal, TerminalSize};

/// 读取通道中最多积压的数据块数（每块不超过 [`READ_CHUNK`] 字节）。
pub(crate) const CHANNEL_CHUNKS: usize = 64;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const READ_CHUNK: usize = 16 * 1024;

/// 会话状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    Exited(String),
}

pub(crate) enum RemoteCmd {
    Write(Vec<u8>),
    Resize(u16, u16),
    Kill,
}

enum Backend {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    Local {
        master: Box<dyn MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        child: Box<dyn Child + Send + Sync>,
    },
    Remote {
        cmd_tx: Sender<RemoteCmd>,
        exit_note: Arc<Mutex<Option<String>>>,
    },
}

pub(crate) struct Session {
    backend: Backend,
    output: Receiver<Vec<u8>>,
    /// 跨帧 ANSI 终端查询缓冲（用于及时应答 Windows ConPTY 等发送的 `ESC[6n` 等 DSR/DA 查询）。
    query_tail: Vec<u8>,
    // 仅在输出、窗口尺寸或历史偏移变化时重建。视图比较和复制屏幕共用同一快照。
    snapshot: std::sync::OnceLock<Arc<rf_plugin::TerminalView>>,
    pub(crate) term: Terminal,
    pub(crate) state: State,
    /// 向上回看的历史行数（0 表示紧跟实时底部）。
    pub(crate) scroll_offset: usize,
    /// 远端权限被拒后由 `auto_enable` 远端开启成功，提示上层自动重连一次。
    pub(crate) pending_reconnect: bool,
    auto_reconnect_flag: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl Session {
    pub(crate) fn snapshot(&self) -> Arc<rf_plugin::TerminalView> {
        self.snapshot
            .get_or_init(|| {
                Arc::new(super::screen::snapshot_scrolled(
                    &self.term,
                    self.scroll_offset,
                ))
            })
            .clone()
    }

    #[cfg(any(test, target_os = "android", target_os = "ios"))]
    pub(crate) fn from_remote(
        size: TerminalSize,
        cmd_tx: Sender<RemoteCmd>,
        output: Receiver<Vec<u8>>,
        exit_note: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            backend: Backend::Remote { cmd_tx, exit_note },
            output,
            query_tail: Vec::new(),
            snapshot: Default::default(),
            term: Terminal::new(size),
            state: State::Running,
            scroll_offset: 0,
            pending_reconnect: false,
            auto_reconnect_flag: None,
        }
    }

    /// 在新的伪终端中启动 `program args...`。
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub(crate) fn spawn(
        program: &str,
        args: &[String],
        cols: u16,
        rows: u16,
        waker: Option<Waker>,
    ) -> Result<Self, String> {
        let size = TerminalSize::new(rows, cols).map_err(|e| e.to_string())?;
        let pair = native_pty_system()
            .openpty(pty_size(size.cols, size.rows))
            .map_err(|e| format!("无法创建伪终端：{e}"))?;
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.env("TERM", "xterm-256color");
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("无法启动 {program}：{e}"))?;
        drop(pair.slave);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("无法读取伪终端：{e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("无法写入伪终端：{e}"))?;

        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_CHUNKS);
        thread::Builder::new()
            .name("rf-terminal-pty".to_owned())
            .spawn(move || {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                            if let Some(w) = &waker {
                                w();
                            }
                        }
                    }
                }
                drop(tx);
                if let Some(w) = &waker {
                    w();
                }
            })
            .map_err(|e| format!("无法启动读取线程：{e}"))?;

        Ok(Self {
            backend: Backend::Local {
                master: pair.master,
                writer,
                child,
            },
            output: rx,
            query_tail: Vec::new(),
            snapshot: Default::default(),
            term: Terminal::new(size),
            state: State::Running,
            scroll_offset: 0,
            pending_reconnect: false,
            auto_reconnect_flag: None,
        })
    }

    /// 经 RustFlows `RFSH` 内置受控命令行协议在远端打开交互式 PTY（无需 SSH 服务端）。
    /// 当 `auto_enable == true` 且远端未授予 `Terminal` 时，尝试经 `RFRS` 开启 `allow_remote_shell` 并请求重连。
    pub(crate) fn spawn_rf_shell(
        connecting: Connecting,
        cols: u16,
        rows: u16,
        auto_enable: bool,
        waker: Option<Waker>,
    ) -> Result<Self, String> {
        let size = TerminalSize::new(rows, cols).map_err(|e| e.to_string())?;
        let (out_tx, out_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_CHUNKS);
        let (cmd_tx, cmd_rx) = mpsc::channel::<RemoteCmd>();
        let exit_note: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let exit_note_bg = Arc::clone(&exit_note);
        let reconnect_flag = Arc::new(AtomicBool::new(false));
        let reconnect_flag_bg = Arc::clone(&reconnect_flag);
        let wake = move || {
            if let Some(w) = &waker {
                w();
            }
        };
        let send_banner = |tx: &mpsc::SyncSender<Vec<u8>>, msg: &str| {
            let _ = tx.send(msg.as_bytes().to_vec());
        };
        send_banner(
            &out_tx,
            "\x1b[90m正在建立加密连接并请求远端内置 PTY…\x1b[0m\r\n",
        );

        thread::Builder::new()
            .name("rf-terminal-rfsh".to_owned())
            .spawn(move || {
                let finish = |note: String| {
                    if let Ok(mut g) = exit_note_bg.lock() {
                        *g = Some(note);
                    }
                };
                let link = match connecting.rx.recv_timeout(Duration::from_secs(15)) {
                    Ok(Ok(l)) => Arc::new(l),
                    Ok(Err(e)) => {
                        let msg = format!("连接失败：{e}");
                        send_banner(&out_tx, &format!("\r\n\x1b[31m{msg}\x1b[0m\r\n"));
                        finish(msg);
                        wake();
                        return;
                    }
                    Err(_) => {
                        let msg = "连接超时（15 秒）".to_owned();
                        send_banner(&out_tx, &format!("\r\n\x1b[31m{msg}\x1b[0m\r\n"));
                        finish(msg);
                        wake();
                        return;
                    }
                };

                let start = Instant::now();
                let now_ms = || start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                let mut ctl = ControllerSession::new(
                    controller_config_for(
                        link.path_kind(),
                        CapabilitySet::EMPTY
                            .with(Capability::View)
                            .with(Capability::Terminal)
                            .with(Capability::Input),
                    ),
                    0,
                );
                let shell_id = 1u32;
                let mut opened = false;
                let mut cur_cols = size.cols;
                let mut cur_rows = size.rows;

                let pump = |ctl: &mut ControllerSession, link: &Link| {
                    while let Some(out) = ctl.poll_output() {
                        match out {
                            ControllerOutput::SendControl(m) => wire::send_control(link, &m),
                            ControllerOutput::SendInput(m) => wire::send_input(link, &m),
                            ControllerOutput::AwaitingConsent => {
                                send_banner(
                                    &out_tx,
                                    "\x1b[90m等待远端确认连接…\x1b[0m\r\n",
                                );
                                wake();
                            }
                            _ => {}
                        }
                    }
                };
                pump(&mut ctl, &link);

                loop {
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            RemoteCmd::Write(bytes) => {
                                if opened {
                                    for chunk in bytes.chunks(SHELL_CHUNK_BYTES) {
                                        let _ = link.send(
                                            ChannelKind::Terminal,
                                            encode_shell(&ShellMsg::Stdin {
                                                id: shell_id,
                                                data: chunk.to_vec(),
                                            }),
                                        );
                                    }
                                }
                            }
                            RemoteCmd::Resize(c, r) => {
                                cur_cols = c;
                                cur_rows = r;
                                if opened {
                                    let _ = link.send(
                                        ChannelKind::Terminal,
                                        encode_shell(&ShellMsg::Resize {
                                            id: shell_id,
                                            cols: c,
                                            rows: r,
                                        }),
                                    );
                                }
                            }
                            RemoteCmd::Kill => {
                                if opened {
                                    let _ = link.send(
                                        ChannelKind::Terminal,
                                        encode_shell(&ShellMsg::Close { id: shell_id }),
                                    );
                                }
                                ctl.close(CloseReason::LocalDisconnect);
                                pump(&mut ctl, &link);
                                link.close();
                                finish("已断开".to_owned());
                                wake();
                                return;
                            }
                        }
                    }

                    let now = now_ms();
                    if let Some(due) = ctl.poll_timeout()
                        && now >= due
                    {
                        ctl.handle_timeout(now);
                        pump(&mut ctl, &link);
                    }
                    if ctl.is_closed() {
                        let msg = ctl
                            .close_reason()
                            .map(close_text)
                            .unwrap_or_else(|| "会话已关闭".to_owned());
                        finish(msg);
                        wake();
                        return;
                    }

                    if let Some(ev) = link.recv_timeout(Duration::from_millis(20)) {
                        match ev {
                            LinkEvent::Frame {
                                kind: ChannelKind::Control,
                                payload,
                            } => {
                                if let Some(msg) = wire::decode_control(&payload) {
                                    ctl.handle_control(now_ms(), msg);
                                    pump(&mut ctl, &link);
                                }
                                if !opened && ctl.is_active() {
                                    if ctl.granted().contains(Capability::View) {
                                        let _ = link.send(
                                            ChannelKind::Data,
                                            rf_session::video::encode_pause(true),
                                        );
                                    }
                                    if !ctl.granted().contains(Capability::Terminal) {
                                        if auto_enable {
                                            send_banner(
                                                &out_tx,
                                                "\r\n\x1b[36m正在经远程设置开启远端「允许同账号远程命令行（PTY）」…\x1b[0m\r\n",
                                            );
                                            wake();
                                            let patch = RemoteSettingsPatch {
                                                allow_remote_shell: Some(true),
                                                ..RemoteSettingsPatch::default()
                                            };
                                            let _ = link.send(
                                                ChannelKind::Data,
                                                encode_remote_settings_update(&patch),
                                            );
                                            let wait_end = Instant::now() + Duration::from_secs(4);
                                            let mut enabled_ok = None;
                                            while Instant::now() < wait_end {
                                                if let Some(LinkEvent::Frame {
                                                    kind: ChannelKind::Data,
                                                    payload,
                                                }) = link.recv_timeout(Duration::from_millis(50))
                                                    && is_remote_settings_message(&payload)
                                                    && let Some(RemoteSettingsMsg::UpdateResp {
                                                        ok,
                                                        message,
                                                        ..
                                                    }) = decode_remote_settings(&payload)
                                                {
                                                    enabled_ok = Some((ok, message));
                                                    break;
                                                }
                                            }
                                            let note = match enabled_ok {
                                                Some((true, _)) => {
                                                    send_banner(
                                                        &out_tx,
                                                        "\x1b[32m已远程开启，正在自动重连…\x1b[0m\r\n",
                                                    );
                                                    reconnect_flag_bg.store(true, Ordering::Release);
                                                    "正在自动重连…".to_owned()
                                                }
                                                Some((false, m)) => {
                                                    let msg = format!("远程开启失败：{m}");
                                                    send_banner(
                                                        &out_tx,
                                                        &format!("\x1b[31m{msg}\x1b[0m\r\n"),
                                                    );
                                                    msg
                                                }
                                                None => {
                                                    let msg = "远程开启超时（请确认远端已升级至 v0.5.0+ 并开启「允许同账号设备远程修改设置」）".to_owned();
                                                    send_banner(
                                                        &out_tx,
                                                        &format!("\x1b[31m{msg}\x1b[0m\r\n"),
                                                    );
                                                    msg
                                                }
                                            };
                                            ctl.close(CloseReason::LocalDisconnect);
                                            pump(&mut ctl, &link);
                                            link.close();
                                            finish(note);
                                            wake();
                                            return;
                                        }
                                        let msg = "远端未授予内置命令行权限：可在上方点击「远程开启并重连」，或在远端「设置 → 常规 → 被控与隐私」开启「允许同账号远程命令行（PTY）」".to_owned();
                                        send_banner(
                                            &out_tx,
                                            &format!("\r\n\x1b[33m{msg}\x1b[0m\r\n"),
                                        );
                                        ctl.close(CloseReason::LocalDisconnect);
                                        pump(&mut ctl, &link);
                                        link.close();
                                        finish(msg);
                                        wake();
                                        return;
                                    }
                                    opened = true;
                                    send_banner(&out_tx, "\x1b[2J\x1b[H");
                                    let _ = link.send(
                                        ChannelKind::Terminal,
                                        encode_shell(&ShellMsg::OpenPty {
                                            id: shell_id,
                                            cols: cur_cols,
                                            rows: cur_rows,
                                            shell: String::new(),
                                        }),
                                    );
                                    wake();
                                }
                            }
                            LinkEvent::Frame {
                                kind: ChannelKind::Terminal,
                                payload,
                            } if is_shell_message(&payload) => {
                                if let Some(msg) = decode_shell(&payload) {
                                    match msg {
                                        ShellMsg::Stdout { id, data } if id == shell_id => {
                                            if out_tx.send(data).is_err() {
                                                break;
                                            }
                                            wake();
                                        }
                                        ShellMsg::Exit { id, code, error } if id == shell_id => {
                                            let note = if !error.is_empty() {
                                                send_banner(
                                                    &out_tx,
                                                    &format!("\r\n\x1b[31m{error}\x1b[0m\r\n"),
                                                );
                                                error
                                            } else if code == 0 {
                                                "已正常结束".to_owned()
                                            } else {
                                                format!("已结束，退出码 {code}")
                                            };
                                            ctl.close(CloseReason::LocalDisconnect);
                                            pump(&mut ctl, &link);
                                            link.close();
                                            finish(note);
                                            wake();
                                            return;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            LinkEvent::Closed(reason) => {
                                ctl.transport_lost();
                                let msg = format!("连接中断：{reason}");
                                send_banner(&out_tx, &format!("\r\n\x1b[31m{msg}\x1b[0m\r\n"));
                                finish(msg);
                                wake();
                                return;
                            }
                            LinkEvent::Frame { .. } => {}
                        }
                    }
                }
                link.close();
                wake();
            })
            .map_err(|e| format!("无法启动远程终端线程：{e}"))?;

        Ok(Self {
            backend: Backend::Remote { cmd_tx, exit_note },
            output: out_rx,
            query_tail: Vec::new(),
            snapshot: Default::default(),
            term: Terminal::new(size),
            state: State::Running,
            scroll_offset: 0,
            pending_reconnect: false,
            auto_reconnect_flag: Some(reconnect_flag),
        })
    }

    /// 取出所有已到达的输出喂给终端模型，并自动应答标准 ANSI 设备状态/光标查询（解决 Windows ConPTY
    /// 启动时发送 `ESC[6n` 等待应答导致的阻塞空白）。返回界面是否需要更新。
    pub(crate) fn pump(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.output.try_recv() {
                Ok(bytes) => {
                    self.feed_and_reply(&bytes);
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.state == State::Running {
                        if !self.query_tail.is_empty() {
                            let leftover = std::mem::take(&mut self.query_tail);
                            self.term.feed(&leftover);
                        }
                        if self
                            .auto_reconnect_flag
                            .as_ref()
                            .is_some_and(|f| f.load(Ordering::Acquire))
                        {
                            self.pending_reconnect = true;
                        }
                        self.state = State::Exited(self.exit_text());
                        changed = true;
                    }
                    break;
                }
            }
        }
        // 终端模型产生的事件（标题、未知序列等）目前只需要丢弃，避免积压。
        if changed {
            self.snapshot.take();
            self.scroll_offset = self.scroll_offset.min(self.term.scrollback_len());
            let _ = self.term.take_events();
        }
        changed
    }

    fn feed_and_reply(&mut self, incoming: &[u8]) {
        const QUERIES: &[&[u8]] = &[
            b"\x1b[6n",
            b"\x1b[?6n",
            b"\x1b[5n",
            b"\x1b[c",
            b"\x1b[0c",
            b"\x1b[>c",
            b"\x1b[>0c",
        ];
        const MAX_QUERY_LEN: usize = 5;

        let mut joined;
        let buf = if self.query_tail.is_empty() {
            if !incoming.contains(&0x1b) {
                self.term.feed(incoming);
                return;
            }
            incoming
        } else {
            joined = std::mem::take(&mut self.query_tail);
            joined.extend_from_slice(incoming);
            &joined[..]
        };
        let mut start = 0usize;
        let mut i = 0usize;
        while i < buf.len() {
            if buf[i] != 0x1b {
                i += 1;
                continue;
            }
            let rem = &buf[i..];
            if let Some(&q) = QUERIES.iter().find(|&&q| rem.starts_with(q)) {
                if i > start {
                    self.term.feed(&buf[start..i]);
                }
                self.term.feed(q);
                let c = self.term.cursor();
                let reply: Vec<u8> = match q {
                    b"\x1b[6n" => format!("\x1b[{};{}R", c.row + 1, c.col + 1).into_bytes(),
                    b"\x1b[?6n" => format!("\x1b[?{};{}R", c.row + 1, c.col + 1).into_bytes(),
                    b"\x1b[5n" => b"\x1b[0n".to_vec(),
                    b"\x1b[c" | b"\x1b[0c" => b"\x1b[?1;2c".to_vec(),
                    b"\x1b[>c" | b"\x1b[>0c" => b"\x1b[>0;10;1c".to_vec(),
                    _ => Vec::new(),
                };
                if !reply.is_empty() {
                    self.write_raw(&reply);
                }
                i += q.len();
                start = i;
                continue;
            }
            if rem.len() < MAX_QUERY_LEN && QUERIES.iter().any(|&q| q.starts_with(rem)) {
                // 可能是被分片截断的查询序列尾部，留到下一帧再判断。
                if i > start {
                    self.term.feed(&buf[start..i]);
                }
                self.query_tail = rem.to_vec();
                return;
            }
            i += 1;
        }
        if start < buf.len() {
            self.term.feed(&buf[start..]);
        }
    }

    fn exit_text(&mut self) -> String {
        match &mut self.backend {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            Backend::Local { child, .. } => match child.try_wait() {
                Ok(Some(status)) if status.success() => "已正常结束".to_owned(),
                Ok(Some(status)) => format!("已结束，退出码 {}", status.exit_code()),
                Ok(None) => "连接已关闭".to_owned(),
                Err(e) => format!("已结束（{e}）"),
            },
            Backend::Remote { exit_note, .. } => exit_note
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .unwrap_or_else(|| "连接已关闭".to_owned()),
        }
    }

    /// 写入原始协议应答字节（不重置用户回看滚动位置）。
    fn write_raw(&mut self, bytes: &[u8]) {
        if self.state == State::Running && !bytes.is_empty() {
            match &mut self.backend {
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                Backend::Local { writer, .. } => {
                    let _ = writer.write_all(bytes);
                    let _ = writer.flush();
                }
                Backend::Remote { cmd_tx, .. } => {
                    let _ = cmd_tx.send(RemoteCmd::Write(bytes.to_vec()));
                }
            }
        }
    }

    /// 写入键盘输入（自动回到底部最新输出）。
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if self.state == State::Running && !bytes.is_empty() {
            self.scroll_to_bottom();
            self.write_raw(bytes);
        }
    }

    /// 滚动回看历史（正值向上看更早内容，负值向下）。
    pub(crate) fn scroll_by(&mut self, delta_lines: i32) {
        let offset = self
            .scroll_offset
            .saturating_add_signed(delta_lines as isize)
            .min(self.term.scrollback_len());
        if offset != self.scroll_offset {
            self.scroll_offset = offset;
            self.snapshot.take();
        }
    }

    /// 回到终端实时底部。
    pub(crate) fn scroll_to_bottom(&mut self) {
        if self.scroll_offset != 0 {
            self.scroll_offset = 0;
            self.snapshot.take();
        }
    }

    /// 调整伪终端与终端模型的尺寸。
    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        let Ok(size) = TerminalSize::new(rows, cols) else {
            return;
        };
        if size == self.term.size() {
            return;
        }
        match &mut self.backend {
            #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
            Backend::Local { master, .. } => {
                let _ = master.resize(pty_size(size.cols, size.rows));
            }
            Backend::Remote { cmd_tx, .. } => {
                let _ = cmd_tx.send(RemoteCmd::Resize(size.cols, size.rows));
            }
        }
        self.term.resize(size);
        self.scroll_offset = self.scroll_offset.min(self.term.scrollback_len());
        self.snapshot.take();
    }

    /// 结束子进程或关闭远程 PTY 会话。
    pub(crate) fn kill(&mut self) {
        if self.state == State::Running {
            match &mut self.backend {
                #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
                Backend::Local { child, .. } => {
                    let _ = child.kill();
                }
                Backend::Remote { cmd_tx, .. } => {
                    let _ = cmd_tx.send(RemoteCmd::Kill);
                }
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(cols: u16, rows: u16) -> (Session, Sender<Vec<u8>>, Receiver<RemoteCmd>) {
        let (input, rx) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let session = Session::from_remote(
            TerminalSize::new(rows, cols).unwrap(),
            input,
            output,
            Arc::default(),
        );
        (session, tx, rx)
    }

    #[test]
    fn idle_views_share_snapshot_and_only_changes_invalidate_it() {
        let (mut s, tx, _rx) = fixture(32, 4);
        let empty = s.snapshot();
        assert!(!s.pump());
        s.resize(32, 4);
        s.scroll_by(2);
        assert!(Arc::ptr_eq(&empty, &s.snapshot()));
        tx.send("one\r\ntwo\r\nthree\r\nfour\r\n五".as_bytes().to_vec())
            .unwrap();
        assert!(s.pump());
        let latest = s.snapshot();
        assert_eq!(crate::screen::visible_text(&latest), "two\nthree\nfour\n五");
        assert!(crate::screen::visible_text(&empty).is_empty());
        s.scroll_by(1);
        let past = s.snapshot();
        assert_eq!(crate::screen::visible_text(&past), "one\ntwo\nthree\nfour");
        assert_eq!(past.cursor, None);
        s.write(b"x");
        assert_eq!(latest, s.snapshot());
        s.resize(42, 7);
        assert_eq!((s.snapshot().cols, s.snapshot().rows), (42, 7));
        drop(tx);
        assert!(s.pump());
        assert!(!s.pump());
    }

    #[test]
    fn split_terminal_query_and_multibyte_output_survive_fast_path() {
        let (mut s, tx, rx) = fixture(32, 4);
        for part in [b"abc\x1b[".as_slice(), b"6n\xe4", b"\xb8\xad"] {
            tx.send(part.to_vec()).unwrap();
            s.pump();
        }
        assert!(matches!(rx.try_recv(), Ok(RemoteCmd::Write(data)) if data == b"\x1b[1;4R"));
        assert_eq!(crate::screen::visible_text(&s.snapshot()), "abc中");
    }

    #[test]
    #[ignore = "manual terminal snapshot benchmark"]
    fn idle_snapshot_benchmark() {
        let (mut s, tx, _rx) = fixture(160, 48);
        tx.send(
            "RustFlows 你好 \x1b[32mready\x1b[0m\r\n"
                .repeat(48)
                .into_bytes(),
        )
        .unwrap();
        s.pump();
        let base = s.snapshot();
        let start = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(crate::screen::snapshot_scrolled(&s.term, 0));
        }
        let uncached = start.elapsed();
        let start = Instant::now();
        for _ in 0..1000 {
            let snap = std::hint::black_box(s.snapshot());
            assert!(Arc::ptr_eq(&base, &snap));
        }
        eprintln!(
            "1000 idle snapshots 160x48, rebuild={uncached:?}, shared={:?}",
            start.elapsed()
        );
    }
}
