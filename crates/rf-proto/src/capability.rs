//! 能力（README §11.2）。
//!
//! 线上以 u64 位图传输。来自网络的位图含未知位时整体拒绝（失败关闭），
//! 不会静默截断成已知子集。

use std::fmt;

/// 单项能力。判别值即位编号，属于线格式，不能重排。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Capability {
    /// 观看屏幕。
    View = 0,
    /// 键鼠输入。
    Input = 1,
    /// 剪贴板写入被控端。
    ClipboardIn = 2,
    /// 剪贴板从被控端读出。
    ClipboardOut = 3,
    /// 文件传入被控端。
    FileIn = 4,
    /// 文件从被控端传出。
    FileOut = 5,
    /// 终端。
    Terminal = 6,
    /// SSH 转发。
    SshForward = 7,
    /// 串口。
    Serial = 8,
    /// 音频。
    Audio = 9,
    /// 路由管理。
    RouteAdmin = 10,
    /// 帐号管理。
    AccountAdmin = 11,
    /// 设备管理。
    DeviceAdmin = 12,
}

impl Capability {
    /// 全部已知能力。
    pub const ALL: [Capability; 13] = [
        Capability::View,
        Capability::Input,
        Capability::ClipboardIn,
        Capability::ClipboardOut,
        Capability::FileIn,
        Capability::FileOut,
        Capability::Terminal,
        Capability::SshForward,
        Capability::Serial,
        Capability::Audio,
        Capability::RouteAdmin,
        Capability::AccountAdmin,
        Capability::DeviceAdmin,
    ];

    /// 对应的位。
    pub const fn bit(self) -> u64 {
        1u64 << (self as u8)
    }

    /// README 中使用的名称。
    pub const fn name(self) -> &'static str {
        match self {
            Capability::View => "view",
            Capability::Input => "input",
            Capability::ClipboardIn => "clipboard_in",
            Capability::ClipboardOut => "clipboard_out",
            Capability::FileIn => "file_in",
            Capability::FileOut => "file_out",
            Capability::Terminal => "terminal",
            Capability::SshForward => "ssh_forward",
            Capability::Serial => "serial",
            Capability::Audio => "audio",
            Capability::RouteAdmin => "route_admin",
            Capability::AccountAdmin => "account_admin",
            Capability::DeviceAdmin => "device_admin",
        }
    }
}

const KNOWN_BITS: u64 = {
    let mut bits = 0;
    let mut i = 0;
    while i < Capability::ALL.len() {
        bits |= Capability::ALL[i].bit();
        i += 1;
    }
    bits
};

/// 位图中含有未知能力位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown capability bits {0:#x}")]
pub struct UnknownCapabilityBits(pub u64);

/// 能力集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CapabilitySet(u64);

impl CapabilitySet {
    /// 空集合。
    pub const EMPTY: CapabilitySet = CapabilitySet(0);

    /// 从线上位图解析，未知位失败关闭。
    pub const fn from_wire(bits: u64) -> Result<Self, UnknownCapabilityBits> {
        let unknown = bits & !KNOWN_BITS;
        if unknown != 0 {
            Err(UnknownCapabilityBits(unknown))
        } else {
            Ok(CapabilitySet(bits))
        }
    }

    /// 线上位图。
    pub const fn to_wire(self) -> u64 {
        self.0
    }

    /// 是否包含某项能力。
    pub const fn contains(self, cap: Capability) -> bool {
        self.0 & cap.bit() != 0
    }

    /// 加入一项能力。
    #[must_use]
    pub const fn with(self, cap: Capability) -> Self {
        CapabilitySet(self.0 | cap.bit())
    }

    /// 去掉一项能力。
    #[must_use]
    pub const fn without(self, cap: Capability) -> Self {
        CapabilitySet(self.0 & !cap.bit())
    }

    /// 是否为 `other` 的子集。
    pub const fn is_subset_of(self, other: CapabilitySet) -> bool {
        self.0 & !other.0 == 0
    }

    /// 交集。
    #[must_use]
    pub const fn intersection(self, other: CapabilitySet) -> Self {
        CapabilitySet(self.0 & other.0)
    }

    /// 是否为空。
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 按位编号顺序遍历。
    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL
            .into_iter()
            .filter(move |c| self.contains(*c))
    }
}

impl FromIterator<Capability> for CapabilitySet {
    fn from_iter<I: IntoIterator<Item = Capability>>(iter: I) -> Self {
        iter.into_iter()
            .fold(CapabilitySet::EMPTY, CapabilitySet::with)
    }
}

impl fmt::Display for CapabilitySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for cap in self.iter() {
            if !first {
                f.write_str(",")?;
            }
            f.write_str(cap.name())?;
            first = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip_and_unknown_bits() {
        let set: CapabilitySet = [Capability::View, Capability::Terminal]
            .into_iter()
            .collect();
        assert_eq!(CapabilitySet::from_wire(set.to_wire()), Ok(set));
        assert_eq!(
            CapabilitySet::from_wire(set.to_wire() | 1 << 40),
            Err(UnknownCapabilityBits(1 << 40))
        );
    }

    #[test]
    fn subset_and_display() {
        let view = CapabilitySet::EMPTY.with(Capability::View);
        let both = view.with(Capability::Input);
        assert!(view.is_subset_of(both));
        assert!(!both.is_subset_of(view));
        assert_eq!(both.to_string(), "view,input");
        assert_eq!(
            both.without(Capability::View),
            CapabilitySet::EMPTY.with(Capability::Input)
        );
    }

    #[test]
    fn bits_are_distinct() {
        let all: CapabilitySet = Capability::ALL.into_iter().collect();
        assert_eq!(all.to_wire().count_ones() as usize, Capability::ALL.len());
    }
}
