//! 本机记住的设备。
//!
//! - 控制端：首次只输入地址连接，双方核对验证码并获得同意后，记住“主机 → 对方公钥指纹”。
//!   同一台设备的各项服务（键鼠共享、远程桌面）使用同一个设备身份，因此按主机记录，不含端口。
//!   以后连接同一地址时自动核对指纹；指纹变化时拒绝连接，需要用户点“重新验证”再次核对验证码，
//!   不会静默信任新的身份。
//! - 被控端：记住曾经允许过的控制端指纹，只用于在同意请求中标明“曾允许过 / 新设备”，
//!   每次仍需本机同意。
//!
//! 文件为纯文本，每行一条，写入时先写临时文件再改名。

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use rf_link::Fingerprint;

fn hex(fp: Fingerprint) -> String {
    fp.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// 地址中的主机部分（去掉端口）。
pub fn host_of(addr: &str) -> &str {
    match addr.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            if host.starts_with('[') || !host.contains(':') {
                host
            } else {
                addr
            }
        }
        _ => addr,
    }
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// 控制端：地址 → 对方指纹。
#[derive(Debug, Default)]
pub struct KnownPeers {
    path: PathBuf,
    map: BTreeMap<String, Fingerprint>,
}

impl KnownPeers {
    /// 读取记录。
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (addr, fp) = line.split_once('\t')?;
                Some((addr.to_owned(), Fingerprint::parse(fp).ok()?))
            })
            .collect();
        Self { path, map }
    }

    /// 记住的指纹。`addr` 可以带端口。
    pub fn get(&self, addr: &str) -> Option<Fingerprint> {
        self.map.get(host_of(addr)).copied()
    }

    /// 记住该主机上的设备。
    pub fn remember(&mut self, addr: &str, fp: Fingerprint) -> io::Result<()> {
        let host = host_of(addr);
        if self.map.get(host) == Some(&fp) {
            return Ok(());
        }
        self.map.insert(host.to_owned(), fp);
        let text: String = self
            .map
            .iter()
            .map(|(a, f)| format!("{a}\t{}\n", hex(*f)))
            .collect();
        write_atomic(&self.path, &text)
    }
}

/// 被控端：曾经允许过的控制端。
#[derive(Debug, Default)]
pub struct AllowedControllers {
    path: PathBuf,
    set: BTreeSet<[u8; 32]>,
}

impl AllowedControllers {
    /// 读取记录。
    pub fn load(path: PathBuf) -> Self {
        let set = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| Fingerprint::parse(line).ok())
            .map(|fp| *fp.as_bytes())
            .collect();
        Self { path, set }
    }

    /// 是否曾经允许过。
    pub fn contains(&self, fp: Fingerprint) -> bool {
        self.set.contains(fp.as_bytes())
    }

    /// 记住允许过的控制端。
    pub fn insert(&mut self, fp: Fingerprint) -> io::Result<()> {
        if !self.set.insert(*fp.as_bytes()) {
            return Ok(());
        }
        let text: String = self
            .set
            .iter()
            .map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<String>() + "\n")
            .collect();
        write_atomic(&self.path, &text)
    }
}

#[cfg(test)]
mod tests {
    use rf_link::Identity;

    use super::*;

    #[test]
    fn peers_and_allowed_persist() {
        let dir = std::env::temp_dir().join(format!("rf-session-trust-{}", std::process::id()));
        let a = Identity::generate().unwrap().fingerprint();
        let b = Identity::generate().unwrap().fingerprint();
        let mut peers = KnownPeers::load(dir.join("peers.txt"));
        peers.remember("192.168.1.20:47801", a).unwrap();
        let peers = KnownPeers::load(dir.join("peers.txt"));
        assert_eq!(peers.get("192.168.1.20:47801"), Some(a));
        assert_eq!(
            peers.get("192.168.1.20:47802"),
            Some(a),
            "同一主机的其他服务"
        );
        assert_eq!(peers.get("192.168.1.21:47801"), None);
        assert_eq!(host_of("[fe80::1]:47801"), "[fe80::1]");
        assert_eq!(host_of("fe80::1"), "fe80::1");
        assert_eq!(host_of("mac.local"), "mac.local");

        let mut allowed = AllowedControllers::load(dir.join("allowed.txt"));
        allowed.insert(b).unwrap();
        let allowed = AllowedControllers::load(dir.join("allowed.txt"));
        assert!(allowed.contains(b) && !allowed.contains(a));
        let _ = std::fs::remove_dir_all(dir);
    }
}
