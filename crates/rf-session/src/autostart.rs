//! 跨平台开机自动启动管理（无管理员权限、零 unsafe）：
//!
//! - macOS：`~/Library/LaunchAgents/io.rustflows.app.plist`
//! - Windows：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 中的 `RustFlows`
//! - Linux：`${XDG_CONFIG_HOME:-~/.config}/autostart/rustflows.desktop`
//! - iOS / Android：移动系统不支持用户级自启，返回 `supported = false`。

use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;

/// 开机自启模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// 启动完整应用并显示主窗口。
    App,
    /// 后台静默启动完整应用（`rustflows --silent`，不弹主窗口、常驻悬浮球与全部桌面/键鼠共享服务）。
    Silent,
    /// 仅启动无界面独立后台被控端（`rustflows agent`，适合无桌面服务器）。
    Agent,
}

/// 当前开机自启状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    /// 当前操作系统是否支持用户级开机自启。
    pub supported: bool,
    /// 是否已启用开机自启。
    pub enabled: bool,
    /// 自启模式（完整应用或静默后台被控）。
    pub mode: LaunchMode,
    /// 写入的配置文件或注册表键位置。
    pub location: String,
}

/// 当前系统是否支持开机自启。
pub const fn is_supported() -> bool {
    cfg!(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux",
        target_os = "android"
    ))
}

/// 读取当前开机自启状态。
pub fn status() -> AutostartStatus {
    if !is_supported() {
        return AutostartStatus {
            supported: false,
            enabled: false,
            mode: LaunchMode::App,
            location: String::new(),
        };
    }
    #[cfg(target_os = "macos")]
    {
        let path = macos_plist_path();
        let (enabled, mode) = match &path {
            Some(p) if p.exists() => {
                let text = std::fs::read_to_string(p).unwrap_or_default();
                let mode = if text.contains("<string>--silent</string>") {
                    LaunchMode::Silent
                } else if text.contains("<string>agent</string>") {
                    LaunchMode::Agent
                } else {
                    LaunchMode::App
                };
                (true, mode)
            }
            _ => (false, LaunchMode::App),
        };
        AutostartStatus {
            supported: true,
            enabled,
            mode,
            location: path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "~/Library/LaunchAgents/io.rustflows.app.plist".to_owned()),
        }
    }
    #[cfg(target_os = "linux")]
    {
        let path = linux_desktop_path();
        let (enabled, mode) = match &path {
            Some(p) if p.exists() => {
                let text = std::fs::read_to_string(p).unwrap_or_default();
                let mode = if text.contains(" --silent") {
                    LaunchMode::Silent
                } else if text.contains(" agent") {
                    LaunchMode::Agent
                } else {
                    LaunchMode::App
                };
                (true, mode)
            }
            _ => (false, LaunchMode::App),
        };
        AutostartStatus {
            supported: true,
            enabled,
            mode,
            location: path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "~/.config/autostart/rustflows.desktop".to_owned()),
        }
    }
    #[cfg(target_os = "windows")]
    {
        let out = win_reg_cmd()
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "RustFlows",
            ])
            .output();
        let (enabled, mode) = match out {
            Ok(o) if o.status.success() => {
                let s = String::from_utf8_lossy(&o.stdout);
                let mode = if s.contains(" --silent") {
                    LaunchMode::Silent
                } else if s.contains(" agent") {
                    LaunchMode::Agent
                } else {
                    LaunchMode::App
                };
                (true, mode)
            }
            _ => (false, LaunchMode::App),
        };
        AutostartStatus {
            supported: true,
            enabled,
            mode,
            location: r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run\RustFlows".to_owned(),
        }
    }
    #[cfg(target_os = "android")]
    {
        AutostartStatus {
            supported: true,
            enabled: rf_platform::mobile_boot_autostart(),
            mode: LaunchMode::Silent,
            location: "Android BootReceiver / Foreground Standby".to_owned(),
        }
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        AutostartStatus {
            supported: false,
            enabled: false,
            mode: LaunchMode::App,
            location: String::new(),
        }
    }
}

/// 启用或关闭开机自启。
pub fn set(enabled: bool, mode: LaunchMode) -> Result<AutostartStatus, String> {
    if !is_supported() {
        return Err("当前系统不支持开机自动启动".to_owned());
    }
    #[cfg(target_os = "android")]
    {
        let _ = mode;
        rf_platform::set_mobile_boot_autostart(enabled);
    }
    #[cfg(not(target_os = "android"))]
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    #[cfg(target_os = "macos")]
    {
        let path = macos_plist_path().ok_or_else(|| "无法定位用户主目录".to_owned())?;
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建 LaunchAgents 目录：{e}"))?;
            }
            let plist = render_macos_plist(&exe, mode);
            std::fs::write(&path, plist).map_err(|e| format!("无法写入启动项配置：{e}"))?;
        } else if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("无法移除启动项配置：{e}"))?;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let path = linux_desktop_path().ok_or_else(|| "无法定位 autostart 目录".to_owned())?;
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建 autostart 目录：{e}"))?;
            }
            let content = render_linux_desktop(&exe, mode);
            std::fs::write(&path, content).map_err(|e| format!("无法写入自启配置：{e}"))?;
        } else if path.exists() {
            std::fs::remove_file(&path).map_err(|e| format!("无法移除自启配置：{e}"))?;
        }
    }
    #[cfg(target_os = "windows")]
    {
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if enabled {
            let cmd = match mode {
                LaunchMode::App => format!("\"{}\"", exe.display()),
                LaunchMode::Silent => format!("\"{}\" --silent", exe.display()),
                LaunchMode::Agent => format!("\"{}\" agent", exe.display()),
            };
            let out = win_reg_cmd()
                .args(["add", key, "/v", "RustFlows", "/t", "REG_SZ", "/d", &cmd, "/f"])
                .output()
                .map_err(|e| format!("无法调用 reg.exe：{e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "写入注册表启动项失败：{}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        } else {
            let _ = win_reg_cmd()
                .args(["delete", key, "/v", "RustFlows", "/f"])
                .output();
        }
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        let _ = (exe, enabled, mode);
    }
    Ok(status())
}

/// 若本机已启用开机自启，则检查当前运行的可执行文件路径是否比旧记录更新
/// （例如用户刚通过 `.dmg` 拖入 `/Applications/RustFlows.app` 或通过 Windows 安装向导安装），
/// 并在路径属于常驻安装位置时自动同步开机自启目标（保持原有启动模式不变）。
pub fn refresh_path_if_enabled() -> Option<AutostartStatus> {
    let cur = status();
    if !cur.supported || !cur.enabled {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    if !is_persistent_install_path(&exe) {
        return None;
    }
    if configured_exe_matches(&exe) {
        return None;
    }
    set(true, cur.mode).ok()
}

fn is_persistent_install_path(exe: &Path) -> bool {
    let s = exe.to_string_lossy();
    // 忽略挂载中的只读 DMG、系统临时目录或调试构建目录，避免覆盖已安装的正式路径。
    if s.starts_with("/Volumes/")
        || s.starts_with("/private/tmp/")
        || s.starts_with("/tmp/")
        || s.contains("/AppTranslocation/")
        || s.contains("/target/debug/")
        || s.contains("\\target\\debug\\")
    {
        return false;
    }
    let tmp = std::env::temp_dir();
    if exe.starts_with(&tmp) {
        return false;
    }
    true
}

fn configured_exe_matches(exe: &Path) -> bool {
    let target = exe.to_string_lossy();
    #[cfg(target_os = "macos")]
    {
        let Some(path) = macos_plist_path() else {
            return true;
        };
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let needle = format!("<string>{}</string>", xml_escape(&target));
        text.contains(&needle)
    }
    #[cfg(target_os = "linux")]
    {
        let Some(path) = linux_desktop_path() else {
            return true;
        };
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let raw = target.replace('"', "\\\"");
        text.contains(&format!("Exec=\"{raw}\""))
    }
    #[cfg(target_os = "windows")]
    {
        let Ok(o) = win_reg_cmd()
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "RustFlows",
            ])
            .output()
        else {
            return true;
        };
        if !o.status.success() {
            return true;
        }
        let s = String::from_utf8_lossy(&o.stdout);
        s.to_ascii_lowercase()
            .contains(&target.to_ascii_lowercase())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = target;
        true
    }
}

#[cfg(target_os = "windows")]
fn win_reg_cmd() -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("reg");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join("io.rustflows.app.plist"),
    )
}

#[cfg(target_os = "linux")]
fn linux_desktop_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("rustflows.desktop"))
}

#[allow(dead_code)]
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// 生成 macOS LaunchAgent plist 文本。
#[allow(dead_code)]
pub fn render_macos_plist(exe: &Path, mode: LaunchMode) -> String {
    let exe_esc = xml_escape(&exe.to_string_lossy());
    let args = match mode {
        LaunchMode::App => format!("    <string>{exe_esc}</string>\n"),
        LaunchMode::Silent => {
            format!("    <string>{exe_esc}</string>\n    <string>--silent</string>\n")
        }
        LaunchMode::Agent => format!("    <string>{exe_esc}</string>\n    <string>agent</string>\n"),
    };
    let process_type = match mode {
        LaunchMode::App | LaunchMode::Silent => "Interactive",
        LaunchMode::Agent => "Background",
    };
    let keep_alive = match mode {
        LaunchMode::App | LaunchMode::Silent => "  <key>KeepAlive</key>\n  <false/>\n",
        LaunchMode::Agent => {
            "  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n"
        }
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
  <key>Label</key>\n\
  <string>io.rustflows.app</string>\n\
  <key>ProgramArguments</key>\n\
  <array>\n\
{args}  </array>\n\
  <key>RunAtLoad</key>\n\
  <true/>\n\
{keep_alive}\
  <key>ProcessType</key>\n\
  <string>{process_type}</string>\n\
</dict>\n\
</plist>\n"
    )
}

/// 生成 Linux XDG autostart `.desktop` 文件文本。
#[allow(dead_code)]
pub fn render_linux_desktop(exe: &Path, mode: LaunchMode) -> String {
    let raw = exe.to_string_lossy().replace('"', "\\\"");
    let exec = match mode {
        LaunchMode::App => format!("\"{raw}\""),
        LaunchMode::Silent => format!("\"{raw}\" --silent"),
        LaunchMode::Agent => format!("\"{raw}\" agent"),
    };
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=RustFlows\n\
Comment=Cross-platform Remote Desktop, KVM & SSH\n\
Exec={exec}\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_plist_renders_both_modes_and_escapes_xml() {
        let exe = Path::new("/Applications/Rust & Flows.app/Contents/MacOS/rustflows");
        let app = render_macos_plist(exe, LaunchMode::App);
        assert!(app.contains("Rust &amp; Flows.app"));
        assert!(app.contains("<string>Interactive</string>"));
        assert!(!app.contains("<string>agent</string>"));

        let silent = render_macos_plist(exe, LaunchMode::Silent);
        assert!(silent.contains("<string>--silent</string>"));
        assert!(silent.contains("<string>Interactive</string>"));

        let agent = render_macos_plist(exe, LaunchMode::Agent);
        assert!(agent.contains("<string>agent</string>"));
        assert!(agent.contains("<string>Background</string>"));
        assert!(agent.contains("<key>SuccessfulExit</key>"));
    }

    #[test]
    fn linux_desktop_entry_renders_both_modes() {
        let exe = Path::new("/usr/local/bin/rustflows");
        let app = render_linux_desktop(exe, LaunchMode::App);
        assert!(app.contains("Exec=\"/usr/local/bin/rustflows\"\n"));
        let silent = render_linux_desktop(exe, LaunchMode::Silent);
        assert!(silent.contains("Exec=\"/usr/local/bin/rustflows\" --silent\n"));
        let agent = render_linux_desktop(exe, LaunchMode::Agent);
        assert!(agent.contains("Exec=\"/usr/local/bin/rustflows\" agent\n"));
    }

    #[test]
    fn persistent_install_path_filters_dmg_and_temp_paths() {
        assert!(is_persistent_install_path(Path::new(
            "/Applications/RustFlows.app/Contents/MacOS/rustflows"
        )));
        assert!(!is_persistent_install_path(Path::new(
            "/Volumes/RustFlows v0.3.8/RustFlows.app/Contents/MacOS/rustflows"
        )));
        assert!(!is_persistent_install_path(Path::new(
            "/tmp/rustflows-test/rustflows"
        )));
        assert!(!is_persistent_install_path(Path::new(
            "/Users/dev/rustflows/target/debug/rustflows"
        )));
    }
}
