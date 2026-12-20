//! 远程设备设置管理协议（运行在已认证的 `ChannelKind::Data` 上，魔数 `b"RFRS"`）。
//!
//! 安全边界（默认关闭、最小权限）：
//! 1. 仅当被控端本机显式开启 `Prefs::allow_remote_settings = true` 时才允许查看或修改；
//! 2. 仅允许 **同一 Git 账号下的本人设备**（`AgentConn::same_account == true`），陌生设备与跨账号共享仓库设备一律拒绝；
//! 3. 永不返回任何敏感凭据（私钥、Git 访问令牌、中继口令）；
//! 4. 每次远程修改都会在被控端记录清晰提示，便于本机用户随时感知。

use std::path::Path;

use crate::autostart::{self, LaunchMode};
use crate::prefs::Prefs;

const MAGIC: &[u8; 4] = b"RFRS";
const VERSION: u8 = 1;
const OP_GET_REQ: u8 = 1;
const OP_STATE_RESP: u8 = 2;
const OP_UPDATE_REQ: u8 = 3;
const OP_UPDATE_RESP: u8 = 4;
const MAX_RFRS_BYTES: usize = 16 * 1024;
const MAX_RELAY_LEN: usize = 256;

/// 远端设备的可管理设置快照（不含任何口令/令牌）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteSettingsSnapshot {
    /// 远端设备显示名。
    pub device_name: String,
    /// 远端操作系统名称。
    pub os_label: String,
    /// 远端 RustFlows 版本号。
    pub version: String,
    /// 当前控制端是否被允许修改该设备设置。
    pub writable: bool,
    /// 不可写时的清晰中文原因（例如未开启远程修改权限，或非同账号设备）。
    pub deny_reason: String,
    /// 剪贴板同步开关。
    pub clipboard: bool,
    /// 允许接收文件与远端文件浏览。
    pub receive_files: bool,
    /// 跨系统互换 Command 与 Ctrl。
    pub swap_shortcut_keys: bool,
    /// 远程桌面新连接默认只读保护。
    pub default_view_only: bool,
    /// 键鼠越边防误触延时（毫秒，0 / 120 / 250）。
    pub kvm_edge_dwell_ms: u32,
    /// 远端是否支持开机自启。
    pub autostart_supported: bool,
    /// 远端开机自启是否开启。
    pub autostart_enabled: bool,
    /// 远端开机自启是否为静默后台被控模式。
    pub autostart_agent: bool,
    /// 远端配置的中继服务器地址（不含访问口令）。
    pub relay: String,
    /// 远端「同一账号设备免确认直连」状态（无账号上下文时为 None）。
    pub auto_accept: Option<bool>,
    /// 远端被控时是否默认开启物理黑屏防窥。
    pub privacy_screen_on_remote: bool,
    /// 远端解除远程控制后是否自动熄灭物理显示器。
    pub sleep_display_on_disconnect: bool,
    /// 远端是否允许同账号设备打开内置受控命令行（PTY / `ctl exec`）。
    pub allow_remote_shell: bool,
}

/// 一次原子远程设置修改请求（只修改 `Some(...)` 的字段）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteSettingsPatch {
    pub clipboard: Option<bool>,
    pub receive_files: Option<bool>,
    pub swap_shortcut_keys: Option<bool>,
    pub default_view_only: Option<bool>,
    pub kvm_edge_dwell_ms: Option<u32>,
    pub autostart_enabled: Option<bool>,
    pub autostart_agent: Option<bool>,
    pub relay: Option<String>,
    pub auto_accept: Option<bool>,
    pub privacy_screen_on_remote: Option<bool>,
    pub sleep_display_on_disconnect: Option<bool>,
    pub allow_remote_shell: Option<bool>,
}

/// 远程设置协议消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSettingsMsg {
    /// 控制端请求读取远端设备设置。
    GetReq,
    /// 被控端返回设置快照或拒绝原因。
    StateResp(RemoteSettingsSnapshot),
    /// 控制端请求修改一项或多项设置。
    UpdateReq(RemoteSettingsPatch),
    /// 被控端返回修改结果与最新快照。
    UpdateResp {
        ok: bool,
        message: String,
        state: Option<RemoteSettingsSnapshot>,
    },
}

/// 上层注入的远端账号/设备信息回调（用于读取设备名、读写 `auto_accept` 与通知中继变更）。
pub trait RemoteSettingsHost: Send + Sync {
    /// 当前本机名称（用于回显给控制端）。
    fn device_name(&self) -> String;
    /// 读取「同一账号设备免确认直连」开关状态。
    fn auto_accept(&self) -> Option<bool> {
        None
    }
    /// 修改「同一账号设备免确认直连」开关。
    fn set_auto_accept(&self, _on: bool) -> Result<(), String> {
        Err("该设备未启用 Git 账号管理".to_owned())
    }
    /// 中继地址发生修改后的通知（供上层同步中继与设备目录）。
    fn on_relay_updated(&self, _relay: &str) {}
}

/// 判断数据通道载荷是否属于远程设置协议。
pub fn is_remote_settings_message(payload: &[u8]) -> bool {
    payload.starts_with(MAGIC)
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&b[..usize::from(len)]);
}

fn read_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let lb = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    let len = usize::from(u16::from_be_bytes([lb[0], lb[1]]));
    let raw = buf.get(*pos..*pos + len)?;
    *pos += len;
    std::str::from_utf8(raw).ok()
}

fn push_opt_bool(out: &mut Vec<u8>, v: Option<bool>) {
    out.push(match v {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    });
}

fn read_opt_bool(buf: &[u8], pos: &mut usize) -> Option<Option<bool>> {
    let b = *buf.get(*pos)?;
    *pos += 1;
    match b {
        0 => Some(None),
        1 => Some(Some(false)),
        2 => Some(Some(true)),
        _ => None,
    }
}

fn push_snapshot(out: &mut Vec<u8>, s: &RemoteSettingsSnapshot) {
    push_str(out, &s.device_name);
    push_str(out, &s.os_label);
    push_str(out, &s.version);
    out.push(u8::from(s.writable));
    push_str(out, &s.deny_reason);
    out.push(u8::from(s.clipboard));
    out.push(u8::from(s.receive_files));
    out.push(u8::from(s.swap_shortcut_keys));
    out.push(u8::from(s.default_view_only));
    out.extend_from_slice(&s.kvm_edge_dwell_ms.to_be_bytes());
    out.push(u8::from(s.autostart_supported));
    out.push(u8::from(s.autostart_enabled));
    out.push(u8::from(s.autostart_agent));
    push_str(out, &s.relay);
    push_opt_bool(out, s.auto_accept);
    out.push(u8::from(s.privacy_screen_on_remote));
    out.push(u8::from(s.sleep_display_on_disconnect));
    out.push(u8::from(s.allow_remote_shell));
}

fn read_snapshot(buf: &[u8], pos: &mut usize) -> Option<RemoteSettingsSnapshot> {
    let device_name = read_str(buf, pos)?.to_owned();
    let os_label = read_str(buf, pos)?.to_owned();
    let version = read_str(buf, pos)?.to_owned();
    let writable = *buf.get(*pos)? != 0;
    *pos += 1;
    let deny_reason = read_str(buf, pos)?.to_owned();
    let clipboard = *buf.get(*pos)? != 0;
    *pos += 1;
    let receive_files = *buf.get(*pos)? != 0;
    *pos += 1;
    let swap_shortcut_keys = *buf.get(*pos)? != 0;
    *pos += 1;
    let default_view_only = *buf.get(*pos)? != 0;
    *pos += 1;
    let db = buf.get(*pos..*pos + 4)?;
    *pos += 4;
    let kvm_edge_dwell_ms = u32::from_be_bytes([db[0], db[1], db[2], db[3]]);
    let autostart_supported = *buf.get(*pos)? != 0;
    *pos += 1;
    let autostart_enabled = *buf.get(*pos)? != 0;
    *pos += 1;
    let autostart_agent = *buf.get(*pos)? != 0;
    *pos += 1;
    let relay = read_str(buf, pos)?.to_owned();
    let auto_accept = read_opt_bool(buf, pos)?;
    // 向后兼容旧版被控端：可选尾部字段缺失时默认 false。
    let privacy_screen_on_remote = if let Some(&b) = buf.get(*pos) {
        *pos += 1;
        b != 0
    } else {
        false
    };
    let sleep_display_on_disconnect = if let Some(&b) = buf.get(*pos) {
        *pos += 1;
        b != 0
    } else {
        false
    };
    let allow_remote_shell = if let Some(&b) = buf.get(*pos) {
        *pos += 1;
        b != 0
    } else {
        false
    };
    Some(RemoteSettingsSnapshot {
        device_name,
        os_label,
        version,
        writable,
        deny_reason,
        clipboard,
        receive_files,
        swap_shortcut_keys,
        default_view_only,
        kvm_edge_dwell_ms,
        autostart_supported,
        autostart_enabled,
        autostart_agent,
        relay,
        auto_accept,
        privacy_screen_on_remote,
        sleep_display_on_disconnect,
        allow_remote_shell,
    })
}

/// 编码获取远端设置请求。
pub fn encode_remote_settings_get() -> Vec<u8> {
    vec![MAGIC[0], MAGIC[1], MAGIC[2], MAGIC[3], VERSION, OP_GET_REQ]
}

/// 编码远端设置快照响应。
pub fn encode_remote_settings_state(state: &RemoteSettingsSnapshot) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(OP_STATE_RESP);
    push_snapshot(&mut out, state);
    out
}

/// 编码远端设置修改请求。
pub fn encode_remote_settings_update(patch: &RemoteSettingsPatch) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(OP_UPDATE_REQ);
    push_opt_bool(&mut out, patch.clipboard);
    push_opt_bool(&mut out, patch.receive_files);
    push_opt_bool(&mut out, patch.swap_shortcut_keys);
    push_opt_bool(&mut out, patch.default_view_only);
    match patch.kvm_edge_dwell_ms {
        Some(ms) => {
            out.push(1);
            out.extend_from_slice(&ms.to_be_bytes());
        }
        None => out.push(0),
    }
    push_opt_bool(&mut out, patch.autostart_enabled);
    push_opt_bool(&mut out, patch.autostart_agent);
    match &patch.relay {
        Some(r) => {
            out.push(1);
            push_str(&mut out, r);
        }
        None => out.push(0),
    }
    push_opt_bool(&mut out, patch.auto_accept);
    push_opt_bool(&mut out, patch.privacy_screen_on_remote);
    push_opt_bool(&mut out, patch.sleep_display_on_disconnect);
    push_opt_bool(&mut out, patch.allow_remote_shell);
    out
}

/// 编码远端设置修改结果响应。
pub fn encode_remote_settings_update_resp(
    ok: bool,
    message: &str,
    state: Option<&RemoteSettingsSnapshot>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(OP_UPDATE_RESP);
    out.push(u8::from(ok));
    push_str(&mut out, message);
    match state {
        Some(s) => {
            out.push(1);
            push_snapshot(&mut out, s);
        }
        None => out.push(0),
    }
    out
}

/// 解码远程设置消息。
pub fn decode_remote_settings(payload: &[u8]) -> Option<RemoteSettingsMsg> {
    if payload.len() > MAX_RFRS_BYTES {
        return None;
    }
    let rest = payload.strip_prefix(MAGIC.as_slice())?;
    let (&ver, rest) = rest.split_first()?;
    if ver != VERSION {
        return None;
    }
    let (&op, body) = rest.split_first()?;
    let mut pos = 0;
    match op {
        OP_GET_REQ => Some(RemoteSettingsMsg::GetReq),
        OP_STATE_RESP => Some(RemoteSettingsMsg::StateResp(read_snapshot(body, &mut pos)?)),
        OP_UPDATE_REQ => {
            let clipboard = read_opt_bool(body, &mut pos)?;
            let receive_files = read_opt_bool(body, &mut pos)?;
            let swap_shortcut_keys = read_opt_bool(body, &mut pos)?;
            let default_view_only = read_opt_bool(body, &mut pos)?;
            let has_dwell = *body.get(pos)?;
            pos += 1;
            let kvm_edge_dwell_ms = match has_dwell {
                0 => None,
                1 => {
                    let b = body.get(pos..pos + 4)?;
                    pos += 4;
                    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                }
                _ => return None,
            };
            let autostart_enabled = read_opt_bool(body, &mut pos)?;
            let autostart_agent = read_opt_bool(body, &mut pos)?;
            let has_relay = *body.get(pos)?;
            pos += 1;
            let relay = match has_relay {
                0 => None,
                1 => Some(read_str(body, &mut pos)?.to_owned()),
                _ => return None,
            };
            let auto_accept = read_opt_bool(body, &mut pos)?;
            let privacy_screen_on_remote = if pos < body.len() {
                read_opt_bool(body, &mut pos)?
            } else {
                None
            };
            let sleep_display_on_disconnect = if pos < body.len() {
                read_opt_bool(body, &mut pos)?
            } else {
                None
            };
            let allow_remote_shell = if pos < body.len() {
                read_opt_bool(body, &mut pos)?
            } else {
                None
            };
            Some(RemoteSettingsMsg::UpdateReq(RemoteSettingsPatch {
                clipboard,
                receive_files,
                swap_shortcut_keys,
                default_view_only,
                kvm_edge_dwell_ms,
                autostart_enabled,
                autostart_agent,
                relay,
                auto_accept,
                privacy_screen_on_remote,
                sleep_display_on_disconnect,
                allow_remote_shell,
            }))
        }
        OP_UPDATE_RESP => {
            let ok = *body.get(pos)? != 0;
            pos += 1;
            let message = read_str(body, &mut pos)?.to_owned();
            let has_state = *body.get(pos)?;
            pos += 1;
            let state = match has_state {
                0 => None,
                1 => Some(read_snapshot(body, &mut pos)?),
                _ => return None,
            };
            Some(RemoteSettingsMsg::UpdateResp { ok, message, state })
        }
        _ => None,
    }
}

/// 采集本机设置快照（严格校验同账号与本机远程管理许可；未获许可时不暴露本机偏好细节）。
pub(crate) fn build_local_snapshot(
    prefs_path: Option<&Path>,
    same_account: bool,
    host: Option<&dyn RemoteSettingsHost>,
) -> RemoteSettingsSnapshot {
    let profile = rf_platform::device_profile();
    let device_name = host
        .map(RemoteSettingsHost::device_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| profile.os_label.clone());
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));

    if !same_account {
        return RemoteSettingsSnapshot {
            device_name,
            os_label: profile.os_label,
            version,
            writable: false,
            deny_reason: "仅允许同一 Git 账号下的本人设备查看与修改远程设置（跨账号或陌生设备不可访问）"
                .to_owned(),
            ..RemoteSettingsSnapshot::default()
        };
    }

    let prefs = prefs_path.map(Prefs::load).unwrap_or_default();
    if !prefs.allow_remote_settings {
        return RemoteSettingsSnapshot {
            device_name,
            os_label: profile.os_label,
            version,
            writable: false,
            deny_reason: "对方尚未允许远程修改设置。请先在目标设备打开「设置 → 常规 → 允许同账号设备远程修改设置」。"
                .to_owned(),
            ..RemoteSettingsSnapshot::default()
        };
    }

    let auto = autostart::status();
    RemoteSettingsSnapshot {
        device_name,
        os_label: profile.os_label,
        version,
        writable: true,
        deny_reason: String::new(),
        clipboard: prefs.clipboard,
        receive_files: prefs.receive_files,
        swap_shortcut_keys: prefs.swap_shortcut_keys,
        default_view_only: prefs.default_view_only,
        kvm_edge_dwell_ms: prefs.kvm_edge_dwell_ms,
        autostart_supported: auto.supported,
        autostart_enabled: auto.enabled,
        autostart_agent: matches!(auto.mode, LaunchMode::Silent | LaunchMode::Agent),
        relay: prefs.relay,
        auto_accept: host.and_then(RemoteSettingsHost::auto_accept),
        privacy_screen_on_remote: prefs.privacy_screen_on_remote,
        sleep_display_on_disconnect: prefs.sleep_display_on_disconnect,
        allow_remote_shell: prefs.allow_remote_shell,
    }
}

/// 应用同账号控制端发来的设置补丁，返回 `(ok, 回给控制端的消息, 本机审计提示, 最新快照)`。
pub(crate) fn apply_local_patch(
    prefs_path: Option<&Path>,
    same_account: bool,
    peer_label: &str,
    host: Option<&dyn RemoteSettingsHost>,
    patch: &RemoteSettingsPatch,
) -> (bool, String, Option<String>, RemoteSettingsSnapshot) {
    if !same_account {
        let snap = build_local_snapshot(prefs_path, false, host);
        return (false, snap.deny_reason.clone(), None, snap);
    }
    let Some(path) = prefs_path else {
        let snap = build_local_snapshot(None, true, host);
        return (false, "目标设备未配置本地偏好存储路径".to_owned(), None, snap);
    };
    let mut prefs = Prefs::load(path);
    if !prefs.allow_remote_settings {
        let snap = build_local_snapshot(Some(path), true, host);
        return (false, snap.deny_reason.clone(), None, snap);
    }

    let mut changed: Vec<&'static str> = Vec::new();
    let mut prefs_dirty = false;
    let mut relay_changed = false;

    if let Some(v) = patch.clipboard
        && prefs.clipboard != v
    {
        prefs.clipboard = v;
        prefs_dirty = true;
        changed.push("剪贴板同步");
    }
    if let Some(v) = patch.receive_files
        && prefs.receive_files != v
    {
        prefs.receive_files = v;
        prefs_dirty = true;
        changed.push("文件接收");
    }
    if let Some(v) = patch.swap_shortcut_keys
        && prefs.swap_shortcut_keys != v
    {
        prefs.swap_shortcut_keys = v;
        prefs.keymap.profile = if v {
            crate::KeymapProfile::Auto
        } else {
            crate::KeymapProfile::Native
        };
        prefs_dirty = true;
        changed.push("⌘/Ctrl 互换");
    }
    if let Some(v) = patch.default_view_only
        && prefs.default_view_only != v
    {
        prefs.default_view_only = v;
        prefs_dirty = true;
        changed.push("默认只读保护");
    }
    if let Some(v) = patch.privacy_screen_on_remote
        && prefs.privacy_screen_on_remote != v
    {
        prefs.privacy_screen_on_remote = v;
        prefs_dirty = true;
        changed.push("被控默认黑屏防窥");
    }
    if let Some(v) = patch.sleep_display_on_disconnect
        && prefs.sleep_display_on_disconnect != v
    {
        prefs.sleep_display_on_disconnect = v;
        prefs_dirty = true;
        changed.push("解除控制自动熄屏");
    }
    if let Some(v) = patch.allow_remote_shell
        && prefs.allow_remote_shell != v
    {
        prefs.allow_remote_shell = v;
        prefs_dirty = true;
        changed.push("同账号远程命令行");
    }
    if let Some(ms) = patch.kvm_edge_dwell_ms {
        let clamped = ms.min(1000);
        if prefs.kvm_edge_dwell_ms != clamped {
            prefs.kvm_edge_dwell_ms = clamped;
            prefs_dirty = true;
            changed.push("越边防误触延时");
        }
    }
    if let Some(raw_relay) = &patch.relay {
        let clean: String = raw_relay
            .trim()
            .replace(['\r', '\n'], "")
            .chars()
            .take(MAX_RELAY_LEN)
            .collect();
        if !clean.is_empty() && crate::normalize_addr(&clean, rf_link::DEFAULT_RELAY_PORT).is_none()
        {
            let snap = build_local_snapshot(Some(path), true, host);
            return (false, "中继服务器地址格式无效".to_owned(), None, snap);
        }
        if prefs.relay != clean {
            prefs.relay = clean;
            prefs_dirty = true;
            relay_changed = true;
            changed.push("中继服务器");
        }
    }

    if prefs_dirty
        && let Err(e) = prefs.save(path)
    {
        let snap = build_local_snapshot(Some(path), true, host);
        return (false, format!("保存远端偏好失败：{e}"), None, snap);
    }
    if relay_changed && let Some(h) = host {
        h.on_relay_updated(&prefs.relay);
    }

    if let Some(on) = patch.auto_accept {
        match host {
            Some(h) => match h.set_auto_accept(on) {
                Ok(()) => changed.push("同账号免确认直连"),
                Err(e) => {
                    let snap = build_local_snapshot(Some(path), true, host);
                    return (false, e, None, snap);
                }
            },
            None => {
                let snap = build_local_snapshot(Some(path), true, host);
                return (
                    false,
                    "目标设备不支持远程修改账号自动同意开关".to_owned(),
                    None,
                    snap,
                );
            }
        }
    }

    if patch.autostart_enabled.is_some() || patch.autostart_agent.is_some() {
        let cur = autostart::status();
        let next_enabled = patch.autostart_enabled.unwrap_or(cur.enabled);
        let next_agent = patch
            .autostart_agent
            .unwrap_or(matches!(cur.mode, LaunchMode::Silent | LaunchMode::Agent));
        let mode = if next_agent {
            LaunchMode::Silent
        } else {
            LaunchMode::App
        };
        if let Err(e) = autostart::set(next_enabled, mode) {
            let snap = build_local_snapshot(Some(path), true, host);
            return (false, format!("修改开机自启失败：{e}"), None, snap);
        }
        changed.push("开机自动启动");
    }

    let snap = build_local_snapshot(Some(path), true, host);
    if changed.is_empty() {
        return (true, "远端设置未发生变化".to_owned(), None, snap);
    }
    let summary = changed.join("、");
    let audit = format!("你的设备「{peer_label}」已远程更新本机设置：{summary}");
    (true, format!("已更新远端设置：{summary}"), Some(audit), snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_roundtrip_and_malformed_rejection() {
        let get = encode_remote_settings_get();
        assert!(is_remote_settings_message(&get));
        assert_eq!(decode_remote_settings(&get), Some(RemoteSettingsMsg::GetReq));

        let snap = RemoteSettingsSnapshot {
            device_name: "Office Mac".to_owned(),
            os_label: "macOS".to_owned(),
            version: "v0.1.0".to_owned(),
            writable: true,
            deny_reason: String::new(),
            clipboard: true,
            receive_files: false,
            swap_shortcut_keys: true,
            default_view_only: true,
            kvm_edge_dwell_ms: 250,
            autostart_supported: true,
            autostart_enabled: true,
            autostart_agent: true,
            relay: "relay.example.com:47800".to_owned(),
            auto_accept: Some(true),
            privacy_screen_on_remote: true,
            sleep_display_on_disconnect: true,
            allow_remote_shell: true,
        };
        let encoded = encode_remote_settings_state(&snap);
        assert_eq!(
            decode_remote_settings(&encoded),
            Some(RemoteSettingsMsg::StateResp(snap.clone()))
        );

        let patch = RemoteSettingsPatch {
            clipboard: Some(false),
            kvm_edge_dwell_ms: Some(120),
            relay: Some("relay.test:47800".to_owned()),
            auto_accept: Some(false),
            ..RemoteSettingsPatch::default()
        };
        let enc_patch = encode_remote_settings_update(&patch);
        assert_eq!(
            decode_remote_settings(&enc_patch),
            Some(RemoteSettingsMsg::UpdateReq(patch))
        );

        let resp = encode_remote_settings_update_resp(true, "已更新", Some(&snap));
        assert_eq!(
            decode_remote_settings(&resp),
            Some(RemoteSettingsMsg::UpdateResp {
                ok: true,
                message: "已更新".to_owned(),
                state: Some(snap),
            })
        );

        assert_eq!(decode_remote_settings(b"RFRS\x99\x01"), None);
        assert_eq!(decode_remote_settings(b"BAD!"), None);
    }

    #[test]
    fn fail_closed_unless_same_account_and_opted_in() {
        let dir = std::env::temp_dir().join(format!("rf-rfrs-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = crate::prefs_path(&dir);

        // 1. 默认 allow_remote_settings = false：即便是同账号也拒绝写入。
        let patch = RemoteSettingsPatch {
            clipboard: Some(false),
            ..RemoteSettingsPatch::default()
        };
        let (ok, _, audit, snap) = apply_local_patch(Some(&path), true, "Peer", None, &patch);
        assert!(!ok);
        assert!(!snap.writable);
        assert!(audit.is_none());
        assert!(Prefs::load(&path).clipboard, "未授权时不应改动本地设置");

        // 2. 开启 allow_remote_settings = true，但非同账号：依然拒绝！
        let mut p = Prefs::load(&path);
        p.allow_remote_settings = true;
        p.save(&path).unwrap();
        let (ok, _, audit, snap) = apply_local_patch(Some(&path), false, "Stranger", None, &patch);
        assert!(!ok);
        assert!(!snap.writable);
        assert!(audit.is_none());
        assert!(Prefs::load(&path).clipboard, "非同账号设备绝不能修改设置");

        // 3. 同账号 + 本机显式允许：修改成功且产出审计提示！
        let (ok, msg, audit, snap) = apply_local_patch(Some(&path), true, "MyMac", None, &patch);
        assert!(ok, "{msg}");
        assert!(snap.writable);
        assert!(!snap.clipboard);
        assert!(audit.is_some_and(|a| a.contains("MyMac") && a.contains("剪贴板同步")));
        assert!(!Prefs::load(&path).clipboard);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
