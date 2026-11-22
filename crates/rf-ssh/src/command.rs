//! 安全的 OpenSSH 参数数组构造器。只生成 `program + argv`，从不生成 shell 字符串。
//!
//! 固定启用严格主机密钥检查、禁用 ProxyCommand 和通用端口转发。密码、私钥内容
//! 和 agent 密钥材料从不进入 argv；密码交互由 OpenSSH 自己从控制终端读取。

use crate::endpoint::{AuthMethod, ConfigError, SshConfig, validate_path};
use crate::path::SshPath;

/// 生成的 OpenSSH 命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSshCommand {
    program: String,
    args: Vec<String>,
}

/// 命令构造错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// Relay 路径必须由 RustFlows 传输层承载，不能用系统 ssh 参数模拟。
    #[error("relay paths require the RustFlows transport, not a system ssh argument list")]
    RelayRequiresRustFlowsTransport,
    /// 参数过多。
    #[error("too many ssh arguments")]
    TooManyArguments,
    /// 生成的参数含控制字符。
    #[error("generated argument contains control characters")]
    InvalidArgument,
    /// 路径配置非法。
    #[error(transparent)]
    Config(#[from] ConfigError),
}

const MAX_ARGUMENTS: usize = 128;

impl OpenSshCommand {
    /// 构造直连命令。Relay 路径返回错误。
    pub fn build(config: &SshConfig, path: &SshPath) -> Result<Self, CommandError> {
        if path.relay_path().is_some() {
            return Err(CommandError::RelayRequiresRustFlowsTransport);
        }
        let endpoint = config.endpoint();
        let mut args: Vec<String> = Vec::with_capacity(32);
        args.push("-p".to_string());
        args.push(endpoint.port().to_string());
        args.push("-l".to_string());
        args.push(endpoint.user().to_string());

        // 绝不使用 no 或 accept-new：未知主机要么失败，要么由用户在终端中核对指纹确认。
        push_option(
            &mut args,
            if config.confirms_unknown_host_key() {
                "StrictHostKeyChecking=ask"
            } else {
                "StrictHostKeyChecking=yes"
            },
        );
        push_option(&mut args, "UpdateHostKeys=no");
        push_option(&mut args, "ProxyCommand=none");
        push_option(&mut args, "ClearAllForwardings=yes");
        push_option(&mut args, "PermitLocalCommand=no");
        push_option(&mut args, "RequestTTY=force");
        push_option(
            &mut args,
            if config.forwarding().agent {
                "ForwardAgent=yes"
            } else {
                "ForwardAgent=no"
            },
        );
        push_option(
            &mut args,
            if config.forwarding().x11 {
                "ForwardX11=yes"
            } else {
                "ForwardX11=no"
            },
        );
        push_option(&mut args, "ForwardX11Trusted=no");
        if let Some(seconds) = config.connect_timeout_secs() {
            push_option(&mut args, &format!("ConnectTimeout={seconds}"));
        }
        if let Some(path) = config.known_hosts_file() {
            validate_path(path)?;
            let text = path.to_str().ok_or(ConfigError::InvalidPath)?;
            push_option(&mut args, &format!("UserKnownHostsFile={text}"));
        }
        match config.auth() {
            AuthMethod::PublicKey { identity_file } => {
                push_option(&mut args, "PreferredAuthentications=publickey");
                if let Some(path) = identity_file {
                    validate_path(path)?;
                    args.push("-i".to_string());
                    args.push(path.to_str().ok_or(ConfigError::InvalidPath)?.to_string());
                    push_option(&mut args, "IdentitiesOnly=yes");
                }
            }
            AuthMethod::KeyboardInteractive => {
                push_option(&mut args, "PreferredAuthentications=keyboard-interactive");
                push_option(&mut args, "PubkeyAuthentication=no");
                push_option(&mut args, "PasswordAuthentication=no");
            }
            AuthMethod::Password => {
                push_option(
                    &mut args,
                    "PreferredAuthentications=password,keyboard-interactive",
                );
                push_option(&mut args, "PubkeyAuthentication=no");
                push_option(&mut args, "NumberOfPasswordPrompts=1");
            }
            AuthMethod::Auto => {}
        }
        args.push("--".to_string());
        args.push(endpoint.destination());
        if args.len() > MAX_ARGUMENTS {
            return Err(CommandError::TooManyArguments);
        }
        for argument in &args {
            if argument.is_empty() || argument.chars().any(|ch| ch.is_control() || ch == '\u{7f}') {
                return Err(CommandError::InvalidArgument);
            }
        }
        Ok(Self {
            program: "ssh".to_string(),
            args,
        })
    }

    /// 直连命令便捷构造。
    pub fn direct(config: &SshConfig) -> Result<Self, CommandError> {
        Self::build(config, &SshPath::Direct)
    }

    /// 程序名。
    pub fn program(&self) -> &str {
        &self.program
    }

    /// 参数数组。
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// 拆分程序与参数。
    pub fn into_parts(self) -> (String, Vec<String>) {
        (self.program, self.args)
    }

    /// 目标 (argv 最后一项)。
    pub fn destination_arg(&self) -> Option<&str> {
        self.args.last().map(String::as_str)
    }
}

fn push_option(args: &mut Vec<String>, value: &str) {
    args.push("-o".to_string());
    args.push(value.to_string());
}

#[cfg(test)]
mod auto_and_confirm_tests {
    use super::*;
    use crate::{SshEndpoint, SshPath};

    #[test]
    fn auto_auth_and_host_key_confirmation() {
        let endpoint = SshEndpoint::new("alice", "example.com", 22).unwrap();
        let config = SshConfig::new(endpoint.clone(), AuthMethod::Auto).unwrap();
        let strict = OpenSshCommand::build(&config, &SshPath::Direct).unwrap();
        assert!(
            strict
                .args()
                .iter()
                .any(|a| a == "StrictHostKeyChecking=yes")
        );
        assert!(
            !strict
                .args()
                .iter()
                .any(|a| a.starts_with("PreferredAuthentications"))
        );

        let ask = OpenSshCommand::build(
            &config.with_unknown_host_key_confirmation(true),
            &SshPath::Direct,
        )
        .unwrap();
        assert!(ask.args().iter().any(|a| a == "StrictHostKeyChecking=ask"));
        assert!(
            !ask.args()
                .iter()
                .any(|a| a.contains("accept-new") || a == "StrictHostKeyChecking=no")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::{AuthMethod, ForwardingPolicy, SshConfig, SshEndpoint};
    use crate::path::{
        AgentForwarding, PivotAllowlist, RelayEndpoint, RelayPath, SshPath, TargetEndpoint,
    };
    use std::path::PathBuf;

    fn config() -> SshConfig {
        SshConfig::new(
            SshEndpoint::new("alice", "Example.com", 2222).unwrap(),
            AuthMethod::PublicKey {
                identity_file: Some(PathBuf::from("/home/alice/.ssh/id_ed25519")),
            },
        )
        .unwrap()
    }

    #[test]
    fn direct_command_is_argv_only_and_has_no_weak_options() {
        let command = OpenSshCommand::direct(&config()).unwrap();
        assert_eq!(command.program(), "ssh");
        assert_eq!(command.destination_arg(), Some("alice@example.com"));
        assert!(command.args().windows(2).any(|pair| pair == ["-p", "2222"]));
        assert!(
            command
                .args()
                .windows(2)
                .any(|pair| pair == ["-l", "alice"])
        );
        assert!(
            command
                .args()
                .windows(2)
                .any(|pair| pair == ["-i", "/home/alice/.ssh/id_ed25519"])
        );
        assert!(
            command
                .args()
                .contains(&"StrictHostKeyChecking=yes".to_string())
        );
        assert!(
            !command
                .args()
                .iter()
                .any(|arg| arg.contains("StrictHostKeyChecking=no"))
        );
        assert!(
            !command
                .args()
                .iter()
                .any(|arg| arg.contains("ProxyCommand=") && arg != "ProxyCommand=none")
        );
        assert!(command.args().contains(&"ProxyCommand=none".to_string()));
        assert!(
            command
                .args()
                .contains(&"ClearAllForwardings=yes".to_string())
        );
        assert!(command.args().contains(&"ForwardAgent=no".to_string()));
        assert!(command.args().contains(&"ForwardX11=no".to_string()));
        assert!(!command.args().contains(&"-A".to_string()));
        assert!(!command.args().iter().any(|arg| arg.contains('\n')));
        assert_eq!(command.args()[command.args().len() - 2], "--");
    }

    #[test]
    fn forwarding_and_timeout_are_explicit() {
        let config = config()
            .with_forwarding(ForwardingPolicy {
                agent: true,
                x11: true,
            })
            .with_connect_timeout(15)
            .unwrap()
            .with_known_hosts_file(PathBuf::from("/tmp/known_hosts"))
            .unwrap();
        let command = OpenSshCommand::direct(&config).unwrap();
        assert!(command.args().contains(&"ForwardAgent=yes".to_string()));
        assert!(command.args().contains(&"ForwardX11=yes".to_string()));
        assert!(command.args().contains(&"ConnectTimeout=15".to_string()));
        assert!(
            command
                .args()
                .contains(&"UserKnownHostsFile=/tmp/known_hosts".to_string())
        );
    }

    #[test]
    fn password_and_keyboard_interactive_never_receive_secrets() {
        let password_config = SshConfig::new(
            SshEndpoint::new("alice", "example.com", 22).unwrap(),
            AuthMethod::Password,
        )
        .unwrap();
        let command = OpenSshCommand::direct(&password_config).unwrap();
        assert!(
            command
                .args()
                .contains(&"PreferredAuthentications=password,keyboard-interactive".to_string())
        );
        assert!(
            command
                .args()
                .contains(&"NumberOfPasswordPrompts=1".to_string())
        );
        assert!(!command.args().iter().any(|arg| arg.contains("hunter2")));

        let kbd_config = SshConfig::new(
            SshEndpoint::new("alice", "example.com", 22).unwrap(),
            AuthMethod::KeyboardInteractive,
        )
        .unwrap();
        let command = OpenSshCommand::direct(&kbd_config).unwrap();
        assert!(
            command
                .args()
                .contains(&"PreferredAuthentications=keyboard-interactive".to_string())
        );
    }

    #[test]
    fn relay_path_is_not_turned_into_system_ssh_arguments() {
        let mut allowlist = PivotAllowlist::new();
        allowlist
            .allow_relay(crate::host::HostPort::new("127.0.0.1", 2222).unwrap())
            .unwrap();
        allowlist
            .allow_target(crate::host::HostPort::new("example.com", 2222).unwrap())
            .unwrap();
        let relay = RelayEndpoint::new("127.0.0.1", 2222).unwrap();
        let target = TargetEndpoint::new("example.com", 2222).unwrap();
        let path = RelayPath::new(relay, target, allowlist, AgentForwarding::Disabled).unwrap();
        assert_eq!(
            OpenSshCommand::build(&config(), &SshPath::RustFlowsRelay(path)),
            Err(CommandError::RelayRequiresRustFlowsTransport)
        );
    }
}
