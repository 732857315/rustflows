//! 进程与传输抽象。本 crate 不直接启动 ssh，也不实现 SSH 协议或密码学。
//!
//! presenter 注入 [`ProcessSpawner`] 的实现（真实平台或测试假件），再通过
//! [`SshTransport`] 写入终端输入、同步尺寸和关闭会话。

use core::fmt;

use rf_terminal::TerminalSize;

use crate::command::OpenSshCommand;

/// 参数个数上限。
pub const MAX_PROCESS_ARGS: usize = 128;
/// 单个参数字节上限。
pub const MAX_ARGUMENT_BYTES: usize = 4096;

/// 启动进程的不可变描述。始终是 argv 数组，不含 shell 命令字符串或环境秘密。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    program: String,
    args: Vec<String>,
    pty: bool,
}

/// 进程描述错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProcessSpecError {
    /// 程序为空。
    #[error("program must not be empty")]
    EmptyProgram,
    /// 参数过多。
    #[error("too many process arguments")]
    TooManyArguments,
    /// 参数过长。
    #[error("process argument exceeds maximum size")]
    ArgumentTooLong,
    /// 含控制字符或 NUL。
    #[error("process argument contains control characters")]
    InvalidText,
}

impl ProcessSpec {
    /// 构造进程描述并验证边界。
    pub fn new(program: &str, args: Vec<String>, pty: bool) -> Result<Self, ProcessSpecError> {
        if program.is_empty() {
            return Err(ProcessSpecError::EmptyProgram);
        }
        if program.chars().any(|ch| ch.is_control()) {
            return Err(ProcessSpecError::InvalidText);
        }
        if args.len() > MAX_PROCESS_ARGS {
            return Err(ProcessSpecError::TooManyArguments);
        }
        for argument in &args {
            if argument.len() > MAX_ARGUMENT_BYTES {
                return Err(ProcessSpecError::ArgumentTooLong);
            }
            if argument.chars().any(|ch| ch.is_control()) {
                return Err(ProcessSpecError::InvalidText);
            }
        }
        Ok(Self {
            program: program.to_string(),
            args,
            pty,
        })
    }

    /// 从已构造的 OpenSSH 命令创建描述。
    pub fn from_command(command: &OpenSshCommand, pty: bool) -> Result<Self, ProcessSpecError> {
        Self::new(command.program(), command.args().to_vec(), pty)
    }

    /// 程序名。
    pub fn program(&self) -> &str {
        &self.program
    }

    /// 参数数组。
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// 是否需要 PTY。
    pub const fn pty(&self) -> bool {
        self.pty
    }
}

/// 进程退出状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    /// 退出码；信号终止时为 None。
    pub code: Option<i32>,
    /// 是否成功。
    pub success: bool,
}

/// 传输错误。刻意不携带正文或凭据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// I/O 失败。
    #[error("transport I/O failed")]
    Io,
    /// 已关闭。
    #[error("transport is closed")]
    Closed,
    /// 平台不支持 PTY。
    #[error("pty is not available")]
    NoPty,
    /// 超出有界缓冲区。
    #[error("transport buffer limit exceeded")]
    TooLarge,
    /// 操作不受支持。
    #[error("operation not supported")]
    Unsupported,
}

/// 启动错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SpawnError {
    /// 平台拒绝启动。
    #[error("process spawn failed")]
    Failed,
    /// 描述被拒绝。
    #[error("invalid process specification")]
    InvalidSpec,
}

/// 已启动进程的句柄。
pub trait ProcessHandle {
    /// 写入 stdin。
    fn write_stdin(&mut self, bytes: &[u8]) -> Result<usize, TransportError>;
    /// 从 stdout 读取。
    fn read_stdout(&mut self, buffer: &mut [u8]) -> Result<usize, TransportError>;
    /// 同步 PTY 尺寸；无 PTY 时返回 [`TransportError::NoPty`]。
    fn resize_pty(&mut self, size: TerminalSize) -> Result<(), TransportError>;
    /// 请求终止。
    fn terminate(&mut self) -> Result<(), TransportError>;
    /// 非阻塞等待。
    fn try_wait(&mut self) -> Result<Option<ExitStatus>, TransportError>;
    /// 阻塞等待。
    fn wait(&mut self) -> Result<ExitStatus, TransportError>;
    /// 进程 ID，如果平台提供。
    fn process_id(&self) -> Option<u32> {
        None
    }
}

impl<T: ProcessHandle + ?Sized> ProcessHandle for Box<T> {
    fn write_stdin(&mut self, bytes: &[u8]) -> Result<usize, TransportError> {
        (**self).write_stdin(bytes)
    }

    fn read_stdout(&mut self, buffer: &mut [u8]) -> Result<usize, TransportError> {
        (**self).read_stdout(buffer)
    }

    fn resize_pty(&mut self, size: TerminalSize) -> Result<(), TransportError> {
        (**self).resize_pty(size)
    }

    fn terminate(&mut self) -> Result<(), TransportError> {
        (**self).terminate()
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>, TransportError> {
        (**self).try_wait()
    }

    fn wait(&mut self) -> Result<ExitStatus, TransportError> {
        (**self).wait()
    }

    fn process_id(&self) -> Option<u32> {
        (**self).process_id()
    }
}

/// 进程启动器。真实实现由平台适配器提供。
pub trait ProcessSpawner {
    /// 启动进程。
    fn spawn(&mut self, spec: &ProcessSpec) -> Result<Box<dyn ProcessHandle>, SpawnError>;
}

/// 会话字节流。presenter 用它发送按键、调整尺寸和关闭。
pub trait SshTransport {
    /// 发送字节。
    fn send(&mut self, bytes: &[u8]) -> Result<usize, TransportError>;
    /// 同步终端尺寸。
    fn resize(&mut self, size: TerminalSize) -> Result<(), TransportError>;
    /// 关闭。
    fn close(&mut self) -> Result<(), TransportError>;
    /// 是否已关闭。
    fn is_closed(&self) -> bool {
        false
    }
}

/// 把进程句柄适配成会话传输。
pub struct ProcessTransport<P> {
    process: P,
    closed: bool,
}

impl<P> fmt::Debug for ProcessTransport<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessTransport")
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl<P> ProcessTransport<P> {
    /// 包装进程句柄。
    pub fn new(process: P) -> Self {
        Self {
            process,
            closed: false,
        }
    }

    /// 内部句柄。
    pub const fn process(&self) -> &P {
        &self.process
    }

    /// 可变内部句柄。
    pub fn process_mut(&mut self) -> &mut P {
        &mut self.process
    }
}

impl<P: ProcessHandle> SshTransport for ProcessTransport<P> {
    fn send(&mut self, bytes: &[u8]) -> Result<usize, TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        self.process.write_stdin(bytes)
    }

    fn resize(&mut self, size: TerminalSize) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        self.process.resize_pty(size)
    }

    fn close(&mut self) -> Result<(), TransportError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.process.terminate()
    }

    fn is_closed(&self) -> bool {
        self.closed
    }
}

/// 启动错误（描述或平台）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LaunchError {
    /// 进程描述非法。
    #[error(transparent)]
    Spec(#[from] ProcessSpecError),
    /// 平台启动失败。
    #[error(transparent)]
    Spawn(#[from] SpawnError),
}

/// 使用注入的 spawner 启动 OpenSSH。不会自行执行系统命令。
pub struct OpenSshLauncher<P> {
    spawner: P,
}

impl<P> fmt::Debug for OpenSshLauncher<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenSshLauncher").finish_non_exhaustive()
    }
}

impl<P: ProcessSpawner> OpenSshLauncher<P> {
    /// 构造启动器。
    pub fn new(spawner: P) -> Self {
        Self { spawner }
    }

    /// 注入的 spawner。
    pub const fn spawner(&self) -> &P {
        &self.spawner
    }

    /// 可变 spawner。
    pub fn spawner_mut(&mut self) -> &mut P {
        &mut self.spawner
    }

    /// 启动交互式 PTY 进程。
    pub fn launch(
        &mut self,
        command: &OpenSshCommand,
    ) -> Result<ProcessTransport<Box<dyn ProcessHandle>>, LaunchError> {
        let spec = ProcessSpec::from_command(command, true)?;
        let process = self.spawner.spawn(&spec)?;
        Ok(ProcessTransport::new(process))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_spec_is_bounded() {
        assert_eq!(
            ProcessSpec::new("", Vec::new(), true),
            Err(ProcessSpecError::EmptyProgram)
        );
        assert_eq!(
            ProcessSpec::new("ssh", vec!["a\nb".to_string()], true),
            Err(ProcessSpecError::InvalidText)
        );
        assert_eq!(
            ProcessSpec::new("ssh", vec!["a".to_string(); MAX_PROCESS_ARGS + 1], true),
            Err(ProcessSpecError::TooManyArguments)
        );
        let spec = ProcessSpec::new("ssh", vec!["-p".to_string(), "22".to_string()], true).unwrap();
        assert!(spec.pty());
        assert_eq!(spec.program(), "ssh");
    }
}
