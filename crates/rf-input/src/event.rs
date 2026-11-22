//! 与线格式无关的输入事件。远程视图窗口输入和全局 KVM 输入共用这一模型。

use crate::hid::HidUsage;

/// 被控端稳定的显示器标识（README §6.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DisplayId(pub u32);

/// 不认识的按钮编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid mouse button {0}")]
pub struct InvalidMouseButton(pub u32);

/// 鼠标按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MouseButton {
    /// 左键。
    Left,
    /// 右键。
    Right,
    /// 中键。
    Middle,
    /// 后退。
    Back,
    /// 前进。
    Forward,
}

impl MouseButton {
    /// 线上编号。
    pub const fn to_wire(self) -> u32 {
        match self {
            MouseButton::Left => 1,
            MouseButton::Right => 2,
            MouseButton::Middle => 3,
            MouseButton::Back => 4,
            MouseButton::Forward => 5,
        }
    }

    /// 从线上编号解析。
    pub const fn from_wire(v: u32) -> Result<Self, InvalidMouseButton> {
        match v {
            1 => Ok(MouseButton::Left),
            2 => Ok(MouseButton::Right),
            3 => Ok(MouseButton::Middle),
            4 => Ok(MouseButton::Back),
            5 => Ok(MouseButton::Forward),
            _ => Err(InvalidMouseButton(v)),
        }
    }
}

/// 一个输入事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// 物理键。
    Key {
        /// HID usage。
        usage: HidUsage,
        /// true 为按下。
        pressed: bool,
    },
    /// 鼠标按钮。
    Button {
        /// 按钮。
        button: MouseButton,
        /// true 为按下。
        pressed: bool,
    },
    /// 绝对指针，坐标按显示器归一化到 0..=65535。
    PointerAbsolute {
        /// 目标显示器。
        display: DisplayId,
        /// 归一化 x。
        x: u16,
        /// 归一化 y。
        y: u16,
    },
    /// 相对原始增量。
    PointerRelative {
        /// x 增量。
        dx: i32,
        /// y 增量。
        dy: i32,
    },
    /// 滚轮。
    Wheel {
        /// 水平。
        dx: i32,
        /// 垂直。
        dy: i32,
    },
}

impl InputEvent {
    /// 按下键。
    pub const fn key_down(usage: HidUsage) -> Self {
        InputEvent::Key {
            usage,
            pressed: true,
        }
    }

    /// 松开键。
    pub const fn key_up(usage: HidUsage) -> Self {
        InputEvent::Key {
            usage,
            pressed: false,
        }
    }

    /// 按下按钮。
    pub const fn button_down(button: MouseButton) -> Self {
        InputEvent::Button {
            button,
            pressed: true,
        }
    }

    /// 松开按钮。
    pub const fn button_up(button: MouseButton) -> Self {
        InputEvent::Button {
            button,
            pressed: false,
        }
    }

    /// 是否为按下/松开状态事件（键或按钮）。这类事件永远不合并、不静默丢弃。
    pub const fn is_state_change(&self) -> bool {
        matches!(self, InputEvent::Key { .. } | InputEvent::Button { .. })
    }
}
