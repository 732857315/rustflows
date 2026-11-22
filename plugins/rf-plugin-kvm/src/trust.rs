//! 本机记住的设备。
//!
//! - 控制端：首次只输入地址连接，双方核对验证码并获得同意后，记住“地址 → 对方公钥指纹”。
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
pub(crate) struct KnownPeers {
    path: PathBuf,
    map: BTreeMap<String, Fingerprint>,
}

impl KnownPeers {
    pub(crate) fn load(path: PathBuf) -> Self {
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

    pub(crate) fn get(&self, addr: &str) -> Option<Fingerprint> {
        self.map.get(addr).copied()
    }

    pub(crate) fn remember(&mut self, addr: &str, fp: Fingerprint) -> io::Result<()> {
        if self.map.get(addr) == Some(&fp) {
            return Ok(());
        }
        self.map.insert(addr.to_owned(), fp);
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
pub(crate) struct AllowedControllers {
    path: PathBuf,
    set: BTreeSet<[u8; 32]>,
}

impl AllowedControllers {
    pub(crate) fn load(path: PathBuf) -> Self {
        let set = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| Fingerprint::parse(line).ok())
            .map(|fp| *fp.as_bytes())
            .collect();
        Self { path, set }
    }

    pub(crate) fn contains(&self, fp: Fingerprint) -> bool {
        self.set.contains(fp.as_bytes())
    }

    pub(crate) fn insert(&mut self, fp: Fingerprint) -> io::Result<()> {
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
        let dir = std::env::temp_dir().join(format!("rf-kvm-trust-{}", std::process::id()));
        let a = Identity::generate().unwrap().fingerprint();
        let b = Identity::generate().unwrap().fingerprint();
        let mut peers = KnownPeers::load(dir.join("peers.txt"));
        peers.remember("192.168.1.20:47801", a).unwrap();
        let peers = KnownPeers::load(dir.join("peers.txt"));
        assert_eq!(peers.get("192.168.1.20:47801"), Some(a));
        assert_eq!(peers.get("192.168.1.21:47801"), None);

        let mut allowed = AllowedControllers::load(dir.join("allowed.txt"));
        allowed.insert(b).unwrap();
        let allowed = AllowedControllers::load(dir.join("allowed.txt"));
        assert!(allowed.contains(b) && !allowed.contains(a));
        let _ = std::fs::remove_dir_all(dir);
    }
}
