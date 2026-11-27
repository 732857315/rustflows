//! 本机的会话偏好（`data_dir/devices/prefs.txt`，每行 `键=0|1`）。

use std::io;
use std::path::{Path, PathBuf};

/// 会话偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefs {
    /// 在会话中同步剪贴板。
    pub clipboard: bool,
    /// 允许接收对方发来的文件。
    pub receive_files: bool,
    /// 控制另一种系统（Mac 与 Windows/Linux 之间）时互换 Ctrl 与 Command。
    pub swap_shortcut_keys: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            clipboard: true,
            receive_files: true,
            swap_shortcut_keys: true,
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
            let on = v.trim() == "1";
            match k.trim() {
                "clipboard" => p.clipboard = on,
                "receive_files" => p.receive_files = on,
                "swap_shortcut_keys" => p.swap_shortcut_keys = on,
                _ => {}
            }
        }
        p
    }

    /// 保存。
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let b = |v: bool| if v { 1 } else { 0 };
        std::fs::write(
            path,
            format!(
                "clipboard={}\nreceive_files={}\nswap_shortcut_keys={}\n",
                b(self.clipboard),
                b(self.receive_files),
                b(self.swap_shortcut_keys)
            ),
        )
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
        };
        p.save(&path).unwrap();
        assert_eq!(Prefs::load(&path), p);
        let _ = std::fs::remove_dir_all(dir);
    }
}
