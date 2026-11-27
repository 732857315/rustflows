//! 控制通道（C）与输入通道（I）消息。
//!
//! 这些结构直接用 prost derive 定义，是当前线格式的唯一来源。
//! README §10.1 要求的 `.proto` 文件与 xtask 再生成流程尚未建立。
//!
//! 字段编号属于线格式：只能新增，不能复用或改变含义。

use prost::{Enumeration, Message};

/// Hello 中的一项特性声明。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct FeatureOffer {
    /// 特性名，例如 `input.hid.v1`。
    #[prost(string, tag = "1")]
    pub name: String,
    /// 对端不认识此特性时必须失败关闭。
    #[prost(bool, tag = "2")]
    pub critical: bool,
}

/// 控制端发起的第一条消息。大版本已由 ALPN 选定，这里再次携带以便校验。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct Hello {
    /// 协议大版本。
    #[prost(uint32, tag = "1")]
    pub major: u32,
    /// 协议小版本。
    #[prost(uint32, tag = "2")]
    pub minor: u32,
    /// 特性声明。
    #[prost(message, repeated, tag = "3")]
    pub features: Vec<FeatureOffer>,
    /// 请求的能力位图（见 `CapabilitySet`）。
    #[prost(uint64, tag = "4")]
    pub requested_capabilities: u64,
    /// 控制端本地会话标识。
    #[prost(uint64, tag = "5")]
    pub session_id: u64,
    /// 控制端共享 DeviceId 的原始字节。
    #[prost(bytes = "vec", tag = "6")]
    pub controller_device: Vec<u8>,
    /// 可选帐号标识；空表示纯本地配对。
    #[prost(bytes = "vec", tag = "7")]
    pub account: Vec<u8>,
    /// 不可变密码 profile 标识，按本地偏好排序。
    #[prost(string, repeated, tag = "8")]
    pub crypto_profiles: Vec<String>,
    /// 控制端的操作系统（`macos`、`windows`、`linux`、`android`、`ios`）；旧版本为空。
    /// 只用于体验上的适配（例如快捷键修饰键），不参与任何安全决定。
    #[prost(string, tag = "9")]
    pub platform: String,
}

/// 被控端对 Hello 的回复：协商结果。之后进入同意等待。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct HelloReply {
    /// 协商后的小版本。
    #[prost(uint32, tag = "1")]
    pub minor: u32,
    /// 双方都支持的特性。
    #[prost(string, repeated, tag = "2")]
    pub accepted_features: Vec<String>,
    /// 被控端共享 DeviceId 的原始字节。
    #[prost(bytes = "vec", tag = "3")]
    pub agent_device: Vec<u8>,
    /// 从 Hello.crypto_profiles 中选择的标准 profile。
    #[prost(string, tag = "4")]
    pub selected_crypto_profile: String,
    /// 被控端的操作系统，取值同 `Hello.platform`；旧版本为空。
    #[prost(string, tag = "5")]
    pub platform: String,
}

/// 被控端用户同意后实际授予的能力。只有收到这条消息后会话才激活。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct ConsentGranted {
    /// 授予的能力位图，必须是请求的子集。
    #[prost(uint64, tag = "1")]
    pub granted_capabilities: u64,
}

/// 关闭原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum CloseReason {
    /// 未指定。
    Unspecified = 0,
    /// 正常结束。
    Normal = 1,
    /// 用户拒绝。
    ConsentDenied = 2,
    /// 用户未在时限内作出决定。
    ConsentTimeout = 3,
    /// 握手超时。
    HandshakeTimeout = 4,
    /// 大版本不兼容。
    VersionMismatch = 5,
    /// 未知 critical 特性或缺少必需特性。
    FeatureMismatch = 6,
    /// 对端违反协议。
    ProtocolViolation = 7,
    /// 承载断开。
    TransportLost = 8,
    /// 本地主动断开。
    LocalDisconnect = 9,
    /// 权限或设备被撤销。
    Revoked = 10,
}

/// 关闭通知。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct Close {
    /// 关闭原因。
    #[prost(enumeration = "CloseReason", tag = "1")]
    pub reason: i32,
}

/// 被控端主动释放全部按键的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum InputResetReason {
    /// 未指定。
    Unspecified = 0,
    /// 看门狗超时。
    Watchdog = 1,
    /// 心跳中的按住集合摘要与被控端账本不一致。
    HeldDigestMismatch = 2,
    /// 输入序号出现缺口。
    SequenceGap = 3,
}

/// 被控端通知控制端：它已经释放了全部按键并暂停注入。
///
/// 控制端应清空对该被控端的按住状态，然后立即发送 `reset_ack = reset_id` 的心跳。
/// 被控端在收到该心跳之前丢弃所有输入事件：这些事件基于重置前的状态生成。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct InputReset {
    /// 原因。
    #[prost(enumeration = "InputResetReason", tag = "1")]
    pub reason: i32,
    /// 被控端最后处理（含丢弃）的输入序号。
    #[prost(uint64, tag = "2")]
    pub last_applied_seq: u64,
    /// 本会话内从 1 开始严格递增的重置编号。
    #[prost(uint64, tag = "3")]
    pub reset_id: u64,
}

/// C 通道消息。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct ControlMessage {
    /// 消息体。
    #[prost(oneof = "control_message::Body", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub body: Option<control_message::Body>,
}

/// [`ControlMessage`] 的消息体。
pub mod control_message {
    use prost::Oneof;

    /// C 通道消息体。
    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        /// 见 [`super::Hello`]。
        #[prost(message, tag = "1")]
        Hello(super::Hello),
        /// 见 [`super::HelloReply`]。
        #[prost(message, tag = "2")]
        HelloReply(super::HelloReply),
        /// 见 [`super::ConsentGranted`]。
        #[prost(message, tag = "3")]
        Consent(super::ConsentGranted),
        /// 见 [`super::Close`]。
        #[prost(message, tag = "4")]
        Close(super::Close),
        /// 见 [`super::InputReset`]。
        #[prost(message, tag = "5")]
        InputReset(super::InputReset),
        /// 多设备、多显示器拓扑更新。
        #[prost(message, tag = "6")]
        Topology(super::super::media::TopologyUpdate),
        /// 帐号、设备注册、策略和撤销消息。
        #[prost(message, tag = "7")]
        Account(super::super::account::AccountMessage),
    }
}

impl ControlMessage {
    /// 包装消息体。
    pub fn new(body: control_message::Body) -> Self {
        Self { body: Some(body) }
    }

    /// 构造关闭消息。
    pub fn close(reason: CloseReason) -> Self {
        Self::new(control_message::Body::Close(Close {
            reason: reason as i32,
        }))
    }
}

/// 物理键，USB HID Usage Page 0x07。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct Key {
    /// HID usage。
    #[prost(uint32, tag = "1")]
    pub usage: u32,
    /// true 为按下。
    #[prost(bool, tag = "2")]
    pub pressed: bool,
}

/// 鼠标按钮。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct Button {
    /// 1 左、2 右、3 中、4 后退、5 前进。
    #[prost(uint32, tag = "1")]
    pub button: u32,
    /// true 为按下。
    #[prost(bool, tag = "2")]
    pub pressed: bool,
}

/// 绝对指针位置，坐标按显示器归一化到 0..=65535。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct PointerAbsolute {
    /// 被控端稳定的 display_id。
    #[prost(uint32, tag = "1")]
    pub display_id: u32,
    /// 归一化 x。
    #[prost(uint32, tag = "2")]
    pub x: u32,
    /// 归一化 y。
    #[prost(uint32, tag = "3")]
    pub y: u32,
}

/// 相对原始增量。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct PointerRelative {
    /// x 增量。
    #[prost(sint32, tag = "1")]
    pub dx: i32,
    /// y 增量。
    #[prost(sint32, tag = "2")]
    pub dy: i32,
}

/// 滚轮。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct Wheel {
    /// 水平。
    #[prost(sint32, tag = "1")]
    pub dx: i32,
    /// 垂直。
    #[prost(sint32, tag = "2")]
    pub dy: i32,
}

/// 一个输入事件。`seq` 从 1 开始严格递增。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct InputEvent {
    /// 输入序号。
    #[prost(uint64, tag = "1")]
    pub seq: u64,
    /// 事件内容。
    #[prost(oneof = "input_event::Kind", tags = "2, 3, 4, 5, 6")]
    pub kind: Option<input_event::Kind>,
}

/// [`InputEvent`] 的内容。
pub mod input_event {
    use prost::Oneof;

    /// 事件内容。
    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Kind {
        /// 键。
        #[prost(message, tag = "2")]
        Key(super::Key),
        /// 按钮。
        #[prost(message, tag = "3")]
        Button(super::Button),
        /// 绝对指针。
        #[prost(message, tag = "4")]
        PointerAbsolute(super::PointerAbsolute),
        /// 相对指针。
        #[prost(message, tag = "5")]
        PointerRelative(super::PointerRelative),
        /// 滚轮。
        #[prost(message, tag = "6")]
        Wheel(super::Wheel),
    }
}

/// 心跳。与输入走同一条有序流：输入被延迟时心跳同样被延迟，从而触发看门狗。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct Heartbeat {
    /// 控制端最后发送的输入序号。
    #[prost(uint64, tag = "1")]
    pub last_seq: u64,
    /// 控制端视角下该被控端按住集合的摘要（见 `rf_input::HeldSet::digest`）。
    #[prost(fixed64, tag = "2")]
    pub held_digest: u64,
    /// 控制端已处理的最大 `InputReset.reset_id`，未发生过重置时为 0。
    #[prost(uint64, tag = "3")]
    pub reset_ack: u64,
}

/// I 通道消息。
#[derive(Clone, PartialEq, Eq, Message)]
pub struct InputMessage {
    /// 消息体。
    #[prost(oneof = "input_message::Body", tags = "1, 2")]
    pub body: Option<input_message::Body>,
}

/// [`InputMessage`] 的消息体。
pub mod input_message {
    use prost::Oneof;

    /// I 通道消息体。
    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        /// 输入事件。
        #[prost(message, tag = "1")]
        Event(super::InputEvent),
        /// 心跳。
        #[prost(message, tag = "2")]
        Heartbeat(super::Heartbeat),
    }
}
