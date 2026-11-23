//! 连接上的消息：会话控制与输入使用 rf-proto 的 protobuf 消息，被控端的显示器列表使用一条小的二进制消息。

use prost::Message;
use rf_link::{ChannelKind, Link};
use rf_proto::msg::{ControlMessage, InputMessage};

use crate::screen::Screen;

const DISPLAYS_MAGIC: &[u8; 7] = b"RFKVMD2";
/// 一台设备最多上报的显示器数量。
const MAX_DISPLAYS: usize = 16;
const ENTRY: usize = 4 + 4 + 4 + 4 + 4 + 1;
const MAX_COORD: i32 = 1 << 20;

/// 发送会话控制消息。
pub fn send_control(link: &Link, msg: &ControlMessage) {
    let _ = link.send(ChannelKind::Control, msg.encode_to_vec());
}

/// 发送输入消息。
pub fn send_input(link: &Link, msg: &InputMessage) {
    let _ = link.send(ChannelKind::Input, msg.encode_to_vec());
}

/// 解析会话控制消息。
pub fn decode_control(bytes: &[u8]) -> Option<ControlMessage> {
    ControlMessage::decode(bytes).ok()
}

/// 解析输入消息。
pub fn decode_input(bytes: &[u8]) -> Option<InputMessage> {
    InputMessage::decode(bytes).ok()
}

/// 被控端的全部显示器（系统全局坐标，逻辑点）。
pub fn encode_displays(screens: &[Screen]) -> Vec<u8> {
    let screens = &screens[..screens.len().min(MAX_DISPLAYS)];
    let mut out = DISPLAYS_MAGIC.to_vec();
    out.push(screens.len() as u8);
    for s in screens {
        out.extend_from_slice(&s.id.to_be_bytes());
        out.extend_from_slice(&(s.x.round() as i32).to_be_bytes());
        out.extend_from_slice(&(s.y.round() as i32).to_be_bytes());
        out.extend_from_slice(&(s.w.round() as u32).to_be_bytes());
        out.extend_from_slice(&(s.h.round() as u32).to_be_bytes());
        out.push(u8::from(s.primary));
    }
    out
}

/// 解析对方上报的显示器；数量、尺寸、坐标越界或彼此重叠时整条拒绝。
pub fn decode_displays(bytes: &[u8]) -> Option<Vec<Screen>> {
    let rest = bytes.strip_prefix(DISPLAYS_MAGIC.as_slice())?;
    let (&count, body) = rest.split_first()?;
    let count = usize::from(count);
    if count == 0 || count > MAX_DISPLAYS || body.len() != count * ENTRY {
        return None;
    }
    let u32_at = |b: &[u8], i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut screens = Vec::with_capacity(count);
    for e in body.chunks_exact(ENTRY) {
        let (x, y) = (u32_at(e, 4) as i32, u32_at(e, 8) as i32);
        let (w, h) = (u32_at(e, 12), u32_at(e, 16));
        if !(1..=16_384).contains(&w)
            || !(1..=16_384).contains(&h)
            || !(-MAX_COORD..=MAX_COORD).contains(&x)
            || !(-MAX_COORD..=MAX_COORD).contains(&y)
            || e[20] > 1
        {
            return None;
        }
        screens.push(Screen {
            id: u32_at(e, 0),
            x: f64::from(x),
            y: f64::from(y),
            w: f64::from(w),
            h: f64::from(h),
            primary: e[20] == 1,
        });
    }
    let distinct = screens.iter().enumerate().all(|(i, a)| {
        screens[i + 1..]
            .iter()
            .all(|b| a.id != b.id && !a.overlaps(b))
    });
    distinct.then_some(screens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u32, x: f64, y: f64, w: f64, h: f64, primary: bool) -> Screen {
        Screen {
            id,
            x,
            y,
            w,
            h,
            primary,
        }
    }

    #[test]
    fn displays_roundtrip_and_limits() {
        let screens = vec![
            screen(1, 0.0, 0.0, 1512.0, 982.0, true),
            screen(4, -1920.0, -98.0, 1920.0, 1080.0, false),
        ];
        assert_eq!(
            decode_displays(&encode_displays(&screens)),
            Some(screens.clone())
        );
        assert_eq!(decode_displays(&encode_displays(&[])), None);
        assert_eq!(decode_displays(b"nope"), None);
        let mut truncated = encode_displays(&screens);
        truncated.pop();
        assert_eq!(decode_displays(&truncated), None);
        let zero = vec![screen(1, 0.0, 0.0, 0.0, 10.0, true)];
        assert_eq!(decode_displays(&encode_displays(&zero)), None);
        let overlapping = vec![
            screen(1, 0.0, 0.0, 100.0, 100.0, true),
            screen(2, 50.0, 50.0, 100.0, 100.0, false),
        ];
        assert_eq!(decode_displays(&encode_displays(&overlapping)), None);
        let duplicate = vec![
            screen(1, 0.0, 0.0, 100.0, 100.0, true),
            screen(1, 100.0, 0.0, 100.0, 100.0, false),
        ];
        assert_eq!(decode_displays(&encode_displays(&duplicate)), None);
    }
}
