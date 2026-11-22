//! 严格的主机名、IP 和 host:port 值对象。用于端点、信任库和对等点白名单。

use core::fmt;
use std::net::IpAddr;
use std::str::FromStr;

/// 已验证的主机。主机名被规范化为小写；IPv6 使用标准压缩表示。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Host(String);

/// 主机验证错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// 空主机。
    #[error("host must not be empty")]
    Empty,
    /// 过长。
    #[error("host is too long")]
    TooLong,
    /// 含禁止字符（空白、控制字符、通配符、路径分隔符等）。
    #[error("host contains forbidden characters")]
    Forbidden,
    /// 标签格式非法。
    #[error("invalid host label")]
    InvalidLabel,
    /// 看起来像 IP 但无法解析。
    #[error("invalid IP address")]
    InvalidIp,
}

impl Host {
    /// 解析并规范化主机。
    pub fn parse(input: &str) -> Result<Self, HostError> {
        let raw = if input.starts_with('[') && input.ends_with(']') && input.len() > 2 {
            &input[1..input.len() - 1]
        } else {
            input
        };
        if raw.is_empty() {
            return Err(HostError::Empty);
        }
        if raw.len() > 253 {
            return Err(HostError::TooLong);
        }
        if raw.contains(['*', '?', '!', ',', '|', '@', '/', '\\', '%']) {
            return Err(HostError::Forbidden);
        }
        if raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(HostError::Forbidden);
        }
        if raw.contains(':') {
            return match IpAddr::from_str(raw) {
                Ok(address @ IpAddr::V6(_)) => Ok(Self(address.to_string())),
                _ => Err(HostError::InvalidIp),
            };
        }
        if let Ok(address) = IpAddr::from_str(raw) {
            return Ok(Self(address.to_string()));
        }
        let name = raw.trim_end_matches('.').to_ascii_lowercase();
        if name.is_empty() {
            return Err(HostError::Empty);
        }
        let mut labels = 0;
        for label in name.split('.') {
            labels += 1;
            if label.is_empty() || label.len() > 63 {
                return Err(HostError::InvalidLabel);
            }
            let bytes = label.as_bytes();
            let first = bytes.first().copied().unwrap_or(b'-');
            let last = bytes.last().copied().unwrap_or(b'-');
            if (!first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric())
                && first != b'_'
                && last != b'_'
            {
                return Err(HostError::InvalidLabel);
            }
            if !bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err(HostError::Forbidden);
            }
        }
        if labels == 0 {
            return Err(HostError::InvalidLabel);
        }
        Ok(Self(name))
    }

    /// 规范化字符串。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 是否为 IPv6 字面量。
    pub fn is_ipv6(&self) -> bool {
        self.0
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_ipv6())
    }

    /// 是否为 IP 回环地址。主机名（包括 `localhost`）返回 false。
    pub fn is_loopback(&self) -> bool {
        self.0
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    }

    /// OpenSSH 目标中的主机部分；IPv6 加方括号。
    pub fn to_destination(&self) -> String {
        if self.is_ipv6() {
            format!("[{}]", self.0)
        } else {
            self.0.clone()
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 精确的主机和端口。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostPort {
    host: Host,
    port: u16,
}

/// 主机端口错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HostPortError {
    /// 主机非法。
    #[error(transparent)]
    Host(#[from] HostError),
    /// 端口为 0。
    #[error("port must be nonzero")]
    ZeroPort,
}

impl HostPort {
    /// 构造精确 host:port。
    pub fn new(host: &str, port: u16) -> Result<Self, HostPortError> {
        if port == 0 {
            return Err(HostPortError::ZeroPort);
        }
        Ok(Self {
            host: Host::parse(host)?,
            port,
        })
    }

    /// 主机。
    pub const fn host(&self) -> &Host {
        &self.host
    }

    /// 端口。
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// 是否为 IP 回环主机。
    pub fn is_loopback(&self) -> bool {
        self.host.is_loopback()
    }
}

impl fmt::Display for HostPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host.to_destination(), self.port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_hostnames_and_ips() {
        assert_eq!(
            Host::parse("Example.COM.").map(|h| h.as_str().to_string()),
            Ok("example.com".to_string())
        );
        assert_eq!(
            Host::parse("[::1]").map(|h| h.as_str().to_string()),
            Ok("::1".to_string())
        );
        assert_eq!(
            Host::parse("192.0.2.1").map(|h| h.as_str().to_string()),
            Ok("192.0.2.1".to_string())
        );
        assert!(Host::parse("127.0.0.1").is_ok_and(|h| h.is_loopback()));
        assert!(Host::parse("::1").is_ok_and(|h| h.is_loopback()));
        assert!(!Host::parse("localhost").is_ok_and(|h| h.is_loopback()));
        assert_eq!(
            Host::parse("::1").map(|h| h.to_destination()),
            Ok("[::1]".to_string())
        );
    }

    #[test]
    fn rejects_option_and_pattern_injection() {
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a\nb",
            "*",
            "?.example",
            "a,b",
            "a|b",
            "a@b",
            "a/b",
            "a\\\\b",
            "[::1",
            "host:22",
            "hello_world!",
        ] {
            assert!(Host::parse(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(Host::parse("_service._tcp.example.com").is_ok());
        assert!(Host::parse(&"a".repeat(64)).is_err());
    }

    #[test]
    fn host_port_is_exact() {
        let a = HostPort::new("Example.com", 22).unwrap();
        let b = HostPort::new("example.com", 22).unwrap();
        let c = HostPort::new("example.com", 2222).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(HostPort::new("::1", 22).unwrap().to_string(), "[::1]:22");
        assert_eq!(
            HostPort::new("example.com", 0),
            Err(HostPortError::ZeroPort)
        );
    }
}
