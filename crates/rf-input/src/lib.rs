//! 输入语义与防卡键机制（README §6.1、§6.2）。
//!
//! 本 crate 是纯逻辑、sans-IO 的：时间由调用方以单调毫秒传入，不读系统时钟，
//! 不依赖任何平台 API 或线格式。
//!
//! | 不变量（README §6.2） | 实现位置 |
//! |---|---|
//! | 1. key-up 发到接收对应 key-down 的设备 | [`InputRouter`] |
//! | 2. 按键和按钮不合并、不静默丢弃 | [`InputRouter`]、[`InjectionLedger`]（丢弃都计数） |
//! | 4. 失焦、切换、断线等全部释放 | [`InputRouter::release_all`]、[`InjectionLedger::release_all`] |
//! | 5. agent 维护按键账本和看门狗 | [`InjectionLedger`]、[`Watchdog`] |
//! | 6. 心跳携带序号和按住集合摘要 | [`HeldSet::digest`] |
//! | 7. 本地退出热键永远不发送到远端 | [`InputRouter`] + [`EscapeHotkey`] |
//! | 8. 按序号去重 | [`SeqGate`] |

mod event;
mod held;
mod hid;
mod ledger;
mod router;
mod seq;
mod watchdog;

pub use event::{DisplayId, InputEvent, InvalidMouseButton, MouseButton};
pub use held::HeldSet;
pub use hid::{HidUsage, InvalidHidUsage};
pub use ledger::{InjectionLedger, LedgerStats};
pub use router::{EscapeHotkey, InputRouter, Routed};
pub use seq::{SeqGate, SeqVerdict};
pub use watchdog::Watchdog;
