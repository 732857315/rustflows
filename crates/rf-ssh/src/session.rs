//! 无 I/O 的 SSH 会话状态机。它只产生 Open/Resize/Close 命令，不建立连接。

use std::collections::VecDeque;

use rf_terminal::TerminalSize;

use crate::command::OpenSshCommand;
use crate::endpoint::SshConfig;
use crate::path::SshPath;

/// 会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// 尚未开始。
    New,
    /// 正在建立传输。
    Connecting,
    /// 传输已建立，正在认证。
    Authenticating,
    /// 已认证并打开。
    Open,
    /// 关闭中。
    Closing,
    /// 已关闭。
    Closed,
    /// 失败。
    Failed,
}

impl SessionState {
    /// 是否终态。
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Failed)
    }
}

/// 失败原因。不包含正文或凭据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFailure {
    /// 传输错误。
    Transport,
    /// 认证失败。
    Authentication,
    /// 协议错误。
    Protocol,
    /// 对端关闭。
    PeerClosed,
    /// 本地取消。
    Cancelled,
}

/// presenter 应执行的命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCommand {
    /// 启动传输和认证。
    Open,
    /// 同步终端尺寸。
    Resize(TerminalSize),
    /// 关闭传输。
    Close,
}

/// 会话规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSpec {
    config: SshConfig,
    path: SshPath,
}

/// 会话规格错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SessionSpecError {
    /// Relay 目标与 SSH 端点不一致，可能造成跳板。
    #[error("relay target does not match the configured SSH endpoint")]
    TargetMismatch,
}

impl SessionSpec {
    /// 验证配置与路径一致。Relay 目标必须精确等于 SSH 端点 host 和 port。
    pub fn new(config: SshConfig, path: SshPath) -> Result<Self, SessionSpecError> {
        if let Some(relay) = path.relay_path() {
            let endpoint = config.endpoint();
            if relay.target().host() != endpoint.host() || relay.target().port() != endpoint.port()
            {
                return Err(SessionSpecError::TargetMismatch);
            }
        }
        Ok(Self { config, path })
    }

    /// 配置。
    pub const fn config(&self) -> &SshConfig {
        &self.config
    }

    /// 路径。
    pub const fn path(&self) -> &SshPath {
        &self.path
    }

    /// 直连 OpenSSH 参数。Relay 路径返回错误，必须使用 RustFlows 传输。
    pub fn direct_command(&self) -> Result<OpenSshCommand, crate::command::CommandError> {
        OpenSshCommand::build(&self.config, &self.path)
    }
}

/// 会话状态检查错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    /// 尺寸违反终端硬上限。
    #[error("invalid terminal size")]
    InvalidSize,
    /// 状态转换非法。
    #[error("invalid transition from {from:?}: {action}")]
    InvalidTransition {
        /// 当前状态。
        from: SessionState,
        /// 动作。
        action: &'static str,
    },
    /// 会话已关闭或失败。
    #[error("session is {0:?}")]
    Closed(SessionState),
    /// 命令队列已满。
    #[error("session command queue is full")]
    CommandQueueFull,
}

/// resize 结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeOutcome {
    /// 已排队。
    Queued,
    /// 尺寸未变化。
    Unchanged,
}

/// 关闭请求结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    /// 已请求关闭。
    Requested,
    /// 已在关闭。
    AlreadyClosing,
    /// 已关闭。
    AlreadyClosed,
}

/// 传输关闭结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportClosedOutcome {
    /// 本次关闭。
    Closed,
    /// 之前已关闭。
    AlreadyClosed,
}

const MAX_COMMANDS: usize = 16;

/// 会话状态机。
#[derive(Debug, Clone)]
pub struct SshSession {
    spec: SessionSpec,
    state: SessionState,
    size: TerminalSize,
    commands: VecDeque<SessionCommand>,
    failure: Option<SessionFailure>,
}

impl SshSession {
    /// 创建新会话。
    pub fn new(spec: SessionSpec, size: TerminalSize) -> Result<Self, SessionError> {
        if TerminalSize::new(size.rows, size.cols).is_err() {
            return Err(SessionError::InvalidSize);
        }
        Ok(Self {
            spec,
            state: SessionState::New,
            size,
            commands: VecDeque::new(),
            failure: None,
        })
    }

    /// 规格。
    pub const fn spec(&self) -> &SessionSpec {
        &self.spec
    }

    /// 当前状态。
    pub const fn state(&self) -> SessionState {
        self.state
    }

    /// 当前尺寸。
    pub const fn size(&self) -> TerminalSize {
        self.size
    }

    /// 失败原因。
    pub const fn failure(&self) -> Option<SessionFailure> {
        self.failure
    }

    /// 待执行命令数。
    pub fn pending_commands(&self) -> usize {
        self.commands.len()
    }

    /// 取出待执行命令。presenter 负责实际 I/O。
    pub fn take_commands(&mut self) -> Vec<SessionCommand> {
        self.commands.drain(..).collect()
    }

    /// 开始连接。
    pub fn begin_connect(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::New {
            return Err(SessionError::InvalidTransition {
                from: self.state,
                action: "begin_connect",
            });
        }
        self.state = SessionState::Connecting;
        self.push_command(SessionCommand::Open)
    }

    /// 传输就绪。
    pub fn on_transport_ready(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Connecting {
            return Err(SessionError::InvalidTransition {
                from: self.state,
                action: "on_transport_ready",
            });
        }
        self.state = SessionState::Authenticating;
        Ok(())
    }

    /// 认证成功。
    pub fn on_authenticated(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Authenticating {
            return Err(SessionError::InvalidTransition {
                from: self.state,
                action: "on_authenticated",
            });
        }
        self.state = SessionState::Open;
        Ok(())
    }

    /// 更新尺寸。关闭中或终态拒绝；重复尺寸不产生命令。
    pub fn resize(&mut self, size: TerminalSize) -> Result<ResizeOutcome, SessionError> {
        if TerminalSize::new(size.rows, size.cols).is_err() {
            return Err(SessionError::InvalidSize);
        }
        match self.state {
            SessionState::New
            | SessionState::Connecting
            | SessionState::Authenticating
            | SessionState::Open => {}
            SessionState::Closing | SessionState::Closed | SessionState::Failed => {
                return Err(SessionError::Closed(self.state));
            }
        }
        if size == self.size {
            return Ok(ResizeOutcome::Unchanged);
        }
        self.size = size;
        self.commands
            .retain(|command| !matches!(command, SessionCommand::Resize(_)));
        self.push_command(SessionCommand::Resize(size))?;
        Ok(ResizeOutcome::Queued)
    }

    /// 请求关闭。可从 New/Connecting/Authenticating/Open 发起。
    pub fn request_close(&mut self) -> Result<CloseOutcome, SessionError> {
        match self.state {
            SessionState::Closed => return Ok(CloseOutcome::AlreadyClosed),
            SessionState::Closing => return Ok(CloseOutcome::AlreadyClosing),
            SessionState::Failed => return Err(SessionError::Closed(self.state)),
            SessionState::New
            | SessionState::Connecting
            | SessionState::Authenticating
            | SessionState::Open => {}
        }
        self.state = SessionState::Closing;
        self.commands
            .retain(|command| !matches!(command, SessionCommand::Resize(_)));
        self.push_command(SessionCommand::Close)?;
        Ok(CloseOutcome::Requested)
    }

    /// 传输已关闭。清理所有待执行命令。
    pub fn on_transport_closed(&mut self) -> TransportClosedOutcome {
        let already = self.state == SessionState::Closed;
        self.state = SessionState::Closed;
        self.commands.clear();
        if already {
            TransportClosedOutcome::AlreadyClosed
        } else {
            TransportClosedOutcome::Closed
        }
    }

    /// 标记失败。终态 Closed 拒绝。
    pub fn fail(&mut self, reason: SessionFailure) -> Result<(), SessionError> {
        if self.state == SessionState::Closed {
            return Err(SessionError::Closed(self.state));
        }
        self.state = SessionState::Failed;
        self.failure = Some(reason);
        self.commands.clear();
        Ok(())
    }

    fn push_command(&mut self, command: SessionCommand) -> Result<(), SessionError> {
        if self.commands.len() >= MAX_COMMANDS {
            return Err(SessionError::CommandQueueFull);
        }
        self.commands.push_back(command);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::{AuthMethod, SshEndpoint};
    use crate::path::{
        AgentForwarding, PivotAllowlist, RelayEndpoint, RelayPath, SshPath, TargetEndpoint,
    };

    fn spec() -> SessionSpec {
        let config = SshConfig::new(
            SshEndpoint::new("alice", "example.com", 22).unwrap(),
            AuthMethod::KeyboardInteractive,
        )
        .unwrap();
        SessionSpec::new(config, SshPath::Direct).unwrap()
    }

    fn session() -> SshSession {
        SshSession::new(spec(), TerminalSize::new(24, 80).unwrap()).unwrap()
    }

    #[test]
    fn happy_path_state_and_commands() {
        let mut session = session();
        assert_eq!(session.state(), SessionState::New);
        assert!(session.begin_connect().is_ok());
        assert_eq!(session.state(), SessionState::Connecting);
        assert!(session.begin_connect().is_err());
        assert!(session.on_transport_ready().is_ok());
        assert_eq!(session.state(), SessionState::Authenticating);
        assert!(session.on_authenticated().is_ok());
        assert_eq!(session.state(), SessionState::Open);
        assert_eq!(session.take_commands(), vec![SessionCommand::Open]);
    }

    #[test]
    fn resize_coalesces_and_is_rejected_after_close() {
        let mut session = session();
        let first = TerminalSize::new(30, 100).unwrap();
        assert_eq!(session.resize(first).unwrap(), ResizeOutcome::Queued);
        assert_eq!(session.resize(first).unwrap(), ResizeOutcome::Unchanged);
        let second = TerminalSize::new(40, 120).unwrap();
        assert_eq!(session.resize(second).unwrap(), ResizeOutcome::Queued);
        let commands = session.take_commands();
        assert_eq!(commands, vec![SessionCommand::Resize(second)]);

        assert_eq!(session.request_close().unwrap(), CloseOutcome::Requested);
        assert_eq!(session.state(), SessionState::Closing);
        assert!(session.resize(second).is_err());
        assert_eq!(
            session.request_close().unwrap(),
            CloseOutcome::AlreadyClosing
        );
        assert_eq!(
            session.on_transport_closed(),
            TransportClosedOutcome::Closed
        );
        assert_eq!(session.state(), SessionState::Closed);
        assert_eq!(
            session.on_transport_closed(),
            TransportClosedOutcome::AlreadyClosed
        );
        assert_eq!(
            session.request_close().unwrap(),
            CloseOutcome::AlreadyClosed
        );
    }

    #[test]
    fn invalid_transitions_and_failures() {
        let mut session = session();
        assert!(session.on_authenticated().is_err());
        assert!(session.on_transport_ready().is_err());
        session.begin_connect().unwrap();
        assert!(session.on_authenticated().is_err());
        session.on_transport_ready().unwrap();
        session.fail(SessionFailure::Authentication).unwrap();
        assert_eq!(session.state(), SessionState::Failed);
        assert_eq!(session.failure(), Some(SessionFailure::Authentication));
        assert_eq!(session.pending_commands(), 0);
        assert!(session.begin_connect().is_err());
        assert!(session.request_close().is_err());
        assert!(session.resize(TerminalSize::new(10, 10).unwrap()).is_err());
        assert!(session.fail(SessionFailure::Transport).is_ok());
        session.on_transport_closed();
        assert!(session.fail(SessionFailure::Transport).is_err());
    }

    #[test]
    fn relay_target_must_match_endpoint() {
        let config = SshConfig::new(
            SshEndpoint::new("alice", "example.com", 22).unwrap(),
            AuthMethod::PublicKey {
                identity_file: None,
            },
        )
        .unwrap();
        let mut allowlist = PivotAllowlist::new();
        allowlist
            .allow_relay(crate::host::HostPort::new("127.0.0.1", 2222).unwrap())
            .unwrap();
        allowlist
            .allow_target(crate::host::HostPort::new("example.com", 22).unwrap())
            .unwrap();
        let relay = RelayEndpoint::new("127.0.0.1", 2222).unwrap();
        let target = TargetEndpoint::new("example.com", 22).unwrap();
        let path = RelayPath::new(
            relay.clone(),
            target,
            allowlist.clone(),
            AgentForwarding::Disabled,
        )
        .unwrap();
        assert!(SessionSpec::new(config.clone(), SshPath::RustFlowsRelay(path)).is_ok());

        let wrong_target = TargetEndpoint::new("example.com", 2223).unwrap();
        let mut other_allowlist = allowlist;
        other_allowlist
            .allow_target(crate::host::HostPort::new("example.com", 2223).unwrap())
            .unwrap();
        let wrong_path = RelayPath::new(
            relay,
            wrong_target,
            other_allowlist,
            AgentForwarding::Disabled,
        )
        .unwrap();
        assert_eq!(
            SessionSpec::new(config, SshPath::RustFlowsRelay(wrong_path)),
            Err(SessionSpecError::TargetMismatch)
        );
    }

    #[test]
    fn invalid_size_is_rejected() {
        let bad = TerminalSize { rows: 0, cols: 80 };
        assert_eq!(
            SshSession::new(spec(), bad).err(),
            Some(SessionError::InvalidSize)
        );
    }
}
