//! 设备会话：键鼠共享、远程桌面等服务共用的连接基础。
//!
//! - [`Agent`]：被控端监听、同意（含验证码）与会话，按服务配置授予能力，注入输入并推送画面；
//! - [`connect_in_background`]：控制端连接，首次核对验证码，已知设备按公钥指纹核对；
//! - [`KnownPeers`] / [`AllowedControllers`]：记住的设备；
//! - [`Screen`] 与显示器列表消息：会话激活后被控端告知自己的全部显示器；
//! - [`ClipboardSync`]、[`Outbox`]、[`FileReceiver`]：会话中的剪贴板同步与文件传输。

mod agent;
mod clipboard;
mod connect;
mod files;
mod keys;
mod prefs;
mod screen;
mod ssh_tunnel;
mod trust;
pub mod wire;

pub use agent::{Agent, AgentConn, AgentOptions, ViewStarter, ViewStream};
pub use clipboard::{ClipboardSync, MAX_CLIPBOARD_BYTES, is_clipboard_message};
pub use connect::{Connecting, RelayTarget, connect_in_background, connect_with_relay, normalize_addr};
pub use files::{
    CHUNK, FileReceiver, MAX_FILE_BYTES, Outbox, Outgoing, downloads_dir, is_file_ack,
};
pub use keys::PeerKeys;
pub use prefs::{Prefs, prefs_path};
pub use screen::{Screen, local_screens};
pub use ssh_tunnel::{LocalSshProxy, LoopbackAddr};
pub use trust::{AllowedControllers, KnownPeers, host_of};

use rf_proto::msg::CloseReason;

/// 会话结束原因的提示文字。
pub fn close_text(reason: CloseReason) -> String {
    match reason {
        CloseReason::ConsentDenied => "对方拒绝了请求".to_owned(),
        CloseReason::ConsentTimeout => "对方没有在时限内回应".to_owned(),
        CloseReason::LocalDisconnect | CloseReason::Normal => "连接已结束".to_owned(),
        CloseReason::TransportLost => "连接中断".to_owned(),
        other => format!("连接已关闭（{other:?}）"),
    }
}
