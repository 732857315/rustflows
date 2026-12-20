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
    /// 界面缩放百分比（`0` 自动：头显 125% / 其他 100%；或 `85..=160`）。
    pub ui_zoom_pct: u16,
    /// 多屏布局模式（`auto` / `side` / `triptych` / `focus` / `2x2` / `3x2` / `stacked`）。
    pub grid_layout: String,
    /// 多屏间距（逻辑像素：`0` / `4` / `10` / `18`）。
    pub grid_gap: u16,
    /// 多屏是否显示屏幕标题栏。
    pub grid_headers: bool,
    /// 影院背景暗度档位（`0` 跟随主题、`1` 暗夜影院、`2` 纯黑沉浸）。
    pub cinema_backdrop: u8,
    /// 默认画面亮度偏移（`-40..=40`）。
    pub video_brightness: i8,
    /// 默认画面对比度百分比（`70..=140`）。
    pub video_contrast: u8,
    /// 默认画面饱和度百分比（`50..=150`）。
    pub video_saturation: u8,
    /// 默认画面色温偏移（`-100` 暖色护眼 .. `0` 标准 .. `+100` 冷白）。
    pub video_color_temp: i8,
    /// 默认画面锐化百分比（`0..=100`）。
    pub video_sharpness: u8,
    /// 默认弧面环幕弯曲效果（`0..=100`）。
    pub video_curvature: u8,
    /// 推流最大宽度上限（`0` 自动，或 `1280` / `1920` / `2560` / `3840`）。
    pub stream_max_width: u32,
    /// 推流目标帧率（`0` 自动 60，或 `30` / `60` / `72` / `90`）。
    pub stream_fps: u32,
    /// 推流目标码率上限（Mbps，`0` 自动，或 `4` / `12` / `24` / `40`）。
    pub stream_bitrate_mbps: u32,
    /// 触控/射线防抖死区（逻辑像素：`0` 自动，或 `6` / `14` / `22`）。
    pub xr_deadzone: u16,
    /// 触控板与摇杆光标灵敏度百分比（`70..=240`，默认 `135`）。
    pub xr_sensitivity_pct: u16,
    /// 滚轮缩放速度百分比（`50..=200`，默认 `100`）。
    pub xr_wheel_pct: u16,
    /// 触控/射线长按触发右键时长（毫秒：`300` / `450` / `650`）。
    pub xr_long_press_ms: u16,
    /// VR 手柄摇杆功能（`0` 滚动页面、`1` 移动光标、`2` 缩放平移）。
    pub xr_thumbstick_mode: u8,
    /// 远程桌面连接期间保持设备屏幕常亮。
    pub keep_screen_on: bool,
    /// 画面顶栏/悬浮条展示实时帧率与延迟统计。
    pub show_hud_stats: bool,
    /// 显示快捷小悬浮球（全平台支持：桌面独立透明悬浮球 / 移动与头显贴边悬浮球）。
    pub floating_orb: bool,
    /// 悬浮球空闲时自动贴边半隐藏，靠近即滑出。
    pub orb_auto_hide: bool,
    /// 悬浮球停靠边缘（`0` 左侧、`1` 右侧）。
    pub orb_edge: u8,
    /// 悬浮球纵向停靠位置百分比（`5..=95`）。
    pub orb_y_pct: u8,
    /// 关闭主窗口时自动隐藏到后台与悬浮球（保持被控共享与键鼠在线）。
    pub close_to_background: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            clipboard: true,
            receive_files: true,
            swap_shortcut_keys: true,
            keymap: KeymapConfig::default(),
            allow_remote_settings: false,
            allow_remote_shell: true,
            default_view_only: false,
            kvm_edge_dwell_ms: 0,
            kvm_pointer_scale: 100,
            kvm_remote_screen: false,
            privacy_screen_on_remote: false,
            sleep_display_on_disconnect: false,
            relay: String::new(),
            relay_token: String::new(),
            ui_zoom_pct: 0,
            grid_layout: "auto".to_owned(),
            grid_gap: 10,
            grid_headers: true,
            cinema_backdrop: 0,
            video_brightness: 0,
            video_contrast: 100,
            video_saturation: 100,
            video_color_temp: 0,
            video_sharpness: 42,
            video_curvature: 0,
            stream_max_width: 0,
            stream_fps: 0,
            stream_bitrate_mbps: 0,
            xr_deadzone: 0,
            xr_sensitivity_pct: 135,
            xr_wheel_pct: 100,
            xr_long_press_ms: 450,
            xr_thumbstick_mode: 0,
            keep_screen_on: true,
            show_hud_stats: true,
            floating_orb: true,
            orb_auto_hide: true,
            orb_edge: 1,
            orb_y_pct: 62,
            close_to_background: true,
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
                "ui_zoom_pct" => {
                    if let Ok(v) = val.parse::<u16>() {
                        p.ui_zoom_pct = if v == 0 { 0 } else { v.clamp(85, 160) };
                    }
                }
                "grid_layout" => {
                    if matches!(
                        val,
                        "auto" | "side" | "triptych" | "focus" | "2x2" | "3x2" | "stacked"
                    ) {
                        p.grid_layout = val.to_owned();
                    }
                }
                "grid_gap" => {
                    if let Ok(v) = val.parse::<u16>() {
                        p.grid_gap = v.min(24);
                    }
                }
                "grid_headers" => p.grid_headers = val == "1",
                "cinema_backdrop" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.cinema_backdrop = v.min(2);
                    }
                }
                "video_brightness" => {
                    if let Ok(v) = val.parse::<i8>() {
                        p.video_brightness = v.clamp(-40, 40);
                    }
                }
                "video_contrast" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.video_contrast = v.clamp(70, 140);
                    }
                }
                "video_saturation" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.video_saturation = v.clamp(50, 150);
                    }
                }
                "video_color_temp" => {
                    if let Ok(v) = val.parse::<i8>() {
                        p.video_color_temp = v.clamp(-100, 100);
                    }
                }
                "video_sharpness" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.video_sharpness = v.min(100);
                    }
                }
                "video_curvature" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.video_curvature = v.min(100);
                    }
                }
                "stream_max_width" => {
                    if let Ok(v) = val.parse::<u32>() {
                        p.stream_max_width = if v == 0 { 0 } else { v.clamp(640, 3840) };
                    }
                }
                "stream_fps" => {
                    if let Ok(v) = val.parse::<u32>() {
                        p.stream_fps = if v == 0 { 0 } else { v.clamp(15, 120) };
                    }
                }
                "stream_bitrate_mbps" => {
                    if let Ok(v) = val.parse::<u32>() {
                        p.stream_bitrate_mbps = if v == 0 { 0 } else { v.clamp(1, 50) };
                    }
                }
                "xr_deadzone" => {
                    if let Ok(v) = val.parse::<u16>() {
                        p.xr_deadzone = v.min(36);
                    }
                }
                "xr_sensitivity_pct" => {
                    if let Ok(v) = val.parse::<u16>() {
                        p.xr_sensitivity_pct = v.clamp(70, 240);
                    }
                }
                "xr_wheel_pct" => {
                    if let Ok(v) = val.parse::<u16>() {
                        p.xr_wheel_pct = v.clamp(50, 200);
                    }
                }
                "xr_long_press_ms" => {
                    if let Ok(v) = val.parse::<u16>() {
                        p.xr_long_press_ms = v.clamp(250, 900);
                    }
                }
                "xr_thumbstick_mode" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.xr_thumbstick_mode = v.min(2);
                    }
                }
                "keep_screen_on" => p.keep_screen_on = val == "1",
                "show_hud_stats" => p.show_hud_stats = val == "1",
                "floating_orb" => p.floating_orb = val == "1",
                "orb_auto_hide" => p.orb_auto_hide = val == "1",
                "orb_edge" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.orb_edge = v.min(1);
                    }
                }
                "orb_y_pct" => {
                    if let Ok(v) = val.parse::<u8>() {
                        p.orb_y_pct = v.clamp(5, 95);
                    }
                }
                "close_to_background" => p.close_to_background = val == "1",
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
            concat!(
                "clipboard={}\nreceive_files={}\nswap_shortcut_keys={}\n",
                "keymap_profile={}\nkeymap_swap_alt_gui={}\nkeymap_caps_lock={}\n",
                "keymap_invert_wheel={}\nkeymap_local_style={}\nkeymap_local_apply_extras={}\n",
                "allow_remote_settings={}\nallow_remote_shell={}\ndefault_view_only={}\n",
                "kvm_edge_dwell_ms={}\nkvm_pointer_scale={}\nkvm_remote_screen={}\n",
                "privacy_screen_on_remote={}\nsleep_display_on_disconnect={}\n",
                "relay={}\nrelay_token={}\n",
                "ui_zoom_pct={}\ngrid_layout={}\ngrid_gap={}\ngrid_headers={}\ncinema_backdrop={}\n",
                "video_brightness={}\nvideo_contrast={}\nvideo_saturation={}\n",
                "video_color_temp={}\nvideo_sharpness={}\nvideo_curvature={}\n",
                "stream_max_width={}\nstream_fps={}\nstream_bitrate_mbps={}\n",
                "xr_deadzone={}\nxr_sensitivity_pct={}\nxr_wheel_pct={}\n",
                "xr_long_press_ms={}\nxr_thumbstick_mode={}\nkeep_screen_on={}\nshow_hud_stats={}\n",
                "floating_orb={}\norb_auto_hide={}\norb_edge={}\norb_y_pct={}\nclose_to_background={}\n"
            ),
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
            self.ui_zoom_pct,
            clean(&self.grid_layout),
            self.grid_gap.min(24),
            b(self.grid_headers),
            self.cinema_backdrop.min(2),
            self.video_brightness.clamp(-40, 40),
            self.video_contrast.clamp(70, 140),
            self.video_saturation.clamp(50, 150),
            self.video_color_temp.clamp(-100, 100),
            self.video_sharpness.min(100),
            self.video_curvature.min(100),
            self.stream_max_width,
            self.stream_fps,
            self.stream_bitrate_mbps,
            self.xr_deadzone.min(36),
            self.xr_sensitivity_pct.clamp(70, 240),
            self.xr_wheel_pct.clamp(50, 200),
            self.xr_long_press_ms.clamp(250, 900),
            self.xr_thumbstick_mode.min(2),
            b(self.keep_screen_on),
            b(self.show_hud_stats),
            b(self.floating_orb),
            b(self.orb_auto_hide),
            self.orb_edge.min(1),
            self.orb_y_pct.clamp(5, 95),
            b(self.close_to_background),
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
            ui_zoom_pct: 135,
            grid_layout: "triptych".to_owned(),
            grid_gap: 18,
            grid_headers: false,
            cinema_backdrop: 2,
            video_brightness: 20,
            video_contrast: 120,
            video_saturation: 110,
            video_color_temp: -50,
            video_sharpness: 80,
            video_curvature: 60,
            stream_max_width: 2560,
            stream_fps: 90,
            stream_bitrate_mbps: 24,
            xr_deadzone: 14,
            xr_sensitivity_pct: 160,
            xr_wheel_pct: 150,
            xr_long_press_ms: 350,
            xr_thumbstick_mode: 1,
            keep_screen_on: false,
            show_hud_stats: false,
            floating_orb: false,
            orb_auto_hide: false,
            orb_edge: 0,
            orb_y_pct: 35,
            close_to_background: false,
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
