//! 远程音频插件。
//!
//! 会话类型 AudioSession（README §1、§10.2）。
//!
//! 已登记清单与会话能力；功能尚未实现，因此暂不提供页面和命令。

use rf_plugin::{Capability, CapabilitySet, Manifest, Maturity, Plugin};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.audio",
    name: "远程音频",
    summary: "被控端声音采集、编码与抖动缓冲播放。",
    maturity: Maturity::NotImplemented,
    capabilities: CapabilitySet::EMPTY.with(Capability::Audio),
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
        assert_eq!(m.id, "rustflows.audio");
        assert!(!m.platforms.is_empty());
        assert!(!m.capabilities.is_empty());
        assert!(p.pages().is_empty() && p.commands().is_empty());
        let _ = (Capability::View, CapabilitySet::EMPTY);
    }
}
