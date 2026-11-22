//! RustFlows 线格式（README §10）。
//!
//! - 每条消息前有一个大端 u32 长度前缀，这是唯一手写的二进制格式；
//! - 每个逻辑通道有独立的单条消息长度上限，长度在分配内存前检查；
//! - 控制、输入等结构化消息使用 Protobuf（prost）；视频、终端字节等作为不透明载荷；
//! - 版本协商：ALPN 标识大版本，Hello 协商小版本和特性，未知 critical 特性失败关闭。
//!
//! 本 crate 不做任何 IO，不依赖 Tokio、QUIC 或 UI 类型。

pub mod account;
pub mod capability;
pub mod channel;
pub mod codec;
pub mod data;
pub mod frame;
pub mod identity;
pub mod media;
pub mod msg;
pub mod route;
pub mod terminal;
pub mod version;

pub use capability::{Capability, CapabilitySet, UnknownCapabilityBits};
pub use channel::ChannelKind;
pub use codec::{ProtoError, decode_message, encode_message};
pub use frame::{FrameDecoder, FrameError, encode_frame};
pub use identity::{AccountId, AdminKeyId, AdministratorId, DeviceId, GroupId, IdentityError};
pub use version::{LocalFeature, LocalProtocol, Negotiated, NegotiationError};
