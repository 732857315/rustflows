//! 直连与 RustFlows Relay 模型，以及阻止任意内网跳板的精确白名单。
//!
//! 这些类型只描述授权和路径，不建立网络连接。Relay 监听端点必须是 IP 回环地址，
//! 目标必须逐项出现在管理员白名单中。Agent 转发默认关闭，且不能扩大白名单。

use crate::host::{Host, HostPort, HostPortError};

/// 白名单条目上限。
pub const MAX_ALLOWLIST_ENTRIES: usize = 256;

/// Relay 监听端点，只允许 IP 回环地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayEndpoint {
    address: HostPort,
}

/// SSH 目标端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetEndpoint {
    address: HostPort,
}

/// 路径授权错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PivotError {
    /// 端口为 0。
    #[error("port must be nonzero")]
    InvalidPort,
    /// host:port 非法。
    #[error(transparent)]
    Address(#[from] HostPortError),
    /// Relay 不是 IP 回环地址。
    #[error("relay endpoint must be an IP loopback address")]
    RelayNotLoopback,
    /// Relay 不在白名单。
    #[error("relay endpoint is not allowlisted")]
    RelayNotAllowed,
    /// 目标不在白名单。
    #[error("target endpoint is not allowlisted")]
    TargetNotAllowed,
    /// 白名单已满。
    #[error("allowlist is full")]
    TooManyEntries,
}

impl RelayEndpoint {
    /// 构造 Relay 端点。必须是 IP 回环地址，主机名 `localhost` 不被接受。
    pub fn new(host: &str, port: u16) -> Result<Self, PivotError> {
        if port == 0 {
            return Err(PivotError::InvalidPort);
        }
        let address = HostPort::new(host, port)?;
        if !address.host().is_loopback() {
            return Err(PivotError::RelayNotLoopback);
        }
        Ok(Self { address })
    }

    /// 主机。
    pub const fn host(&self) -> &Host {
        self.address.host()
    }

    /// 端口。
    pub const fn port(&self) -> u16 {
        self.address.port()
    }

    /// 精确地址。
    pub const fn host_port(&self) -> &HostPort {
        &self.address
    }
}

impl TargetEndpoint {
    /// 构造目标端点。
    pub fn new(host: &str, port: u16) -> Result<Self, PivotError> {
        if port == 0 {
            return Err(PivotError::InvalidPort);
        }
        Ok(Self {
            address: HostPort::new(host, port)?,
        })
    }

    /// 主机。
    pub const fn host(&self) -> &Host {
        self.address.host()
    }

    /// 端口。
    pub const fn port(&self) -> u16 {
        self.address.port()
    }

    /// 精确地址。
    pub const fn host_port(&self) -> &HostPort {
        &self.address
    }
}

/// 精确主机加端口白名单。没有通配符或端口范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PivotAllowlist {
    relays: Vec<HostPort>,
    targets: Vec<HostPort>,
}

impl PivotAllowlist {
    /// 空白名单。
    pub fn new() -> Self {
        Self::default()
    }

    /// 批准一个 IP 回环 Relay 端点。
    pub fn allow_relay(&mut self, address: HostPort) -> Result<(), PivotError> {
        if !address.host().is_loopback() {
            return Err(PivotError::RelayNotLoopback);
        }
        if self.relays.len() >= MAX_ALLOWLIST_ENTRIES {
            return Err(PivotError::TooManyEntries);
        }
        if !self.relays.contains(&address) {
            self.relays.push(address);
        }
        Ok(())
    }

    /// 批准一个精确目标。
    pub fn allow_target(&mut self, address: HostPort) -> Result<(), PivotError> {
        if self.targets.len() >= MAX_ALLOWLIST_ENTRIES {
            return Err(PivotError::TooManyEntries);
        }
        if !self.targets.contains(&address) {
            self.targets.push(address);
        }
        Ok(())
    }

    /// Relay 是否被批准。
    pub fn permits_relay(&self, address: &HostPort) -> bool {
        self.relays.contains(address)
    }

    /// 目标是否被批准。
    pub fn permits_target(&self, address: &HostPort) -> bool {
        self.targets.contains(address)
    }
}

/// Agent 转发模型。只有显式选择 Relay 模型才可能启用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AgentForwarding {
    /// 关闭。
    #[default]
    Disabled,
    /// 经 RustFlows Relay，且仍受目标白名单约束。
    RustFlowsRelay {
        /// 不扩大主路径的白名单。
        allowlist: PivotAllowlist,
    },
}

/// 经 RustFlows Relay 的 SSH 路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayPath {
    relay: RelayEndpoint,
    target: TargetEndpoint,
    allowlist: PivotAllowlist,
    agent_forwarding: AgentForwarding,
}

impl RelayPath {
    /// 构造路径并立即验证 Relay、目标和白名单。
    pub fn new(
        relay: RelayEndpoint,
        target: TargetEndpoint,
        allowlist: PivotAllowlist,
        agent_forwarding: AgentForwarding,
    ) -> Result<Self, PivotError> {
        let path = Self {
            relay,
            target,
            allowlist,
            agent_forwarding,
        };
        path.authorize_pivot()?;
        path.authorize_agent_forwarding()?;
        Ok(path)
    }

    /// Relay 端点。
    pub const fn relay(&self) -> &RelayEndpoint {
        &self.relay
    }

    /// 目标端点。
    pub const fn target(&self) -> &TargetEndpoint {
        &self.target
    }

    /// 主白名单。
    pub const fn allowlist(&self) -> &PivotAllowlist {
        &self.allowlist
    }

    /// Agent 转发模型。
    pub const fn agent_forwarding(&self) -> &AgentForwarding {
        &self.agent_forwarding
    }

    /// 重新验证主路径。
    pub fn authorize_pivot(&self) -> Result<(), PivotError> {
        if !self.allowlist.permits_relay(self.relay.host_port()) {
            return Err(PivotError::RelayNotAllowed);
        }
        if !self.allowlist.permits_target(self.target.host_port()) {
            return Err(PivotError::TargetNotAllowed);
        }
        Ok(())
    }

    /// 重新验证 Agent 转发白名单。未启用时总是成功。
    pub fn authorize_agent_forwarding(&self) -> Result<(), PivotError> {
        let AgentForwarding::RustFlowsRelay { allowlist } = &self.agent_forwarding else {
            return Ok(());
        };
        if !allowlist.permits_relay(self.relay.host_port()) {
            return Err(PivotError::RelayNotAllowed);
        }
        if !allowlist.permits_target(self.target.host_port()) {
            return Err(PivotError::TargetNotAllowed);
        }
        Ok(())
    }

    /// 返回启用指定 Agent 转发模型的新路径，并重新验证。
    pub fn with_agent_forwarding(
        self,
        agent_forwarding: AgentForwarding,
    ) -> Result<Self, PivotError> {
        Self::new(self.relay, self.target, self.allowlist, agent_forwarding)
    }
}

/// SSH 路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SshPath {
    /// 系统 OpenSSH 直连。
    #[default]
    Direct,
    /// 经 RustFlows Relay 或受限 Agent 转发。
    RustFlowsRelay(RelayPath),
}

impl SshPath {
    /// 是否直连。
    pub const fn is_direct(&self) -> bool {
        matches!(self, Self::Direct)
    }

    /// Relay 路径。
    pub const fn relay_path(&self) -> Option<&RelayPath> {
        match self {
            Self::Direct => None,
            Self::RustFlowsRelay(path) => Some(path),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_port(host: &str, port: u16) -> HostPort {
        HostPort::new(host, port).unwrap()
    }

    fn allowed(relay: &str, relay_port: u16, target: &str, target_port: u16) -> PivotAllowlist {
        let mut allowlist = PivotAllowlist::new();
        allowlist.allow_relay(host_port(relay, relay_port)).unwrap();
        allowlist
            .allow_target(host_port(target, target_port))
            .unwrap();
        allowlist
    }

    #[test]
    fn relay_must_be_ip_loopback() {
        assert!(RelayEndpoint::new("127.0.0.1", 0).is_err());
        assert!(RelayEndpoint::new("127.0.0.1", 2222).is_ok());
        assert!(RelayEndpoint::new("::1", 2222).is_ok());
        assert_eq!(
            RelayEndpoint::new("0.0.0.0", 2222),
            Err(PivotError::RelayNotLoopback)
        );
        assert_eq!(
            RelayEndpoint::new("192.0.2.10", 2222),
            Err(PivotError::RelayNotLoopback)
        );
        assert_eq!(
            RelayEndpoint::new("localhost", 2222),
            Err(PivotError::RelayNotLoopback)
        );
        assert_eq!(
            RelayEndpoint::new("relay.example.com", 22),
            Err(PivotError::RelayNotLoopback)
        );
    }

    #[test]
    fn exact_target_and_port_allowlist() {
        let allowlist = allowed("127.0.0.1", 2222, "server.example.com", 22);
        let relay = RelayEndpoint::new("127.0.0.1", 2222).unwrap();
        let target = TargetEndpoint::new("server.example.com", 22).unwrap();
        assert!(
            RelayPath::new(
                relay.clone(),
                target,
                allowlist.clone(),
                AgentForwarding::Disabled
            )
            .is_ok()
        );

        let wrong_port = TargetEndpoint::new("server.example.com", 2223).unwrap();
        assert_eq!(
            RelayPath::new(
                relay.clone(),
                wrong_port,
                allowlist.clone(),
                AgentForwarding::Disabled
            ),
            Err(PivotError::TargetNotAllowed)
        );
        let wrong_host = TargetEndpoint::new("other.example.com", 22).unwrap();
        assert_eq!(
            RelayPath::new(relay, wrong_host, allowlist, AgentForwarding::Disabled),
            Err(PivotError::TargetNotAllowed)
        );
    }

    #[test]
    fn relay_must_be_allowlisted_and_agent_cannot_broaden() {
        let mut allowlist = PivotAllowlist::new();
        allowlist
            .allow_target(host_port("server.example.com", 22))
            .unwrap();
        let relay = RelayEndpoint::new("127.0.0.1", 2222).unwrap();
        let target = TargetEndpoint::new("server.example.com", 22).unwrap();
        assert_eq!(
            RelayPath::new(
                relay.clone(),
                target.clone(),
                allowlist.clone(),
                AgentForwarding::Disabled
            ),
            Err(PivotError::RelayNotAllowed)
        );

        let path = RelayPath::new(
            relay.clone(),
            target.clone(),
            allowed("127.0.0.1", 2222, "server.example.com", 22),
            AgentForwarding::Disabled,
        )
        .unwrap();
        assert_eq!(path.agent_forwarding(), &AgentForwarding::Disabled);

        let narrow = allowed("127.0.0.1", 2222, "different.example.com", 22);
        assert_eq!(
            path.clone()
                .with_agent_forwarding(AgentForwarding::RustFlowsRelay { allowlist: narrow }),
            Err(PivotError::TargetNotAllowed)
        );
        let same = allowed("127.0.0.1", 2222, "server.example.com", 22);
        assert!(
            path.with_agent_forwarding(AgentForwarding::RustFlowsRelay { allowlist: same })
                .is_ok()
        );
    }

    #[test]
    fn allowlist_rejects_remote_relay_and_bounds_entries() {
        let mut allowlist = PivotAllowlist::new();
        assert_eq!(
            allowlist.allow_relay(host_port("10.0.0.1", 22)),
            Err(PivotError::RelayNotLoopback)
        );
        for port in 1..=(MAX_ALLOWLIST_ENTRIES as u16) {
            allowlist
                .allow_target(host_port("server.example.com", port))
                .unwrap();
        }
        assert_eq!(
            allowlist.allow_target(host_port("server.example.com", 65535)),
            Err(PivotError::TooManyEntries)
        );
        assert!(SshPath::Direct.is_direct());
        assert!(SshPath::Direct.relay_path().is_none());
    }
}
