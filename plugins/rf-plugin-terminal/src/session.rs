//! 伪终端中的 OpenSSH 会话（桌面平台）。
//!
//! - 进程以参数数组启动（`rf_ssh::OpenSshCommand`），不经过 shell，不传密码或私钥内容；
//! - ssh 拿到真正的控制终端，因此密码提示、主机指纹确认都在终端里正常进行；
//! - 读取线程经有界通道把输出交给插件：通道满时读取阻塞，背压传回 ssh，不会无界增长；
//! - 会话结束或被丢弃时结束子进程。

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use rf_plugin::Waker;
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

pub(crate) struct Session {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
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
            master: pair.master,
            writer,
            child,
            output: rx,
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
        match self.child.try_wait() {
            Ok(Some(status)) if status.success() => "已正常结束".to_owned(),
            Ok(Some(status)) => format!("已结束，退出码 {}", status.exit_code()),
            Ok(None) => "连接已关闭".to_owned(),
            Err(e) => format!("已结束（{e}）"),
        }
    }

    /// 写入键盘输入（自动回到底部最新输出）。
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if self.state == State::Running && !bytes.is_empty() {
            self.scroll_offset = 0;
            let _ = self.writer.write_all(bytes);
            let _ = self.writer.flush();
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
        let _ = self.master.resize(pty_size(size.cols, size.rows));
        self.term.resize(size);
    }

    /// 结束子进程。
    pub(crate) fn kill(&mut self) {
        if self.state == State::Running {
            let _ = self.child.kill();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill();
    }
}
