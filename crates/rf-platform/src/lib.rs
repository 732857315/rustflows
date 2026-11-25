//! 平台选择（README §3.1、§5.2）。
//!
//! 同一份代码按编译目标自动选用对应的 `rf-sys-*` 后端，上层代码只依赖本 crate，
//! 不直接写平台判断。
//!
//! [`OsLimits`] 描述的是**操作系统本身允许什么**，例如 iOS 不允许第三方 App
//! 向其他 App 注入输入。这些限制来自公开资料，尚未在本项目中逐项验证。
//! 平台层是否已经实现，见 [`backend_implemented`]。

pub use rf_platform_api::{
    BackendCapabilities, BackendInfo, CaptureHandler, CaptureVerdict, CapturedInput, DeviceProfile,
    DisplayDesc, EncodedVideo, FormFactor, InputCapture, InputInjector, Permission,
    PermissionState, PlatformBackend, PlatformError, ScreenFrame, ScreenRect, ScreenStream,
    VideoDecoder, VideoEncoder,
};
use rf_proto::{Capability, CapabilitySet};

#[cfg(target_os = "macos")]
use rf_sys_mac as backend;

#[cfg(target_os = "windows")]
use rf_sys_win as backend;

#[cfg(target_os = "linux")]
use rf_sys_linux as backend;

#[cfg(target_os = "android")]
use rf_sys_android as backend;

#[cfg(target_os = "ios")]
use rf_sys_ios as backend;

#[cfg(not(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    target_os = "android",
    target_os = "ios"
)))]
compile_error!("RustFlows 支持的目标操作系统为 macOS、Windows、Linux、Android、iOS");

/// 目标操作系统。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Os {
    /// macOS。
    MacOs,
    /// Windows。
    Windows,
    /// Linux（不含 Android）。
    Linux,
    /// Android。
    Android,
    /// iOS / iPadOS。
    Ios,
}

/// 被控端可以注入的输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentInput {
    /// 键盘（HID 物理键）和指针都可以注入。
    KeyboardAndPointer,
    /// 只能通过系统无障碍接口模拟触摸手势，不能注入物理键。
    GesturesOnly,
    /// 系统不提供注入接口，只能被观看。
    None,
}

/// 操作系统对各角色的限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsLimits {
    /// 被控端的输入注入能力。
    pub agent_input: AgentInput,
    /// 能否全局捕获本地键鼠（软件 KVM 的源端）。
    pub global_input_capture: bool,
    /// 能否作为常驻服务运行（Relay / Rendezvous 服务器）。
    pub long_running_service: bool,
    /// 是否有命令行入口（移动平台由 App 外壳调用库入口）。
    pub command_line: bool,
}

impl Os {
    /// 全部支持的操作系统。
    pub const ALL: [Os; 5] = [Os::MacOs, Os::Windows, Os::Linux, Os::Android, Os::Ios];

    /// 当前编译目标的操作系统。
    pub const fn current() -> Os {
        #[cfg(target_os = "macos")]
        let os = Os::MacOs;
        #[cfg(target_os = "windows")]
        let os = Os::Windows;
        #[cfg(target_os = "linux")]
        let os = Os::Linux;
        #[cfg(target_os = "android")]
        let os = Os::Android;
        #[cfg(target_os = "ios")]
        let os = Os::Ios;
        os
    }

    /// 显示名称。
    pub const fn name(self) -> &'static str {
        match self {
            Os::MacOs => "macOS",
            Os::Windows => "Windows",
            Os::Linux => "Linux",
            Os::Android => "Android",
            Os::Ios => "iOS",
        }
    }

    /// 是否为移动平台。
    pub const fn is_mobile(self) -> bool {
        matches!(self, Os::Android | Os::Ios)
    }

    /// 操作系统限制（README §5.2 平台角色矩阵）。
    pub const fn limits(self) -> OsLimits {
        match self {
            Os::MacOs | Os::Windows | Os::Linux => OsLimits {
                agent_input: AgentInput::KeyboardAndPointer,
                global_input_capture: true,
                long_running_service: true,
                command_line: true,
            },
            Os::Android => OsLimits {
                agent_input: AgentInput::GesturesOnly,
                global_input_capture: false,
                long_running_service: false,
                command_line: false,
            },
            Os::Ios => OsLimits {
                agent_input: AgentInput::None,
                global_input_capture: false,
                long_running_service: false,
                command_line: false,
            },
        }
    }

    /// 该系统上的被控端最多能授予的能力。同意框授予的能力必须与之取交集。
    ///
    /// 目前只排除操作系统明确不提供的能力；其他能力是否可用由平台后端在运行时报告。
    pub const fn agent_capability_ceiling(self) -> CapabilitySet {
        let mut all = CapabilitySet::EMPTY;
        let mut i = 0;
        while i < Capability::ALL.len() {
            all = all.with(Capability::ALL[i]);
            i += 1;
        }
        match self.limits().agent_input {
            AgentInput::None => all.without(Capability::Input),
            AgentInput::KeyboardAndPointer | AgentInput::GesturesOnly => all,
        }
    }
}

/// 当前平台后端的名称。
pub fn backend_name() -> &'static str {
    backend::INFO.name
}

/// 当前平台后端是否已实现。
pub fn backend_implemented() -> bool {
    backend::INFO.implemented
}

pub fn backend_info() -> BackendInfo {
    backend::INFO
}

/// 运行时识别到的本机设备；后端无法识别时按编译目标给出默认值。
pub fn device_profile() -> DeviceProfile {
    platform_backend().device_profile().unwrap_or_else(|| {
        let os = Os::current();
        DeviceProfile {
            os_label: os.name().to_owned(),
            model: None,
            form: match os {
                Os::Android | Os::Ios => FormFactor::Phone,
                _ => FormFactor::Computer,
            },
        }
    })
}

pub fn platform_backend() -> impl PlatformBackend {
    backend::Backend
}

pub fn permission(permission: Permission) -> PermissionState {
    platform_backend().permission(permission)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mobile_limits() {
        for os in Os::ALL {
            let l = os.limits();
            if os.is_mobile() {
                assert!(!l.command_line && !l.long_running_service && !l.global_input_capture);
            } else {
                assert_eq!(l.agent_input, AgentInput::KeyboardAndPointer);
            }
        }
    }

    #[test]
    fn ios_agent_cannot_grant_input() {
        assert!(
            !Os::Ios
                .agent_capability_ceiling()
                .contains(Capability::Input)
        );
        assert!(
            Os::Ios
                .agent_capability_ceiling()
                .contains(Capability::View)
        );
        assert!(
            Os::Android
                .agent_capability_ceiling()
                .contains(Capability::Input)
        );
    }

    #[test]
    fn current_backend_is_selected() {
        assert!(backend_name().starts_with("rf-sys-"));
        assert_eq!(backend_info().name, backend_name());
        assert_eq!(backend_implemented(), backend_info().implemented);
        assert!(!Os::current().name().is_empty());
        // 完全没有接入任何能力的后端不应声称有权限。
        if backend_info().capabilities == rf_platform_api::BackendCapabilities::NONE {
            assert_eq!(
                permission(Permission::ScreenCapture),
                PermissionState::Unsupported
            );
        }
    }
}
