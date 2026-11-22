//! 剪贴板与文件插件。
//!
//! 会话类型 TransferSession（README §1、§10.2）。
//!
//! 已登记清单与会话能力；功能尚未实现，因此暂不提供页面和命令。

use rf_plugin::{Capability, CapabilitySet, Manifest, Maturity, Plugin};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.transfer",
    name: "剪贴板与文件",
    summary: "文本/文件剪贴板与文件传输，按方向独立授权。",
    maturity: Maturity::NotImplemented,
    capabilities: CapabilitySet::EMPTY
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn)
        .with(Capability::FileOut),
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
        assert_eq!(m.id, "rustflows.transfer");
        assert!(!m.platforms.is_empty());
        assert!(!m.capabilities.is_empty());
        assert!(p.pages().is_empty() && p.commands().is_empty());
        let _ = (Capability::View, CapabilitySet::EMPTY);
    }
}
