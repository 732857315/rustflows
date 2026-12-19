//! 伪终端中的 OpenSSH 会话（桌面平台）。
//!
//! - 进程以参数数组启动（`rf_ssh::OpenSshCommand`），不经过 shell，不传密码或私钥内容；
//! - ssh 拿到真正的控制终端，因此密码提示、主机指纹确认都在终端里正常进行；
//! - 读取线程经有界通道把输出交给插件：通道满时读取阻塞，背压传回 ssh，不会无界增长；
//! - 会话结束或被丢弃时结束子进程。

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use rf_core::{ControllerOutput, ControllerSession};
use rf_link::{ChannelKind, Link, LinkEvent};
use rf_plugin::Waker;
use rf_proto::msg::CloseReason;
use rf_proto::{Capability, CapabilitySet};
use rf_session::{
    Connecting, SHELL_CHUNK_BYTES, ShellMsg, close_text, controller_config_for, decode_shell,
    encode_shell, is_shell_message, wire,
};
use rf_terminal::{Terminal, TerminalSize};

/// 读取通道中最多积压的数据块数（每块不超过 [`READ_CHUNK`] 字节）。
const CHANNEL_CHUNKS: usize = 64;
const READ_CHUNK: usize = 16 * 1024;

/// 会话状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    Exited(String),
}

enum RemoteCmd {
    Write(Vec<u8>),
    Resize(u16, u16),
    Kill,
}

enum Backend {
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
    pub(crate) term: Terminal,
    pub(crate) state: State,
    /// 向上回看的历史行数（0 表示紧跟实时底部）。
    pub(crate) scroll_offset: usize,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl Session {
    /// 在新的伪终端中启动 `program args...`。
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
            term: Terminal::new(size),
            state: State::Running,
            scroll_offset: 0,
        })
    }

    /// 经 RustFlows `RFSH` 内置受控命令行协议在远端打开交互式 PTY（无需 SSH 服务端）。
    pub(crate) fn spawn_rf_shell(
        connecting: Connecting,
        cols: u16,
        rows: u16,
        waker: Option<Waker>,
    ) -> Result<Self, String> {
        let size = TerminalSize::new(rows, cols).map_err(|e| e.to_string())?;
        let (out_tx, out_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_CHUNKS);
        let (cmd_tx, cmd_rx) = mpsc::channel::<RemoteCmd>();
        let exit_note: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let exit_note_bg = Arc::clone(&exit_note);
        let wake = move || {
            if let Some(w) = &waker {
                w();
            }
        };
        let send_banner = |tx: &mpsc::SyncSender<Vec<u8>>, msg: &str| {
            let _ = tx.send(msg.as_bytes().to_vec());
        };
        send_banner(&out_tx, "\x1b[90m正在建立加密连接并请求远端内置 PTY…\x1b[0m\r\n");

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
                                        let msg = "远端未授予内置命令行权限：请在远端「设置 → 常规 → 被控与隐私」开启「允许同账号远程命令行（PTY）」（仅同账号可用）".to_owned();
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
            term: Terminal::new(size),
            state: State::Running,
            scroll_offset: 0,
        })
    }

    /// 取出所有已到达的输出喂给终端模型，并检查进程是否结束。返回界面是否需要更新。
    pub(crate) fn pump(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.output.try_recv() {
                Ok(bytes) => {
                    self.term.feed(&bytes);
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.state == State::Running {
                        self.state = State::Exited(self.exit_text());
                        changed = true;
                    }
                    break;
                }
            }
        }
        // 终端模型产生的事件（标题、未知序列等）目前只需要丢弃，避免积压。
        let _ = self.term.take_events();
        changed
    }

    fn exit_text(&mut self) -> String {
        match &mut self.backend {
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

    /// 写入键盘输入（自动回到底部最新输出）。
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if self.state == State::Running && !bytes.is_empty() {
            self.scroll_offset = 0;
            match &mut self.backend {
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

    /// 滚动回看历史（正值向上看更早内容，负值向下）。
    pub(crate) fn scroll_by(&mut self, delta_lines: i32) {
        let max = self.term.scrollback_len();
        if delta_lines > 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(delta_lines as usize)
                .min(max);
        } else {
            self.scroll_offset = self
                .scroll_offset
                .saturating_sub(delta_lines.unsigned_abs() as usize);
        }
    }

    /// 回到终端实时底部。
    pub(crate) fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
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
            Backend::Local { master, .. } => {
                let _ = master.resize(pty_size(size.cols, size.rows));
            }
            Backend::Remote { cmd_tx, .. } => {
                let _ = cmd_tx.send(RemoteCmd::Resize(size.cols, size.rows));
            }
        }
        self.term.resize(size);
    }

    /// 结束子进程或关闭远程 PTY 会话。
    pub(crate) fn kill(&mut self) {
        if self.state == State::Running {
            match &mut self.backend {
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
