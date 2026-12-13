//! 本机的会话偏好（`data_dir/devices/prefs.txt`，每行 `键=值`）。

use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// 会话偏好。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// 在会话中同步剪贴板。
    pub clipboard: bool,
    /// 允许接收对方发来的文件。
    pub receive_files: bool,
    /// 控制另一种系统（Mac 与 Windows/Linux 之间）时互换 Ctrl 与 Command。
    pub swap_shortcut_keys: bool,
    /// 可选的密文中继服务器地址（例如 `relay.example.com:47800`）。
    pub relay: String,
    /// 可选的中继访问口令（仅保存在本机，权限 0600，不上传到 Git）。
    pub relay_token: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            clipboard: true,
            receive_files: true,
            swap_shortcut_keys: true,
            relay: String::new(),
            relay_token: String::new(),
        }
    }
}

/// 偏好文件的位置。
pub fn prefs_path(data_dir: &Path) -> PathBuf {
    data_dir.join("devices").join("prefs.txt")
}

impl Prefs {
    /// 读取；文件不存在或某项缺失时使用默认值。
    pub fn load(path: &Path) -> Self {
        let mut p = Self::default();
        for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let val = v.trim();
            match k.trim() {
                "clipboard" => p.clipboard = val == "1",
                "receive_files" => p.receive_files = val == "1",
                "swap_shortcut_keys" => p.swap_shortcut_keys = val == "1",
                "relay" => p.relay = val.to_owned(),
                "relay_token" => p.relay_token = val.to_owned(),
                _ => {}
            }
        }
        p
    }

    /// 去除空白后的中继地址；为空时返回 None。
    pub fn relay_addr(&self) -> Option<String> {
        let s = self.relay.trim();
        if s.is_empty() {
            return None;
        }
        crate::normalize_addr(s, rf_link::DEFAULT_RELAY_PORT)
    }

    /// 去除空白后的中继访问口令；为空时返回 None。
    pub fn relay_secret(&self) -> Option<String> {
        let s = self.relay_token.trim();
        (!s.is_empty()).then(|| s.to_owned())
    }

    /// 保存（Unix 上权限 0600，防止本机其他用户读取中继口令）。
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let b = |v: bool| if v { 1 } else { 0 };
        let clean = |s: &str| s.replace(['\r', '\n'], "");
        let content = format!(
            "clipboard={}\nreceive_files={}\nswap_shortcut_keys={}\nrelay={}\nrelay_token={}\n",
            b(self.clipboard),
            b(self.receive_files),
            b(self.swap_shortcut_keys),
            clean(&self.relay),
            clean(&self.relay_token),
        );
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(path)?;
        file.write_all(content.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rf-prefs-{}", std::process::id()));
        let path = prefs_path(&dir);
        assert_eq!(Prefs::load(&path), Prefs::default());
        let p = Prefs {
            clipboard: false,
            receive_files: true,
            swap_shortcut_keys: false,
            relay: "relay.example.com".to_owned(),
            relay_token: "s3cr3t".to_owned(),
        };
        p.save(&path).unwrap();
        let loaded = Prefs::load(&path);
        assert_eq!(loaded, p);
        assert_eq!(
            loaded.relay_addr().as_deref(),
            Some("relay.example.com:47800")
        );
        assert_eq!(loaded.relay_secret().as_deref(), Some("s3cr3t"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
