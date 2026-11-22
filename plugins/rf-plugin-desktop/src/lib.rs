//! 远程桌面插件。
//!
//! 会话类型 DesktopSession（README §5）。iOS 上只能作为观看端，被控端能力上限由 rf-platform 收窄。
//!
//! 已登记清单与会话能力；功能尚未实现，因此暂不提供页面和命令。

use rf_plugin::{Capability, CapabilitySet, Manifest, Maturity, Plugin};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.desktop",
    name: "远程桌面",
    summary: "多显示器采集、硬件/软件编解码、远程输入与宫格视图。",
    maturity: Maturity::NotImplemented,
    capabilities: CapabilitySet::EMPTY
        .with(Capability::View)
        .with(Capability::Input),
    platforms: rf_plugin::ALL_PLATFORMS,
};

#[derive(Debug, Default)]
struct Registered;

impl Plugin for Registered {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }
}

/// 创建插件实例。
pub fn plugin() -> Box<dyn Plugin> {
    Box::new(Registered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_is_consistent() {
        let p = plugin();
        let m = p.manifest();
        assert_eq!(m.id, "rustflows.desktop");
        assert!(!m.platforms.is_empty());
        assert!(!m.capabilities.is_empty());
        assert!(p.pages().is_empty() && p.commands().is_empty());
        let _ = (Capability::View, CapabilitySet::EMPTY);
    }
}
