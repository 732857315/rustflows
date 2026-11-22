//! 逻辑通道（README §10.2）。
//!
//! 通道身份由承载层决定（例如 QUIC 流），不写进帧里。表中“优先级”只指网络 QoS
//! 和资源调度，不是产品功能优先级。

const KIB: u32 = 1024;
const MIB: u32 = 1024 * 1024;

/// README §10.2 定义的八个逻辑通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ChannelKind {
    /// C：Hello、能力、同意、拓扑、路径和关闭原因。
    Control,
    /// I：输入事件、序号、心跳和按键摘要。
    Input,
    /// V：多显示器视频。
    Video,
    /// T：SSH/PTY/终端字节和大小调整。
    Terminal,
    /// A：远程音频。
    Audio,
    /// D：光标、剪贴板和小数据。
    Data,
    /// F：文件与 SFTP。
    File,
    /// R：Rendezvous、候选、路径测量与迁移。
    Rendezvous,
}

impl ChannelKind {
    /// 全部通道。
    pub const ALL: [ChannelKind; 8] = [
        ChannelKind::Control,
        ChannelKind::Input,
        ChannelKind::Video,
        ChannelKind::Terminal,
        ChannelKind::Audio,
        ChannelKind::Data,
        ChannelKind::File,
        ChannelKind::Rendezvous,
    ];

    /// README 中使用的单字母代号。
    pub const fn code(self) -> char {
        match self {
            ChannelKind::Control => 'C',
            ChannelKind::Input => 'I',
            ChannelKind::Video => 'V',
            ChannelKind::Terminal => 'T',
            ChannelKind::Audio => 'A',
            ChannelKind::Data => 'D',
            ChannelKind::File => 'F',
            ChannelKind::Rendezvous => 'R',
        }
    }

    /// 单条消息载荷（不含 4 字节长度前缀）的长度上限。
    ///
    /// 这些是初始值，尚未经过测量。视频上限需不小于预期最大关键帧，
    /// 需要用实际编码器输出校准。
    pub const fn max_frame_len(self) -> u32 {
        match self {
            ChannelKind::Control => 64 * KIB,
            ChannelKind::Input => 4 * KIB,
            ChannelKind::Video => 16 * MIB,
            ChannelKind::Terminal => 256 * KIB,
            ChannelKind::Audio => 64 * KIB,
            ChannelKind::Data => MIB,
            ChannelKind::File => MIB,
            ChannelKind::Rendezvous => 16 * KIB,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique() {
        let mut codes: Vec<char> = ChannelKind::ALL.iter().map(|c| c.code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ChannelKind::ALL.len());
    }

    #[test]
    fn input_limit_is_strictest() {
        let input = ChannelKind::Input.max_frame_len();
        assert!(ChannelKind::ALL.iter().all(|c| c.max_frame_len() >= input));
    }
}
