//! 本机的会话偏好（`data_dir/devices/prefs.txt`，每行 `键=值`）。

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::{CapsLockMode, KeymapConfig, KeymapProfile, LocalKeyStyle};

/// 会话偏好。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefs {
    /// 在会话中同步剪贴板。
    pub clipboard: bool,
    /// 允许接收对方发来的文件。
    pub receive_files: bool,
    /// 控制另一种系统（Mac 与 Windows/Linux 之间）时互换 Ctrl 与 Command（兼容旧版开关，与 `keymap.profile` 联动）。
    pub swap_shortcut_keys: bool,
    /// 统一键位配置（跨设备适配方案、修饰键微调、滚轮方向与本机输入风格）。
    pub keymap: KeymapConfig,
    /// 允许同一 Git 账号下的本人设备在连接后远程查看与修改本机设置（默认关闭，需本机显式开启）。
    pub allow_remote_settings: bool,
    /// 允许同一 Git 账号下的本人设备免 SSH 打开内置远程命令行或执行受控命令（默认关闭，需本机显式开启）。
    pub allow_remote_shell: bool,
    /// 远程桌面新连接默认以只读保护模式打开，需手动解锁后才转发键鼠。
    pub default_view_only: bool,
    /// 软件 KVM 越过屏幕边缘时的防误触停顿时间（毫秒，默认 0ms 即时切换）。
    pub kvm_edge_dwell_ms: u32,
    /// 软件 KVM 远端鼠标移动灵敏度百分比（50..=200，默认 100 表示 1.0×）。
    pub kvm_pointer_scale: u16,
    /// 软件 KVM 远程无缝切屏模式：电脑不在身边时，鼠标越边即在本机全屏显示对方实时画面，穿回边缘无缝恢复本机。
    pub kvm_remote_screen: bool,
    /// 被远程控制时默认开启「黑屏防窥」（本机物理屏幕变黑并屏蔽旁人本机键鼠误触，远端画面仍清晰可控）。
    pub privacy_screen_on_remote: bool,
    /// 解除远程控制后自动熄灭本机物理屏幕（防止离开后桌面暴露）。
    pub sleep_display_on_disconnect: bool,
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
            keymap: KeymapConfig::default(),
            allow_remote_settings: false,
            allow_remote_shell: false,
            default_view_only: false,
            kvm_edge_dwell_ms: 0,
            kvm_pointer_scale: 100,
            kvm_remote_screen: false,
            privacy_screen_on_remote: false,
            sleep_display_on_disconnect: false,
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
        let mut has_profile = false;
        for line in std::fs::read_to_string(path).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let val = v.trim();
            match k.trim() {
                "clipboard" => p.clipboard = val == "1",
                "receive_files" => p.receive_files = val == "1",
                "swap_shortcut_keys" => p.swap_shortcut_keys = val == "1",
                "keymap_profile" => {
                    if let Some(prof) = KeymapProfile::parse(val) {
                        p.keymap.profile = prof;
                        has_profile = true;
                    }
                }
                "keymap_swap_alt_gui" => p.keymap.swap_alt_gui = val == "1",
                "keymap_caps_lock" => {
                    if let Some(m) = CapsLockMode::parse(val) {
                        p.keymap.caps_lock = m;
                    }
                }
                "keymap_invert_wheel" => p.keymap.invert_wheel = val == "1",
                "keymap_local_style" => {
                    if let Some(st) = LocalKeyStyle::parse(val) {
                        p.keymap.local_style = st;
                    }
                }
                "keymap_local_apply_extras" => p.keymap.local_apply_extras = val == "1",
                "allow_remote_settings" => p.allow_remote_settings = val == "1",
                "allow_remote_shell" => p.allow_remote_shell = val == "1",
                "default_view_only" => p.default_view_only = val == "1",
                "kvm_edge_dwell_ms" => {
                    if let Ok(ms) = val.parse::<u32>() {
                        p.kvm_edge_dwell_ms = ms.min(1000);
                    }
                }
                "kvm_pointer_scale" => {
                    if let Ok(pct) = val.parse::<u16>() {
                        p.kvm_pointer_scale = pct.clamp(50, 200);
                    }
                }
                "kvm_remote_screen" => p.kvm_remote_screen = val == "1",
                "privacy_screen_on_remote" => p.privacy_screen_on_remote = val == "1",
                "sleep_display_on_disconnect" => p.sleep_display_on_disconnect = val == "1",
                "relay" => p.relay = val.to_owned(),
                "relay_token" => p.relay_token = val.to_owned(),
                _ => {}
            }
        }
        if !has_profile {
            p.keymap.profile = if p.swap_shortcut_keys {
                KeymapProfile::Auto
            } else {
                KeymapProfile::Native
            };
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
            "clipboard={}\nreceive_files={}\nswap_shortcut_keys={}\nkeymap_profile={}\nkeymap_swap_alt_gui={}\nkeymap_caps_lock={}\nkeymap_invert_wheel={}\nkeymap_local_style={}\nkeymap_local_apply_extras={}\nallow_remote_settings={}\nallow_remote_shell={}\ndefault_view_only={}\nkvm_edge_dwell_ms={}\nkvm_pointer_scale={}\nkvm_remote_screen={}\nprivacy_screen_on_remote={}\nsleep_display_on_disconnect={}\nrelay={}\nrelay_token={}\n",
            b(self.clipboard),
            b(self.receive_files),
            b(self.swap_shortcut_keys),
            self.keymap.profile.as_str(),
            b(self.keymap.swap_alt_gui),
            self.keymap.caps_lock.as_str(),
            b(self.keymap.invert_wheel),
            self.keymap.local_style.as_str(),
            b(self.keymap.local_apply_extras),
            b(self.allow_remote_settings),
            b(self.allow_remote_shell),
            b(self.default_view_only),
            self.kvm_edge_dwell_ms.min(1000),
            self.kvm_pointer_scale.clamp(50, 200),
            b(self.kvm_remote_screen),
            b(self.privacy_screen_on_remote),
            b(self.sleep_display_on_disconnect),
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
            keymap: KeymapConfig {
                profile: KeymapProfile::Windows,
                swap_alt_gui: true,
                caps_lock: CapsLockMode::Escape,
                invert_wheel: true,
                local_style: LocalKeyStyle::MacAlt,
                local_apply_extras: true,
            },
            allow_remote_settings: true,
            allow_remote_shell: true,
            default_view_only: true,
            kvm_edge_dwell_ms: 250,
            kvm_pointer_scale: 80,
            kvm_remote_screen: true,
            privacy_screen_on_remote: true,
            sleep_display_on_disconnect: true,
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
