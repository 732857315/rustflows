//! 剪贴板与文件插件（README §1、§10.2）。
//!
//! 剪贴板同步与文件传输发生在键鼠共享和远程桌面的会话中（引擎在 rf-session，校验在 rf-transfer）。
//! 本插件提供这两项在本机的开关：是否在会话中同步剪贴板、是否接收对方发来的文件。
//! 被控端每次授予能力时读取这些开关，关闭后对应的能力不再授予。

use std::path::PathBuf;

use rf_plugin::{ActionId, Capability, CapabilitySet, Manifest, Maturity, Plugin, View};
use rf_session::{Prefs, downloads_dir, prefs_path};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.transfer",
    name: "剪贴板与文件",
    summary: "连接中两台设备之间直接复制粘贴；把文件拖进窗口即可发给对方。按方向单独授权。",
    maturity: Maturity::Ready,
    capabilities: CapabilitySet::EMPTY
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn)
        .with(Capability::FileOut),
    platforms: rf_plugin::ALL_PLATFORMS,
};

const TOGGLE_CLIPBOARD: ActionId = ActionId("transfer-clipboard");
const TOGGLE_FILES: ActionId = ActionId("transfer-files");

struct Transfer {
    data_dir: PathBuf,
    message: Option<String>,
}

/// 创建插件。偏好保存在 `data_dir/devices/prefs.txt`。
pub fn plugin(data_dir: PathBuf) -> Box<dyn Plugin> {
    Box::new(Transfer {
        data_dir,
        message: None,
    })
}

impl Plugin for Transfer {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn settings(&mut self) -> Option<(String, View)> {
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let dir = downloads_dir(&self.data_dir);
        let mut view = View::new()
            .toggle(
                "连接时同步剪贴板",
                "在一台设备上复制，另一台可以直接粘贴",
                prefs.clipboard,
                TOGGLE_CLIPBOARD,
            )
            .toggle(
                "允许接收文件",
                format!("对方拖入窗口的文件保存到 {}", dir.display()),
                prefs.receive_files,
                TOGGLE_FILES,
            );
        if let Some(m) = &self.message {
            view = view.text(m.clone());
        }
        Some(("剪贴板与文件".to_owned(), view))
    }

    fn settings_act(&mut self, action: ActionId) {
        let path = prefs_path(&self.data_dir);
        let mut prefs = Prefs::load(&path);
        match action {
            TOGGLE_CLIPBOARD => prefs.clipboard = !prefs.clipboard,
            TOGGLE_FILES => prefs.receive_files = !prefs.receive_files,
            _ => return,
        }
        self.message = prefs
            .save(&path)
            .err()
            .map(|e| format!("无法保存设置：{e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_persist_preferences() {
        let dir = std::env::temp_dir().join(format!("rf-transfer-plugin-{}", std::process::id()));
        let mut p = plugin(dir.clone());
        assert!(p.pages().is_empty());
        let (_, v) = p.settings().unwrap();
        assert_eq!(v.actions(), vec![TOGGLE_CLIPBOARD, TOGGLE_FILES]);
        p.settings_act(TOGGLE_CLIPBOARD);
        assert_eq!(
            Prefs::load(&prefs_path(&dir)),
            Prefs {
                clipboard: false,
                receive_files: true
            }
        );
        p.settings_act(TOGGLE_FILES);
        assert!(!Prefs::load(&prefs_path(&dir)).receive_files);
        let _ = std::fs::remove_dir_all(dir);
    }
}
