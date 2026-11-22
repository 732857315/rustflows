//! RustFlows 单一程序（README §3.1）。
//!
//! 所有平台共用这一个程序：
//!
//! - 控制端、被控端、服务器、命令行入口和 UI 实现是 cargo feature，
//!   各平台的预设组合由 `cargo xtask` 维护；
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
    feature = "controller",
    not(any(feature = "ui-gpui", feature = "ui-native"))
))]
compile_error!("controller 需要至少一个 UI 实现：ui-gpui 或 ui-native");

#[cfg(not(any(feature = "controller", feature = "agent", feature = "server")))]
compile_error!("至少需要启用一个角色：controller、agent 或 server");

pub mod ffi;
mod selftest;

use std::fmt;

use rf_platform::{AgentInput, Os};

pub use selftest::{Check, SelfTestReport, run_selftest};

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
    /// 已编译的 UI 实现。
    pub ui: Vec<&'static str>,
    /// 是否包含命令行入口。
    pub cli: bool,
    /// 平台后端名称。
    pub backend: &'static str,
    /// 平台后端是否已实现。
    pub backend_implemented: bool,
}

/// 当前构建的信息。
pub fn build_info() -> BuildInfo {
    let mut ui = Vec::new();
    if cfg!(feature = "ui-gpui") {
        ui.push("gpui");
    }
    if cfg!(feature = "ui-native") {
        ui.push("native");
    }
    BuildInfo {
        version: env!("CARGO_PKG_VERSION"),
        os: Os::current(),
        arch: std::env::consts::ARCH,
        roles: Role::ALL.into_iter().filter(|r| r.compiled()).collect(),
        ui,
        cli: cfg!(feature = "cli"),
        backend: rf_platform::backend_name(),
        backend_implemented: rf_platform::backend_implemented(),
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

impl fmt::Display for BuildInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let limits = self.os.limits();
        let agent_input = match limits.agent_input {
            AgentInput::KeyboardAndPointer => "键盘和指针",
            AgentInput::GesturesOnly => "仅触摸手势（无障碍接口）",
            AgentInput::None => "系统不允许注入，只能被观看",
        };
        let yes_no = |b: bool| if b { "是" } else { "否" };
        writeln!(f, "RustFlows {}", self.version)?;
        writeln!(f, "目标平台        {} ({})", self.os.name(), self.arch)?;
        writeln!(
            f,
            "平台后端        {}（{}）",
            self.backend,
            if self.backend_implemented {
                "已实现"
            } else {
                "未实现"
            }
        )?;
        writeln!(f, "已编译角色      {}", join(&self.roles))?;
        writeln!(f, "UI 实现         {}", join(&self.ui))?;
        writeln!(f, "命令行入口      {}", yes_no(self.cli))?;
        writeln!(f, "被控端输入      {agent_input}")?;
        write!(f, "全局键鼠捕获    {}", yes_no(limits.global_input_capture))
    }
}

/// 启动角色失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    /// 本构建未包含该角色。
    #[error("此构建未包含 {0} 角色，请换用包含它的编译配置")]
    NotCompiled(Role),
    /// 角色尚未实现。
    #[error("{0} 角色尚未实现")]
    NotImplemented(Role),
}

/// 启动一个角色。桌面平台由 `main` 调用，移动平台由 App 外壳通过 FFI 调用。
pub fn run(role: Role) -> Result<(), RunError> {
    if !role.compiled() {
        return Err(RunError::NotCompiled(role));
    }
    Err(RunError::NotImplemented(role))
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
        assert_eq!(info.ui.contains(&"gpui"), cfg!(feature = "ui-gpui"));
        assert!(info.to_string().contains(info.os.name()));
    }

    #[test]
    fn run_reports_honestly() {
        for r in Role::ALL {
            let expected = if r.compiled() {
                RunError::NotImplemented(r)
            } else {
                RunError::NotCompiled(r)
            };
            assert_eq!(run(r), Err(expected));
        }
    }
}
