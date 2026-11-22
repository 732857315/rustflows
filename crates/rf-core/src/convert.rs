//! 线格式输入事件与 `rf_input::InputEvent` 之间的转换。来自网络的事件全部校验。

use rf_input::{DisplayId, HidUsage, InputEvent, InvalidHidUsage, InvalidMouseButton, MouseButton};
use rf_proto::msg::{self, input_event::Kind};

/// 线上输入事件不合法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WireInputError {
    /// 没有事件内容。
    #[error("input event has no body")]
    Empty,
    /// 序号 0 保留。
    #[error("input sequence number 0 is reserved")]
    ZeroSeq,
    /// HID usage 不合法。
    #[error(transparent)]
    Usage(#[from] InvalidHidUsage),
    /// 按钮不合法。
    #[error(transparent)]
    Button(#[from] InvalidMouseButton),
    /// 归一化坐标超出 0..=65535。
    #[error("normalized coordinate out of range")]
    CoordinateOutOfRange,
}

/// 解析并校验一个线上事件，返回 `(seq, event)`。
pub fn event_from_wire(ev: &msg::InputEvent) -> Result<(u64, InputEvent), WireInputError> {
    if ev.seq == 0 {
        return Err(WireInputError::ZeroSeq);
    }
    let kind = ev.kind.as_ref().ok_or(WireInputError::Empty)?;
    let event = match kind {
        Kind::Key(k) => InputEvent::Key {
            usage: HidUsage::from_wire(k.usage)?,
            pressed: k.pressed,
        },
        Kind::Button(b) => InputEvent::Button {
            button: MouseButton::from_wire(b.button)?,
            pressed: b.pressed,
        },
        Kind::PointerAbsolute(p) => InputEvent::PointerAbsolute {
            display: DisplayId(p.display_id),
            x: u16::try_from(p.x).map_err(|_| WireInputError::CoordinateOutOfRange)?,
            y: u16::try_from(p.y).map_err(|_| WireInputError::CoordinateOutOfRange)?,
        },
        Kind::PointerRelative(p) => InputEvent::PointerRelative { dx: p.dx, dy: p.dy },
        Kind::Wheel(w) => InputEvent::Wheel { dx: w.dx, dy: w.dy },
    };
    Ok((ev.seq, event))
}

/// 生成线上事件。
pub fn event_to_wire(seq: u64, ev: &InputEvent) -> msg::InputEvent {
    let kind = match *ev {
        InputEvent::Key { usage, pressed } => Kind::Key(msg::Key {
            usage: u32::from(usage.get()),
            pressed,
        }),
        InputEvent::Button { button, pressed } => Kind::Button(msg::Button {
            button: button.to_wire(),
            pressed,
        }),
        InputEvent::PointerAbsolute { display, x, y } => {
            Kind::PointerAbsolute(msg::PointerAbsolute {
                display_id: display.0,
                x: u32::from(x),
                y: u32::from(y),
            })
        }
        InputEvent::PointerRelative { dx, dy } => {
            Kind::PointerRelative(msg::PointerRelative { dx, dy })
        }
        InputEvent::Wheel { dx, dy } => Kind::Wheel(msg::Wheel { dx, dy }),
    };
    msg::InputEvent {
        seq,
        kind: Some(kind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let events = [
            InputEvent::key_down(HidUsage::A),
            InputEvent::button_up(MouseButton::Forward),
            InputEvent::PointerAbsolute {
                display: DisplayId(7),
                x: 65535,
                y: 0,
            },
            InputEvent::PointerRelative { dx: -3, dy: 9 },
            InputEvent::Wheel { dx: 0, dy: -120 },
        ];
        for (i, e) in events.iter().enumerate() {
            let seq = i as u64 + 1;
            assert_eq!(event_from_wire(&event_to_wire(seq, e)), Ok((seq, *e)));
        }
    }

    #[test]
    fn rejects_malformed() {
        let mut w = event_to_wire(1, &InputEvent::key_down(HidUsage::A));
        w.seq = 0;
        assert_eq!(event_from_wire(&w), Err(WireInputError::ZeroSeq));

        let w = msg::InputEvent { seq: 1, kind: None };
        assert_eq!(event_from_wire(&w), Err(WireInputError::Empty));

        let w = msg::InputEvent {
            seq: 1,
            kind: Some(Kind::Key(msg::Key {
                usage: 0x01,
                pressed: true,
            })),
        };
        assert!(matches!(event_from_wire(&w), Err(WireInputError::Usage(_))));

        let w = msg::InputEvent {
            seq: 1,
            kind: Some(Kind::Button(msg::Button {
                button: 9,
                pressed: true,
            })),
        };
        assert!(matches!(
            event_from_wire(&w),
            Err(WireInputError::Button(_))
        ));

        let w = msg::InputEvent {
            seq: 1,
            kind: Some(Kind::PointerAbsolute(msg::PointerAbsolute {
                display_id: 0,
                x: 65536,
                y: 0,
            })),
        };
        assert_eq!(
            event_from_wire(&w),
            Err(WireInputError::CoordinateOutOfRange)
        );
    }
}
