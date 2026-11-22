//! SSH 端点、信任、路径和会话状态（README §7）。
//!
//! 本 crate 不实现 SSH 协议、密码学、known_hosts 文件解析或真实网络连接。
//! 它提供：
//! - 严格验证的 [`SshEndpoint`] 与 [`SshConfig`]；
//! - 只含 argv 的 [`OpenSshCommand`]，不含 shell 字符串、密码或私钥内容；
//! - 精确 host+port+key 匹配的 [`TrustStore`]，明确区分未知与变化；
//! - [`SshPath::Direct`] 与 [`SshPath::RustFlowsRelay`] 模型，Relay 仅限 IP loopback，
//!   目标受精确白名单约束；
//! - sans-IO 的 [`SshSession`] 状态机；
//! - [`ProcessSpawner`]、[`ProcessHandle`] 和 [`SshTransport`] 抽象，便于平台适配器和测试假件。
//!
//! 未实现：SSH 握手、密钥交换、主机密钥签名验证、SFTP、X11 实际转发、agent socket
//! 代理论文、PTY 系统调用、OpenSSH 进程执行和 known_hosts 文件读写。`RelayPath`
//! 只表达授权，不代表已经建立转发。密码和私钥内容从不进入 argv；本 crate 也不保存它们。

mod command;
mod endpoint;
mod host;
mod known_hosts;
mod path;
mod session;
mod transport;

pub use command::{CommandError, OpenSshCommand};
pub use endpoint::{
    AuthMethod, ConfigError, EndpointError, ForwardingPolicy, SshConfig, SshEndpoint, validate_path,
};
pub use host::{Host, HostError, HostPort, HostPortError};
pub use known_hosts::{
    DEFAULT_MAX_HOSTS, DEFAULT_MAX_KEYS_PER_HOST, HARD_MAX_HOSTS, HARD_MAX_KEYS_PER_HOST, HostKey,
    HostKeyError, HostKeyRejection, HostKeyType, HostKeyVerdict, MAX_HOST_KEY_BYTES, TrustStore,
    TrustStoreError,
};
pub use path::{
    AgentForwarding, MAX_ALLOWLIST_ENTRIES, PivotAllowlist, PivotError, RelayEndpoint, RelayPath,
    SshPath, TargetEndpoint,
};
pub use session::{
    CloseOutcome, ResizeOutcome, SessionCommand, SessionError, SessionFailure, SessionSpec,
    SessionSpecError, SessionState, SshSession, TransportClosedOutcome,
};
pub use transport::{
    ExitStatus, LaunchError, MAX_ARGUMENT_BYTES, MAX_PROCESS_ARGS, OpenSshLauncher, ProcessHandle,
    ProcessSpawner, ProcessSpec, ProcessSpecError, ProcessTransport, SpawnError, SshTransport,
    TransportError,
};
