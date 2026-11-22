//! SSH 端点、认证方式、转发策略和配置验证。

use std::path::{Path, PathBuf};

use crate::host::{Host, HostError, HostPort, HostPortError};

/// 验证过的 SSH 端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshEndpoint {
    user: String,
    host: Host,
    port: u16,
}

/// 端点错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EndpointError {
    /// 用户名为空。
    #[error("user must not be empty")]
    EmptyUser,
    /// 用户名过长。
    #[error("user is too long")]
    UserTooLong,
    /// 用户名含危险字符。
    #[error("user contains forbidden characters")]
    ForbiddenUser,
    /// 主机非法。
    #[error(transparent)]
    Host(#[from] HostError),
    /// 端口为 0。
    #[error("port must be nonzero")]
    ZeroPort,
}

impl SshEndpoint {
    /// 构造端点。
    pub fn new(user: &str, host: &str, port: u16) -> Result<Self, EndpointError> {
        if user.is_empty() {
            return Err(EndpointError::EmptyUser);
        }
        if user.len() > 32 {
            return Err(EndpointError::UserTooLong);
        }
        if user.starts_with('-')
            || !user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(EndpointError::ForbiddenUser);
        }
        if port == 0 {
            return Err(EndpointError::ZeroPort);
        }
        Ok(Self {
            user: user.to_string(),
            host: Host::parse(host)?,
            port,
        })
    }

    /// 用户名。
    pub fn user(&self) -> &str {
        &self.user
    }

    /// 主机。
    pub const fn host(&self) -> &Host {
        &self.host
    }

    /// 端口。
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// `user@host` 目标。IPv6 主机带方括号。
    pub fn destination(&self) -> String {
        format!("{}@{}", self.user, self.host.to_destination())
    }

    /// 精确 host:port。
    pub fn host_port(&self) -> Result<HostPort, HostPortError> {
        HostPort::new(self.host.as_str(), self.port)
    }
}

/// 认证方式。任何秘密都由调用方通过终端或秘密提供者处理，绝不进入 argv。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMethod {
    /// 公钥。可选的身份文件只传递路径，不读取内容。
    PublicKey {
        /// 私钥文件路径。路径不得含空白或控制字符。
        identity_file: Option<PathBuf>,
    },
    /// keyboard-interactive。
    KeyboardInteractive,
    /// 密码交互。密码由 OpenSSH 从控制终端读取，不由本 crate 保存或传递。
    Password,
    /// 由 OpenSSH 按用户的 ssh 配置自行协商（公钥、keyboard-interactive、密码），
    /// 密码同样只由 OpenSSH 从控制终端读取。
    Auto,
}

/// 转发策略。默认全部关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ForwardingPolicy {
    /// SSH agent 转发。
    pub agent: bool,
    /// X11 转发。
    pub x11: bool,
}

impl ForwardingPolicy {
    /// 所有转发关闭。
    pub const fn denied() -> Self {
        Self {
            agent: false,
            x11: false,
        }
    }
}

/// SSH 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfig {
    endpoint: SshEndpoint,
    auth: AuthMethod,
    forwarding: ForwardingPolicy,
    known_hosts_file: Option<PathBuf>,
    connect_timeout_secs: Option<u16>,
    confirm_unknown_host_key: bool,
}

/// 配置错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// 路径为空或非 UTF-8。
    #[error("path is empty or not UTF-8")]
    InvalidPath,
    /// 路径含空白、控制字符或引号，可能改变 ssh 配置解析。
    #[error("path contains forbidden characters")]
    ForbiddenPath,
    /// 路径过长。
    #[error("path is too long")]
    PathTooLong,
    /// 超时越界。
    #[error("connect timeout must be in 1..=300 seconds")]
    InvalidTimeout,
}

/// 验证可作为 ssh 参数值的路径。
pub fn validate_path(path: &Path) -> Result<(), ConfigError> {
    let text = path.to_str().ok_or(ConfigError::InvalidPath)?;
    if text.is_empty() {
        return Err(ConfigError::InvalidPath);
    }
    if text.len() > 4096 {
        return Err(ConfigError::PathTooLong);
    }
    if text
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '"' | '\'' | ',' | '`'))
    {
        return Err(ConfigError::ForbiddenPath);
    }
    Ok(())
}

impl SshConfig {
    /// 以安全默认值创建配置。
    pub fn new(endpoint: SshEndpoint, auth: AuthMethod) -> Result<Self, ConfigError> {
        if let AuthMethod::PublicKey {
            identity_file: Some(path),
        } = &auth
        {
            validate_path(path)?;
        }
        Ok(Self {
            endpoint,
            auth,
            forwarding: ForwardingPolicy::denied(),
            known_hosts_file: None,
            connect_timeout_secs: None,
            confirm_unknown_host_key: false,
        })
    }

    /// 交互式会话：未知主机密钥由 OpenSSH 在终端中显示指纹并要求用户确认
    /// （`StrictHostKeyChecking=ask`）。主机密钥变化时 OpenSSH 仍然拒绝连接。
    /// 默认关闭，此时未知主机直接失败（`StrictHostKeyChecking=yes`）。
    pub fn with_unknown_host_key_confirmation(mut self, confirm: bool) -> Self {
        self.confirm_unknown_host_key = confirm;
        self
    }

    /// 是否要求用户确认未知主机密钥。
    pub fn confirms_unknown_host_key(&self) -> bool {
        self.confirm_unknown_host_key
    }

    /// 设置转发策略。
    pub fn with_forwarding(mut self, forwarding: ForwardingPolicy) -> Self {
        self.forwarding = forwarding;
        self
    }

    /// 设置已知主机文件路径。
    pub fn with_known_hosts_file(mut self, path: PathBuf) -> Result<Self, ConfigError> {
        validate_path(&path)?;
        self.known_hosts_file = Some(path);
        Ok(self)
    }

    /// 设置连接超时。
    pub fn with_connect_timeout(mut self, seconds: u16) -> Result<Self, ConfigError> {
        if !(1..=300).contains(&seconds) {
            return Err(ConfigError::InvalidTimeout);
        }
        self.connect_timeout_secs = Some(seconds);
        Ok(self)
    }

    /// 端点。
    pub const fn endpoint(&self) -> &SshEndpoint {
        &self.endpoint
    }

    /// 认证方式。
    pub const fn auth(&self) -> &AuthMethod {
        &self.auth
    }

    /// 转发策略。
    pub const fn forwarding(&self) -> ForwardingPolicy {
        self.forwarding
    }

    /// 已知主机文件。
    pub fn known_hosts_file(&self) -> Option<&Path> {
        self.known_hosts_file.as_deref()
    }

    /// 连接超时。
    pub const fn connect_timeout_secs(&self) -> Option<u16> {
        self.connect_timeout_secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_validation_and_canonical_destination() {
        let endpoint = SshEndpoint::new("alice", "Example.COM.", 22).unwrap();
        assert_eq!(endpoint.destination(), "alice@example.com");
        let v6 = SshEndpoint::new("bob", "::1", 2222).unwrap();
        assert_eq!(v6.destination(), "bob@[::1]");
        assert_eq!(v6.host_port().unwrap().to_string(), "[::1]:2222");
        assert_eq!(
            SshEndpoint::new("", "example.com", 22),
            Err(EndpointError::EmptyUser)
        );
        assert_eq!(
            SshEndpoint::new("-oProxyCommand=x", "example.com", 22),
            Err(EndpointError::ForbiddenUser)
        );
        assert_eq!(
            SshEndpoint::new("alice smith", "example.com", 22),
            Err(EndpointError::ForbiddenUser)
        );
        assert_eq!(
            SshEndpoint::new("alice", "example.com", 0),
            Err(EndpointError::ZeroPort)
        );
        assert!(SshEndpoint::new("alice", "-x", 22).is_err());
    }

    #[test]
    fn config_defaults_deny_forwarding_and_validate_paths() {
        let endpoint = SshEndpoint::new("alice", "example.com", 22).unwrap();
        let config = SshConfig::new(endpoint, AuthMethod::KeyboardInteractive).unwrap();
        assert_eq!(config.forwarding(), ForwardingPolicy::denied());
        assert!(config.known_hosts_file().is_none());
        assert!(config.clone().with_connect_timeout(0).is_err());
        assert!(config.clone().with_connect_timeout(30).is_ok());
        assert!(
            config
                .clone()
                .with_known_hosts_file(PathBuf::from("with space/known_hosts"))
                .is_err()
        );
        assert!(
            config
                .with_known_hosts_file(PathBuf::from("/tmp/known_hosts"))
                .is_ok()
        );
        assert!(
            SshConfig::new(
                SshEndpoint::new("alice", "example.com", 22).unwrap(),
                AuthMethod::PublicKey {
                    identity_file: Some(PathBuf::from("a\nb"))
                }
            )
            .is_err()
        );
    }
}
