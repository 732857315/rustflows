//! 受控系统操作、音量控制与设备元信息协议（运行在已认证的 `ChannelKind::Data` 上，魔数 `b"RFSY"`）。
//!
//! 全部操作均在被控端调用真实系统 API（如 `LockWorkStation`、`SendSAS`、`IAudioEndpointVolume`、
//! `CGSession`、`osascript`、`loginctl`、`wpctl`），绝不使用 `SendInput` 假模拟按键。

use rf_platform::{AudioVolume, SystemAction};

const MAGIC: &[u8; 4] = b"RFSY";
const OP_ACTION_REQ: u8 = 1;
const OP_ACTION_RESP: u8 = 2;
const OP_VOL_GET_REQ: u8 = 3;
const OP_VOL_SET_REQ: u8 = 4;
const OP_VOL_RESP: u8 = 5;
const OP_INFO_REQ: u8 = 6;
const OP_INFO_RESP: u8 = 7;

const MAX_MSG_BYTES: usize = 64 * 1024;

/// `RFSY` 协议消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemCtlMsg {
    /// 请求执行系统级操作（锁屏、休眠、重启、关机、`Ctrl+Alt+Del`）。
    ActionReq(SystemAction),
    /// 系统级操作执行结果。
    ActionResp {
        /// 对应操作。
        action: SystemAction,
        /// 是否成功。
        ok: bool,
        /// 面向用户的中文结果或失败原因。
        message: String,
    },
    /// 请求读取主输出音量与静音状态。
    VolumeGetReq,
    /// 请求设置主输出音量和/或静音状态。
    VolumeSetReq {
        /// 新的音量百分比（`0..=100`）；`None` 表示保持不变。
        percent: Option<u8>,
        /// 新的静音状态；`None` 表示保持不变。
        muted: Option<bool>,
    },
    /// 音量读取或设置响应。
    VolumeResp {
        /// 是否成功。
        ok: bool,
        /// 当前音量状态。
        volume: AudioVolume,
        /// 附加提示或错误原因。
        message: String,
    },
    /// 请求读取被控端运行信息（JSON）。
    InfoReq,
    /// 被控端运行信息 JSON 字符串。
    InfoResp(String),
}

/// 判断数据通道载荷是否属于 `RFSY` 系统控制协议。
pub fn is_system_ctl_message(payload: &[u8]) -> bool {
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

/// 编码一条 `RFSY` 消息。
pub fn encode_system_ctl(msg: &SystemCtlMsg) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(MAGIC);
    match msg {
        SystemCtlMsg::ActionReq(action) => {
            out.push(OP_ACTION_REQ);
            out.push(*action as u8);
        }
        SystemCtlMsg::ActionResp {
            action,
            ok,
            message,
        } => {
            out.push(OP_ACTION_RESP);
            out.push(*action as u8);
            out.push(u8::from(*ok));
            push_str(&mut out, message);
        }
        SystemCtlMsg::VolumeGetReq => {
            out.push(OP_VOL_GET_REQ);
        }
        SystemCtlMsg::VolumeSetReq { percent, muted } => {
            out.push(OP_VOL_SET_REQ);
            let mut flags = 0u8;
            if percent.is_some() {
                flags |= 1;
            }
            if let Some(m) = muted {
                flags |= 2;
                if *m {
                    flags |= 4;
                }
            }
            out.push(flags);
            out.push(percent.unwrap_or(0).min(100));
        }
        SystemCtlMsg::VolumeResp {
            ok,
            volume,
            message,
        } => {
            out.push(OP_VOL_RESP);
            out.push(u8::from(*ok));
            out.push(volume.percent.min(100));
            out.push(u8::from(volume.muted));
            push_str(&mut out, message);
        }
        SystemCtlMsg::InfoReq => {
            out.push(OP_INFO_REQ);
        }
        SystemCtlMsg::InfoResp(json) => {
            out.push(OP_INFO_RESP);
            push_str(&mut out, json);
        }
    }
    out
}

/// 解码一条 `RFSY` 消息。
pub fn decode_system_ctl(payload: &[u8]) -> Option<SystemCtlMsg> {
    if payload.len() > MAX_MSG_BYTES {
        return None;
    }
    let rest = payload.strip_prefix(MAGIC.as_slice())?;
    let (&op, body) = rest.split_first()?;
    let mut pos = 0;
    match op {
        OP_ACTION_REQ => Some(SystemCtlMsg::ActionReq(SystemAction::from_u8(
            *body.first()?,
        )?)),
        OP_ACTION_RESP => {
            let action = SystemAction::from_u8(*body.first()?)?;
            let ok = *body.get(1)? != 0;
            pos = 2;
            let message = read_str(body, &mut pos)?.to_owned();
            Some(SystemCtlMsg::ActionResp {
                action,
                ok,
                message,
            })
        }
        OP_VOL_GET_REQ => Some(SystemCtlMsg::VolumeGetReq),
        OP_VOL_SET_REQ => {
            let flags = *body.first()?;
            let pct = *body.get(1)?;
            let percent = (flags & 1 != 0).then_some(pct.min(100));
            let muted = (flags & 2 != 0).then_some(flags & 4 != 0);
            Some(SystemCtlMsg::VolumeSetReq { percent, muted })
        }
        OP_VOL_RESP => {
            let ok = *body.first()? != 0;
            let percent = (*body.get(1)?).min(100);
            let muted = *body.get(2)? != 0;
            pos = 3;
            let message = read_str(body, &mut pos)?.to_owned();
            Some(SystemCtlMsg::VolumeResp {
                ok,
                volume: AudioVolume { percent, muted },
                message,
            })
        }
        OP_INFO_REQ => Some(SystemCtlMsg::InfoReq),
        OP_INFO_RESP => {
            let json = read_str(body, &mut pos)?.to_owned();
            Some(SystemCtlMsg::InfoResp(json))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_ctl_roundtrips_all_variants() {
        let cases = [
            SystemCtlMsg::ActionReq(SystemAction::LockScreen),
            SystemCtlMsg::ActionResp {
                action: SystemAction::SendSas,
                ok: false,
                message: "需要系统服务".into(),
            },
            SystemCtlMsg::VolumeGetReq,
            SystemCtlMsg::VolumeSetReq {
                percent: Some(65),
                muted: Some(true),
            },
            SystemCtlMsg::VolumeResp {
                ok: true,
                volume: AudioVolume {
                    percent: 65,
                    muted: false,
                },
                message: String::new(),
            },
            SystemCtlMsg::InfoReq,
            SystemCtlMsg::InfoResp(r#"{"version":"0.5.0"}"#.into()),
        ];
        for msg in cases {
            let raw = encode_system_ctl(&msg);
            assert!(is_system_ctl_message(&raw));
            assert_eq!(decode_system_ctl(&raw), Some(msg));
        }
    }
}
