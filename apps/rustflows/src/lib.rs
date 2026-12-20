//! RustFlows 单一程序（README §3.1）。
//!
//! 所有平台共用这一个程序：
//!
//! - 控制端、被控端、服务器、命令行入口和各功能插件都是 cargo feature，
//!   各平台的预设组合由 `cargo xtask` 维护；
//! - 产品功能以插件形式接入（`rf-plugin`），本 crate 负责按 feature 装配插件宿主；
//! - 平台后端由编译目标自动选择（`rf-platform`）；
//! - 桌面平台产出可执行文件，Android 产出 cdylib，iOS 产出 staticlib，
//!   都来自同一个 crate。
//!
//! 操作系统不允许的组合在编译期直接报错，而不是运行时才发现。

#[cfg(all(feature = "server", any(target_os = "android", target_os = "ios")))]
compile_error!("server 角色不能用于移动平台：移动系统不允许常驻后台服务");

#[cfg(all(feature = "cli", any(target_os = "android", target_os = "ios")))]
compile_error!("cli 入口不能用于移动平台：移动平台由 App 外壳调用库入口");

#[cfg(all(
    not(feature = "controller"),
    any(target_os = "android", target_os = "ios")
))]
compile_error!("移动平台需要 controller：App 的入口就是统一 UI");

#[cfg(not(any(feature = "controller", feature = "agent", feature = "server")))]
compile_error!("至少需要启用一个角色：controller、agent 或 server");

#[cfg(all(feature = "agent", not(any(target_os = "android", target_os = "ios"))))]
mod agent;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
mod bridge;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
mod ctl;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
mod daemon;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
mod mcp;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
mod service;
#[cfg(any(target_os = "android", target_os = "ios"))]
pub mod ffi;
#[cfg(all(feature = "controller", not(any(target_os = "android", target_os = "ios"))))]
mod instance;
#[cfg(feature = "server")]
mod server;
mod system;
#[cfg(feature = "controller")]
mod ui;
mod updater;

use std::fmt;

use rf_platform::{AgentInput, Os};

#[cfg(all(feature = "agent", not(any(target_os = "android", target_os = "ios"))))]
pub use agent::{AgentCliOptions, DEFAULT_AGENT_PORT, run_agent};
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
pub use bridge::{run_bridge, run_fabric};
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
pub use ctl::run_ctl;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
pub use daemon::run_daemon;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
pub use mcp::run_mcp;
#[cfg(all(feature = "cli", not(any(target_os = "android", target_os = "ios"))))]
pub use service::run_service_cli;
pub use rf_plugin::{CommandOutcome, CommandSpec, Host, HostError, Manifest, Maturity};
#[cfg(feature = "server")]
pub use server::{ServerOptions, run_server};
#[cfg(feature = "controller")]
pub use ui::{Snapshot, SnapshotOptions, UiError, ui_snapshot};

/// 程序自身的子命令，插件不能占用。
pub const RESERVED_COMMANDS: &[&str] = &[
    "controller",
    "agent",
    "server",
    "ctl",
    "daemon",
    "mcp",
    "bridge",
    "fabric",
    "service",
    "info",
    "snapshot",
    "help",
    "--help",
    "-h",
    "--version",
    "-V",
];

static DATA_DIR_OVERRIDE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
static PROFILE_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static START_SILENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 标记本次 GUI 启动以“后台静默开启”运行（不弹主窗口，仅常驻悬浮球与共享服务）。
pub fn set_start_silent(silent: bool) {
    START_SILENT.store(silent, std::sync::atomic::Ordering::Release);
}

/// 本次启动是否要求后台静默开启。
pub fn is_start_silent() -> bool {
    START_SILENT.load(std::sync::atomic::Ordering::Acquire)
}

/// 通过全局 `--data-dir` 显式覆盖程序数据目录（支持同机多实例完全隔离运行）。
pub fn set_data_dir_override(dir: std::path::PathBuf) {
    let _ = DATA_DIR_OVERRIDE.set(dir);
}

/// 通过全局 `--profile <name>` 隔离独立配置目录（`<base>/profiles/<name>`，零锁与端口冲突）。
pub fn set_profile_override(profile: String) {
    let sanitized: String = profile
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !sanitized.is_empty() {
        let _ = PROFILE_OVERRIDE.set(sanitized);
    }
}

/// 当前生效的多实例 profile 名称（来自 `--profile` 或 `RUSTFLOWS_PROFILE`）。
pub fn active_profile() -> Option<String> {
    if let Some(p) = PROFILE_OVERRIDE.get() {
        return Some(p.clone());
    }
    std::env::var("RUSTFLOWS_PROFILE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "android")]
static ANDROID_DATA_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// 由 Android `NativeActivity` 入口注入应用沙盒内部数据目录（`internal_data_path()`）。
#[cfg(target_os = "android")]
pub(crate) fn set_android_data_dir(dir: std::path::PathBuf) {
    let _ = ANDROID_DATA_DIR.set(dir);
}

/// 程序数据目录（设备身份、偏好、守护描述与实例锁）。
/// 优先级：`--data-dir` > `RUSTFLOWS_DATA_DIR` > `--profile` / `RUSTFLOWS_PROFILE` 隔离目录 > 系统默认目录。
pub fn data_dir() -> std::path::PathBuf {
    use std::path::PathBuf;
    if let Some(dir) = DATA_DIR_OVERRIDE.get() {
        return dir.clone();
    }
    if let Some(dir) = std::env::var_os("RUSTFLOWS_DATA_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "android")]
    if let Some(dir) = ANDROID_DATA_DIR.get() {
        return dir.clone();
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = match Os::current() {
        Os::MacOs | Os::Ios => home
            .map(|h| h.join("Library/Application Support/RustFlows"))
            .unwrap_or_else(|| PathBuf::from("RustFlows")),
        Os::Windows => std::env::var_os("APPDATA")
            .map(|a| PathBuf::from(a).join("RustFlows"))
            .unwrap_or_else(|| PathBuf::from("RustFlows")),
        Os::Linux | Os::Android => std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".config")))
            .map(|c| c.join("rustflows"))
            .unwrap_or_else(|| PathBuf::from("rustflows")),
    };
    if let Some(profile) = active_profile() {
        return base.join("profiles").join(profile);
    }
    base
}

/// 按编译选项装配插件宿主（完整运行模式，会向账号目录发布本机服务端口）。
pub fn host() -> Result<Host, HostError> {
    build_host(true)
}

/// 按编译选项装配只读插件宿主（用于离屏截图、CLI 查询与诊断命令，不改写账号中的本机端口记录）。
pub fn host_readonly() -> Result<Host, HostError> {
    build_host(false)
}

fn build_host(publish_self: bool) -> Result<Host, HostError> {
    #[cfg(not(any(
        feature = "plugin-kvm",
        feature = "plugin-desktop",
        feature = "plugin-terminal"
    )))]
    let _ = publish_self;
    let bi = build_info();
    let info = bi
        .rows()
        .into_iter()
        .map(|(label, value)| (label.to_owned(), value))
        .collect();
    let about_info = bi
        .about_rows()
        .into_iter()
        .map(|(label, value)| (label.to_owned(), value))
        .collect();
    let bus = rf_plugin::AppBus::new();
    #[allow(unused_mut)]
    let mut builder = Host::builder(
        "RustFlows",
        format!("v{}", env!("CARGO_PKG_VERSION")),
        Os::current(),
    )
    .info(info)
    .about_info(about_info)
    .reserved_commands(RESERVED_COMMANDS)
    .bus(bus.clone());
    // 本人设备目录：键鼠共享、远程桌面与 SSH 终端共用（支持同账号与跨账号共享仓库互联）。
    #[cfg(any(
        feature = "plugin-kvm",
        feature = "plugin-desktop",
        feature = "plugin-terminal"
    ))]
    let personal = {
        let profile = rf_platform::device_profile();
        let personal = rf_personal::Personal::open(&data_dir(), &profile.os_label);
        personal.set_publish_self(publish_self);
        // 手机和头显的主机名没有意义，用型号作为设备名称（例如“Meta Quest 3”）。
        if let (Os::Android | Os::Ios, Some(model)) = (Os::current(), &profile.model) {
            personal.set_name(model);
        }
        // 多实例 --profile 显式附带实例名，避免在账号目录中与主实例同名混淆。
        if let Some(prof) = active_profile() {
            let base_name = personal.me().name;
            personal.set_name(&format!("{base_name} ({prof})"));
        }
        personal
    };
    #[cfg(feature = "plugin-desktop")]
    {
        builder = builder.plugin(rf_plugin_desktop::plugin_with_bus(
            data_dir(),
            Some(personal.clone()),
            bus.clone(),
        ));
    }
    #[cfg(feature = "plugin-kvm")]
    {
        builder = builder.plugin(rf_plugin_kvm::plugin_with_bus(
            data_dir(),
            Some(personal.clone()),
            bus.clone(),
        ));
    }
    #[cfg(feature = "plugin-terminal")]
    {
        builder = builder.plugin(rf_plugin_terminal::plugin_with_context(
            Some(data_dir()),
            Some(personal.clone()),
            bus.clone(),
        ));
    }
    #[cfg(feature = "plugin-transfer")]
    {
        builder = builder.plugin(rf_plugin_transfer::plugin(data_dir()));
    }
    #[cfg(feature = "plugin-diagnostics")]
    {
        builder = builder.plugin(rf_plugin_diagnostics::plugin());
    }
    #[cfg(feature = "plugin-rattle")]
    {
        builder = builder.plugin(rf_plugin_rattle::plugin());
    }
    builder = builder.plugin(system::plugin(data_dir(), bus));
    let mut host = builder.build()?;
    host.start()?;
    Ok(host)
}

/// 程序角色。同一台设备可以同时运行多个角色，被控端始终是独立进程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 控制端。
    Controller,
    /// 被控端。
    Agent,
    /// Rendezvous 与 Relay 服务器。
    Server,
}

impl Role {
    /// 全部角色，按默认启动顺序排列。
    pub const ALL: [Role; 3] = [Role::Controller, Role::Agent, Role::Server];

    /// 命令行名称。
    pub const fn name(self) -> &'static str {
        match self {
            Role::Controller => "controller",
            Role::Agent => "agent",
            Role::Server => "server",
        }
    }

    /// 从命令行名称解析。
    pub fn parse(s: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.name() == s)
    }

    /// 本构建是否包含该角色。
    pub const fn compiled(self) -> bool {
        match self {
            Role::Controller => cfg!(feature = "controller"),
            Role::Agent => cfg!(feature = "agent"),
            Role::Server => cfg!(feature = "server"),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// 构建信息。
#[derive(Debug, Clone)]
pub struct BuildInfo {
    /// 版本。
    pub version: &'static str,
    /// 目标操作系统。
    pub os: Os,
    /// 目标架构。
    pub arch: &'static str,
    /// 已编译的角色。
    pub roles: Vec<Role>,
    /// 是否包含统一 UI。
    pub ui: bool,
    /// 是否包含命令行入口。
    pub cli: bool,
    /// 平台后端名称。
    pub backend: &'static str,
    /// 平台后端是否已实现。
    pub backend_implemented: bool,
    /// 平台后端是否已实现部分能力（例如键鼠捕获与注入）。
    pub backend_partial: bool,
    /// 运行时识别到的设备，例如 “Meta Quest 3 · Meta Horizon OS”。
    pub device: String,
}

/// 当前构建的信息。
pub fn build_info() -> BuildInfo {
    BuildInfo {
        version: env!("CARGO_PKG_VERSION"),
        os: Os::current(),
        arch: std::env::consts::ARCH,
        roles: Role::ALL.into_iter().filter(|r| r.compiled()).collect(),
        ui: cfg!(feature = "controller"),
        cli: cfg!(feature = "cli"),
        backend: rf_platform::backend_name(),
        backend_implemented: rf_platform::backend_implemented(),
        backend_partial: rf_platform::backend_info().capabilities
            != rf_platform::BackendCapabilities::NONE,
        device: {
            let p = rf_platform::device_profile();
            match p.model {
                Some(model) => format!("{model} · {}", p.os_label),
                None => {
                    let host = gethostname::gethostname().to_string_lossy().into_owned();
                    let host = host.trim().trim_end_matches(".local");
                    if host.is_empty() {
                        p.os_label
                    } else {
                        format!("{host} · {}", p.os_label)
                    }
                }
            }
        },
    }
}

fn join<T: fmt::Display>(items: &[T]) -> String {
    if items.is_empty() {
        return "无".to_owned();
    }
    items
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl BuildInfo {
    /// 面向「设置 → 关于」展示的简洁本机概览（屏蔽内部 crate 名与编译特性等底层诊断细节）。
    pub fn about_rows(&self) -> Vec<(&'static str, String)> {
        let caps = rf_platform::backend_info().capabilities;
        let mut list = Vec::new();
        if caps.global_input_capture || caps.inject_keyboard {
            list.push("键鼠共享");
        }
        if caps.capture {
            list.push("远程桌面");
        }
        if caps.hardware_encode || caps.hardware_decode {
            list.push("硬件编解码");
        }
        if caps.terminal {
            list.push("SSH 终端");
        }
        if caps.file_transfer {
            list.push("文件传输");
        }
        let cap_text = if list.is_empty() {
            "控制端视图".to_owned()
        } else {
            list.join(" · ")
        };
        // 去掉与“系统平台”行重复的尾部 ` · macOS` / ` · Windows` 后缀。
        let device_name = self
            .device
            .split(" · ")
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.device)
            .to_owned();
        vec![
            ("当前版本", format!("v{}", self.version)),
            ("本机设备", device_name),
            ("系统平台", format!("{} ({})", self.os.name(), self.arch)),
            ("就绪能力", cap_text),
        ]
    }

    /// 键值形式的构建信息。命令行 `info` 与界面“诊断”页共用。
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let limits = self.os.limits();
        let agent_input = match limits.agent_input {
            AgentInput::KeyboardAndPointer => "键盘和指针",
            AgentInput::GesturesOnly => "仅触摸手势（无障碍接口）",
            AgentInput::None => "系统不允许注入，只能被观看",
        };
        let yes_no = |b: bool| if b { "是" } else { "否" }.to_owned();
        let backend_state = if self.backend_implemented {
            "全部能力已就绪".to_owned()
        } else if self.backend_partial {
            let caps = rf_platform::backend_info().capabilities;
            let mut list = Vec::new();
            if caps.capture {
                list.push("屏幕采集");
            }
            if caps.hardware_encode || caps.hardware_decode {
                list.push("硬件编解码");
            }
            if caps.global_input_capture || caps.inject_keyboard {
                list.push("键鼠");
            }
            if caps.terminal {
                list.push("终端");
            }
            if caps.file_transfer {
                list.push("文件传输");
            }
            if list.is_empty() {
                "基础能力".to_owned()
            } else {
                list.join(" · ")
            }
        } else {
            "未实现".to_owned()
        };
        vec![
            ("目标平台", format!("{} ({})", self.os.name(), self.arch)),
            ("设备", self.device.clone()),
            ("平台后端", format!("{}（{backend_state}）", self.backend)),
            ("已编译角色", join(&self.roles)),
            (
                "界面",
                if self.ui {
                    "统一 UI（rf-ui：winit + wgpu）".to_owned()
                } else {
                    "无".to_owned()
                },
            ),
            ("命令行入口", yes_no(self.cli)),
            ("被控端输入", agent_input.to_owned()),
            ("全局键鼠捕获", yes_no(limits.global_input_capture)),
        ]
    }
}

impl fmt::Display for BuildInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RustFlows {}", self.version)?;
        for (label, value) in self.rows() {
            // 按显示宽度对齐：中文字符占 2 列。
            let shown: usize = label
                .chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum();
            write!(
                f,
                "\n{label}{}{value}",
                " ".repeat(16usize.saturating_sub(shown))
            )?;
        }
        Ok(())
    }
}

/// 启动角色失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    /// 本构建未包含该角色。
    #[error("此构建未包含 {0} 角色，请换用包含它的编译配置")]
    NotCompiled(Role),
    /// 角色尚未实现。
    #[error("{0} 角色尚未实现")]
    NotImplemented(Role),
    /// 界面运行失败。
    #[error("界面运行失败：{0}")]
    Ui(String),
    /// 独立被控端运行失败。
    #[error("被控端失败：{0}")]
    Agent(String),
    /// 中继服务器运行失败。
    #[error("中继服务器失败：{0}")]
    Server(String),
    /// 插件装配失败。
    #[error("插件装配失败：{0}")]
    Host(#[from] HostError),
}

/// 启动一个角色。桌面平台由 `main` 调用；移动平台的入口见 `ffi`。
pub fn run(role: Role) -> Result<(), RunError> {
    if !role.compiled() {
        return Err(RunError::NotCompiled(role));
    }
    match role {
        #[cfg(feature = "controller")]
        Role::Controller => ui::launch(),
        #[cfg(all(feature = "agent", not(any(target_os = "android", target_os = "ios"))))]
        Role::Agent => agent::run_agent(agent::AgentCliOptions::default()),
        #[cfg(feature = "server")]
        Role::Server => server::run_server(server::ServerOptions::default()),
        #[allow(unreachable_patterns)]
        _ => Err(RunError::NotImplemented(role)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_parse() {
        for r in Role::ALL {
            assert_eq!(Role::parse(r.name()), Some(r));
        }
        assert_eq!(Role::parse("x"), None);
    }

    #[test]
    fn build_info_matches_features() {
        let info = build_info();
        assert_eq!(info.os, Os::current());
        assert_eq!(info.roles.contains(&Role::Agent), cfg!(feature = "agent"));
        assert_eq!(info.ui, cfg!(feature = "controller"));
        assert!(info.to_string().contains(info.os.name()));
        assert_eq!(info.rows().len(), 8);
        assert!(
            info.rows()
                .iter()
                .any(|(k, v)| *k == "设备" && !v.is_empty())
        );
    }

    #[test]
    fn host_assembles_compiled_plugins() {
        let host = host_readonly().unwrap();
        let ids: Vec<_> = host.manifests().map(|m| m.id).collect();
        assert_eq!(
            ids.contains(&"rustflows.diagnostics"),
            cfg!(feature = "plugin-diagnostics")
        );
        assert_eq!(ids.contains(&"rustflows.kvm"), cfg!(feature = "plugin-kvm"));
        for c in host.commands() {
            assert!(!RESERVED_COMMANDS.contains(&c.name));
        }
    }

    #[test]
    fn host_lifecycle_pages_commands_and_bus_match_features() {
        use rf_plugin::UiHost;

        let mut host = host_readonly().unwrap();
        let ids: Vec<_> = host.manifests().map(|m| m.id).collect();
        let bus = host.bus();
        let expected = [
            ("rustflows.kvm", cfg!(feature = "plugin-kvm")),
            ("rustflows.desktop", cfg!(feature = "plugin-desktop")),
            ("rustflows.terminal", cfg!(feature = "plugin-terminal")),
            ("rustflows.transfer", cfg!(feature = "plugin-transfer")),
            ("rustflows.diagnostics", cfg!(feature = "plugin-diagnostics")),
            ("rustflows.rattle", cfg!(feature = "plugin-rattle")),
        ];
        for (id, enabled) in expected {
            assert_eq!(ids.contains(&id), enabled, "manifest mismatch for {id}");
            assert_eq!(bus.has_plugin(id), enabled, "bus.has_plugin mismatch for {id}");
        }
        assert!(ids.contains(&"rustflows.system"));
        assert!(bus.has_plugin("rustflows.system"));

        let page_ids: Vec<&'static str> = UiHost::pages(&host).into_iter().map(|p| p.id.0).collect();
        assert_eq!(page_ids.contains(&"kvm"), cfg!(feature = "plugin-kvm"));
        assert_eq!(
            page_ids.contains(&"kvm-share"),
            cfg!(feature = "plugin-kvm")
        );
        assert_eq!(
            page_ids.contains(&"desktop"),
            cfg!(feature = "plugin-desktop")
        );
        assert_eq!(
            page_ids.contains(&"terminal"),
            cfg!(feature = "plugin-terminal")
        );

        let cmd_names: Vec<&'static str> = host.commands().into_iter().map(|c| c.name).collect();
        assert_eq!(cmd_names.contains(&"kvm-id"), cfg!(feature = "plugin-kvm"));
        assert_eq!(
            cmd_names.contains(&"selftest"),
            cfg!(feature = "plugin-diagnostics")
        );
        assert_eq!(
            cmd_names.contains(&"rattle"),
            cfg!(feature = "plugin-rattle")
        );

        host.tick(0);
        host.tick(500);
        host.stop();
    }

    /// 三个桌面角色（controller/agent/server）现在都已真实实现；只验证未编译角色的错误语义。
    #[test]
    fn uncompiled_roles_report_not_compiled() {
        for r in Role::ALL {
            if !r.compiled() {
                assert_eq!(run(r), Err(RunError::NotCompiled(r)));
            }
        }
    }
}
