//! 会话与能力核心（README §1.1、§6.2、§11.2）。
//!
//! sans-IO 设计：
//!
//! - 调用方把收到的消息和单调毫秒时间 `now` 交给会话；
//! - 会话通过 `poll_output` 产出要发送的消息、要注入的输入和要显示的 UI 事件；
//! - 调用方在 `poll_timeout` 返回的时间调用 `handle_timeout`；
//! - 会话不读时钟、不做 IO、不创建线程，因此测试是确定性的。
//!
//! 当前实现覆盖控制端与被控端之间的 C/I 通道：握手与特性协商、逐次同意、
//! 能力授权、单一输入租约、输入序号、心跳、看门狗和全部释放。

mod agent;
mod controller;
mod convert;
mod lease;

pub use agent::{
    AgentConfig, AgentOutput, AgentSession, AgentStats, ConsentDecision, ConsentErrorKind,
    ConsentRejected,
};
pub use controller::{
    ControllerConfig, ControllerOutput, ControllerSession, ControllerStats, SendInputError,
};
pub use convert::{WireInputError, event_from_wire, event_to_wire};
pub use lease::{InputLease, LeaseArbiter, LeaseBusy, SessionId};
