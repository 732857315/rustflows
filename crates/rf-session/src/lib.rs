//! 设备会话：键鼠共享、远程桌面等服务共用的连接基础。
//!
//! - [`Agent`]：被控端监听、同意（含验证码）与会话，按服务配置授予能力，注入输入并推送画面；
//! - [`connect_in_background`]：控制端连接，首次核对验证码，已知设备按公钥指纹核对；
//! - [`KnownPeers`] / [`AllowedControllers`]：记住的设备；
//! - [`Screen`] 与显示器列表消息：会话激活后被控端告知自己的全部显示器；
//! - [`ClipboardSync`]、[`Outbox`]、[`FileReceiver`]：会话中的剪贴板同步与文件传输。

mod agent;
mod audio;
pub mod autostart;
mod bitrate;
mod clipboard;
mod connect;
mod file_browser;
mod files;
mod keys;
mod prefs;
mod remote_settings;
pub mod restore;
mod screen;
mod shell;
pub mod shell_presets;
mod ssh_tunnel;
mod system_ctl;
mod trust;
mod tunnel;
pub mod usb_adb;
pub mod video;
pub mod wire;

pub use agent::{Agent, AgentConn, AgentOptions, AgentWorker, ViewStarter, ViewStream};
pub use audio::{
    AudioSink, decode_audio_frame, decode_audio_set, encode_audio_frame, encode_audio_set,
    is_audio_frame,
};
pub use bitrate::{
    BitrateChange, BitrateConfig, BitrateEstimator, BitrateUpdate, CongestionSample,
};
pub use clipboard::{
    ClipboardSync, MAX_CLIPBOARD_BYTES, MAX_CLIPBOARD_PNG_BYTES, encode_clipboard_text,
    is_clipboard_message,
};
pub use connect::{
    Connecting, GitConnector, RelayTarget, RoutePlan, SessionRouter, clear_target_cooldowns,
    connect_in_background, connect_smart, connect_smart_with_policy, connect_with_relay,
    format_host_port, normalize_addr, plan_targets,
};
pub use rf_route::{
    AuthStrength, CryptoProfile, MigrationDecision, MigrationError, PathCandidate, PathId,
    PathKind as RoutePathKind, PathKindSet, PathMetrics, PathMode, PathSecurity, RouteDecision,
    RouteError, RoutePolicy, RouteReason, RouteStatus, RouteUpdate, RouterConfig, SecurityContext,
    SessionId, TickReport, Workload,
};
pub use file_browser::{
    FileBrowserMsg, OP_DELETE_REQ, OP_MKDIR_REQ, OP_RENAME_REQ, OP_SET_UPLOAD_DIR,
    RemoteDirListing, RemoteFileEntry, decode_file_browser, default_browse_dir, delete_local,
    encode_delete_req, encode_download_req, encode_list_req, encode_list_resp, encode_mkdir_req,
    encode_op_resp, encode_rename_req, encode_set_upload_dir, format_size, is_file_browser_message,
    join_remote_path, list_local_dir, mkdir_local, rename_local,
};
pub use files::{
    CHUNK, FileReceiver, MAX_FILE_BYTES, Outbox, Outgoing, downloads_dir, is_file_ack,
};
pub use keys::{CapsLockMode, KeymapConfig, KeymapProfile, LocalKeyStyle, PeerKeys};
pub use prefs::{Prefs, prefs_path};
pub use remote_settings::{
    RemoteSettingsHost, RemoteSettingsMsg, RemoteSettingsPatch, RemoteSettingsSnapshot,
    decode_remote_settings, encode_remote_settings_get, encode_remote_settings_state,
    encode_remote_settings_update, encode_remote_settings_update_resp, is_remote_settings_message,
};
pub use screen::{Screen, local_screens};
pub use shell::{
    MAX_EXEC_BYTES, SHELL_CHUNK_BYTES, ShellMsg, decode_shell, encode_shell, is_shell_message,
};
pub use ssh_tunnel::{LocalSshProxy, LoopbackAddr};
pub use system_ctl::{
    SystemCtlMsg, decode_system_ctl, encode_system_ctl, is_system_ctl_message,
};
pub use trust::{AllowedControllers, KnownPeers, host_of};
pub use tunnel::{
    ForwardSpec, ReverseSpec, TUNNEL_CHUNK_BYTES, TunnelHub, TunnelMsg, decode_tunnel,
    encode_tunnel, is_tunnel_message,
};

use rf_core::{AgentConfig, ControllerConfig};
use rf_link::{Identity, KeyStorageKind, LinkError, OsKeyStore, PathKind};
use rf_proto::CapabilitySet;
use rf_proto::msg::CloseReason;

/// 统一加载本机设备身份：
/// - 若已存在 `device.key.sealed` 或设置 `RUSTFLOWS_DPAPI=1`，使用平台封装（Windows DPAPI）；
/// - 若设置 `RUSTFLOWS_KEYCHAIN=1` 且未禁用 `RUSTFLOWS_NO_KEYCHAIN`，使用系统钥匙串（macOS Keychain / Linux Secret Service）；
/// - 否则使用 `0o600` 本地文件（保持与旧版本及 Windows SYSTEM 服务共享目录 100% 兼容，避免未签名构建反复弹出系统钥匙串窗口）。
pub fn load_device_identity(dir: &std::path::Path) -> Result<(Identity, KeyStorageKind), LinkError> {
    if dir.join("device.key.sealed").is_file() || std::env::var_os("RUSTFLOWS_DPAPI").is_some() {
        return Identity::load_or_create_with_seal(
            dir,
            rf_platform::protect_local_secret,
            rf_platform::unprotect_local_secret,
        );
    }
    if std::env::var_os("RUSTFLOWS_KEYCHAIN").is_some()
        && std::env::var_os("RUSTFLOWS_NO_KEYCHAIN").is_none()
    {
        return Identity::load_or_create_with_store(dir, "device-primary", &OsKeyStore::default());
    }
    Identity::load_or_create(dir).map(|id| (id, KeyStorageKind::PlainFile))
}

/// 按传输路径生成合适的控制端会话超时与心跳参数。
///
/// 桌面直连 / 中继采用 750ms 心跳（仍为 3000ms 看门狗的 1/4），相比 250ms 减少 67% 空闲心跳包；
/// Git 兜底通道往返延迟较高，进一步放宽超时并降低空闲心跳频率以避免无意义评论风暴。
pub fn controller_config_for(path: PathKind, requested: CapabilitySet) -> ControllerConfig {
    match path {
        PathKind::Direct | PathKind::Relay => ControllerConfig {
            requested,
            heartbeat_interval_ms: 750,
            ..ControllerConfig::default()
        },
        PathKind::P2p => ControllerConfig {
            requested,
            heartbeat_interval_ms: 1_000,
            reply_timeout_ms: 15_000,
            consent_timeout_ms: 40_000,
            ..ControllerConfig::default()
        },
        PathKind::Git => ControllerConfig {
            requested,
            heartbeat_interval_ms: 4_000,
            reply_timeout_ms: 45_000,
            consent_timeout_ms: 90_000,
            ..ControllerConfig::default()
        },
    }
}

/// 按传输路径生成合适的被控端会话超时与看门狗参数。
///
/// 桌面直连 / 中继看门狗放宽至 3 秒（心跳 250ms，12 倍余量），防止窗口在后台被系统节流定时
/// 引发误触发 InputReset 导致首拍按键丢弃，同时断联时仍迅速释放所有按住按键。
pub fn agent_config_for(path: PathKind, capability_ceiling: CapabilitySet) -> AgentConfig {
    match path {
        PathKind::Direct | PathKind::Relay => AgentConfig {
            capability_ceiling,
            watchdog_timeout_ms: 3_000,
            ..AgentConfig::default()
        },
        PathKind::P2p => AgentConfig {
            capability_ceiling,
            hello_timeout_ms: 15_000,
            consent_timeout_ms: 35_000,
            watchdog_timeout_ms: 4_000,
            ..AgentConfig::default()
        },
        PathKind::Git => AgentConfig {
            capability_ceiling,
            hello_timeout_ms: 45_000,
            consent_timeout_ms: 90_000,
            watchdog_timeout_ms: 12_000,
            ..AgentConfig::default()
        },
    }
}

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
