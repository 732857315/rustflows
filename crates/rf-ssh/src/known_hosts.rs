//! 精确匹配的 known_hosts 风格信任库。
//!
//! 匹配键是规范化主机名加端口。不支持通配符、哈希主机名或证书授权行；
//! 未知道或变化的主机密钥都要求显式管理员操作，绝无自动接受。

use core::fmt;
use std::collections::BTreeMap;

use crate::host::HostPort;

/// 默认最多保存的主机数。
pub const DEFAULT_MAX_HOSTS: usize = 4096;
/// 默认每个主机最多保存的密钥数。
pub const DEFAULT_MAX_KEYS_PER_HOST: usize = 8;
/// 硬上限。
pub const HARD_MAX_HOSTS: usize = 65_536;
/// 硬上限。
pub const HARD_MAX_KEYS_PER_HOST: usize = 64;
/// 主机公钥最大字节数。
pub const MAX_HOST_KEY_BYTES: usize = 16_384;

/// 支持的 SSH 主机密钥类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HostKeyType {
    /// Ed25519。
    Ed25519,
    /// ECDSA P-256。
    EcdsaP256,
    /// ECDSA P-384。
    EcdsaP384,
    /// ECDSA P-521。
    EcdsaP521,
    /// RSA。
    Rsa,
}

impl HostKeyType {
    /// 稳定名称。
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ed25519 => "ssh-ed25519",
            Self::EcdsaP256 => "ecdsa-sha2-nistp256",
            Self::EcdsaP384 => "ecdsa-sha2-nistp384",
            Self::EcdsaP521 => "ecdsa-sha2-nistp521",
            Self::Rsa => "ssh-rsa",
        }
    }
}

/// 已知主机密钥。
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HostKey {
    key_type: HostKeyType,
    public_key: Vec<u8>,
}

impl fmt::Debug for HostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostKey")
            .field("key_type", &self.key_type)
            .field("bytes", &self.public_key.len())
            .finish()
    }
}

/// 主机密钥错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HostKeyError {
    /// 空公钥。
    #[error("host key must not be empty")]
    Empty,
    /// 过长。
    #[error("host key exceeds maximum size")]
    TooLong,
}

impl HostKey {
    /// 构造公钥。这里只保存公开字节，不进行密码学验证。
    pub fn new(key_type: HostKeyType, public_key: Vec<u8>) -> Result<Self, HostKeyError> {
        if public_key.is_empty() {
            return Err(HostKeyError::Empty);
        }
        if public_key.len() > MAX_HOST_KEY_BYTES {
            return Err(HostKeyError::TooLong);
        }
        Ok(Self {
            key_type,
            public_key,
        })
    }

    /// 类型。
    pub const fn key_type(&self) -> HostKeyType {
        self.key_type
    }

    /// 公开字节。
    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    /// 安全展示标识，不含密钥内容。
    pub fn identifier(&self) -> String {
        format!("{} ({} bytes)", self.key_type.name(), self.public_key.len())
    }
}

/// 信任判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyVerdict {
    /// 精确密钥已信任。
    Trusted,
    /// 主机没有任何已知密钥。
    Unknown,
    /// 主机已知，但该密钥不同。
    Changed,
}

/// 拒绝原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HostKeyRejection {
    /// 未知主机。
    #[error("host key is unknown")]
    Unknown,
    /// 密钥发生变化。
    #[error("host key changed")]
    Changed,
}

/// 信任库错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TrustStoreError {
    /// 主机条目达到上限。
    #[error("trust store host limit reached")]
    TooManyHosts,
    /// 该主机的密钥达到上限。
    #[error("host key limit reached")]
    TooManyKeys,
}

/// 有界信任库。
#[derive(Debug, Clone)]
pub struct TrustStore {
    entries: BTreeMap<HostPort, Vec<HostKey>>,
    max_hosts: usize,
    max_keys_per_host: usize,
}

impl Default for TrustStore {
    fn default() -> Self {
        Self::with_limits(DEFAULT_MAX_HOSTS, DEFAULT_MAX_KEYS_PER_HOST)
    }
}

impl TrustStore {
    /// 以默认上限创建空信任库。
    pub fn new() -> Self {
        Self::default()
    }

    /// 以指定上限创建空信任库，上限会被夹到硬上限。
    pub fn with_limits(max_hosts: usize, max_keys_per_host: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_hosts: max_hosts.clamp(1, HARD_MAX_HOSTS),
            max_keys_per_host: max_keys_per_host.clamp(1, HARD_MAX_KEYS_PER_HOST),
        }
    }

    /// 添加精确的主机密钥。重复添加返回 false。
    pub fn add(&mut self, host: HostPort, key: HostKey) -> Result<bool, TrustStoreError> {
        if !self.entries.contains_key(&host) && self.entries.len() >= self.max_hosts {
            return Err(TrustStoreError::TooManyHosts);
        }
        let keys = self.entries.entry(host).or_default();
        if keys.contains(&key) {
            return Ok(false);
        }
        if keys.len() >= self.max_keys_per_host {
            return Err(TrustStoreError::TooManyKeys);
        }
        keys.push(key);
        Ok(true)
    }

    /// 精确检查主机和密钥。没有匹配时区分 Unknown 与 Changed。
    pub fn check(&self, host: &HostPort, presented: &HostKey) -> HostKeyVerdict {
        match self.entries.get(host) {
            Some(keys) if !keys.is_empty() => {
                if keys.contains(presented) {
                    HostKeyVerdict::Trusted
                } else {
                    HostKeyVerdict::Changed
                }
            }
            _ => HostKeyVerdict::Unknown,
        }
    }

    /// 检查并在未知或变化时返回拒绝。
    pub fn authorize(&self, host: &HostPort, presented: &HostKey) -> Result<(), HostKeyRejection> {
        match self.check(host, presented) {
            HostKeyVerdict::Trusted => Ok(()),
            HostKeyVerdict::Unknown => Err(HostKeyRejection::Unknown),
            HostKeyVerdict::Changed => Err(HostKeyRejection::Changed),
        }
    }

    /// 该主机的全部已知密钥。
    pub fn trusted_keys(&self, host: &HostPort) -> &[HostKey] {
        self.entries.get(host).map_or(&[], Vec::as_slice)
    }

    /// 移除一个精确密钥。
    pub fn remove(&mut self, host: &HostPort, key: &HostKey) -> bool {
        let (changed, empty) = match self.entries.get_mut(host) {
            None => (false, false),
            Some(keys) => {
                let before = keys.len();
                keys.retain(|known| known != key);
                (keys.len() != before, keys.is_empty())
            }
        };
        if empty {
            self.entries.remove(host);
        }
        changed
    }

    /// 忘记主机的全部密钥。
    pub fn forget_host(&mut self, host: &HostPort) -> bool {
        self.entries.remove(host).is_some()
    }

    /// 主机数。
    pub fn host_count(&self) -> usize {
        self.entries.len()
    }

    /// 清空。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> HostKey {
        HostKey::new(HostKeyType::Ed25519, vec![byte; 32]).unwrap()
    }

    #[test]
    fn exact_host_port_and_key_matching() {
        let mut store = TrustStore::new();
        let host = HostPort::new("Example.com", 22).unwrap();
        assert_eq!(store.check(&host, &key(1)), HostKeyVerdict::Unknown);
        assert!(store.add(host.clone(), key(1)).unwrap());
        assert!(!store.add(host.clone(), key(1)).unwrap());
        assert_eq!(store.check(&host, &key(1)), HostKeyVerdict::Trusted);
        assert_eq!(store.check(&host, &key(2)), HostKeyVerdict::Changed);
        assert_eq!(
            store.check(&HostPort::new("example.com", 2222).unwrap(), &key(1)),
            HostKeyVerdict::Unknown
        );
        assert_eq!(
            store.check(&HostPort::new("other.example.com", 22).unwrap(), &key(1)),
            HostKeyVerdict::Unknown
        );
    }

    #[test]
    fn authorize_never_auto_accepts() {
        let mut store = TrustStore::new();
        let host = HostPort::new("example.com", 22).unwrap();
        assert_eq!(
            store.authorize(&host, &key(1)),
            Err(HostKeyRejection::Unknown)
        );
        store.add(host.clone(), key(1)).unwrap();
        assert_eq!(
            store.authorize(&host, &key(2)),
            Err(HostKeyRejection::Changed)
        );
        assert_eq!(store.authorize(&host, &key(1)), Ok(()));
    }

    #[test]
    fn limits_and_removal() {
        let mut store = TrustStore::with_limits(1, 1);
        let host = HostPort::new("a.example", 22).unwrap();
        assert!(store.add(host.clone(), key(1)).unwrap());
        assert_eq!(
            store.add(host.clone(), key(2)),
            Err(TrustStoreError::TooManyKeys)
        );
        let other = HostPort::new("b.example", 22).unwrap();
        assert_eq!(
            store.add(other.clone(), key(1)),
            Err(TrustStoreError::TooManyHosts)
        );
        assert!(store.remove(&host, &key(1)));
        assert_eq!(store.check(&host, &key(1)), HostKeyVerdict::Unknown);
        assert!(store.add(other, key(1)).is_ok());
        assert!(store.forget_host(&HostPort::new("b.example", 22).unwrap()));
        assert_eq!(store.host_count(), 0);
    }

    #[test]
    fn debug_does_not_dump_key_bytes() {
        let text = format!("{:?}", key(7));
        assert!(text.contains("bytes: 32"));
        assert!(!text.contains("[7, 7"));
    }
}
