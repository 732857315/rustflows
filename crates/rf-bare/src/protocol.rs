//! 裸机协议帧操作码、能力位图与零堆分配消息编解码（`#![no_std]`）。

/// 裸机协议版本号。
pub const BARE_PROTOCOL_VERSION: u8 = 1;

/// 未加密阶段操作码（仅限握手与设备发现）。
pub const OP_PROBE_REQ: u8 = 0x01;
/// 设备探测响应（返回名称、架构、固件版本、32 字节静态公钥与能力位图）。
pub const OP_PROBE_RESP: u8 = 0x81;
/// 1-RTT 双向认证握手请求。
pub const OP_HANDSHAKE_INIT: u8 = 0x02;
/// 1-RTT 双向认证握手响应。
pub const OP_HANDSHAKE_RESP: u8 = 0x82;
/// 加密信封（内部承载经过 ChaCha20-Poly1305 保护的会话操作码）。
pub const OP_ENCRYPTED: u8 = 0x10;
/// 明文错误提示（仅握手阶段错误，例如指纹不匹配或权限拒绝）。
pub const OP_ERROR: u8 = 0xFF;

/// 加密会话内操作码。
pub const CMD_PING: u8 = 0x20;
/// Ping 响应。
pub const CMD_PONG: u8 = 0xA0;
/// 查询设备完整信息。
pub const CMD_INFO_REQ: u8 = 0x21;
/// 设备信息响应。
pub const CMD_INFO_RESP: u8 = 0xA1;
/// 向裸机串口/控制台写入字节（可选触发立即读取回包）。
pub const CMD_SERIAL_TX: u8 = 0x22;
/// 从裸机串口/控制台读出字节。
pub const CMD_SERIAL_RX: u8 = 0xA2;
/// 读取单个 GPIO 引脚电平。
pub const CMD_GPIO_READ: u8 = 0x23;
/// GPIO 状态响应。
pub const CMD_GPIO_STATE: u8 = 0xA3;
/// 写入单个 GPIO 引脚电平。
pub const CMD_GPIO_WRITE: u8 = 0x24;
/// 注入原始 USB-HID 键盘或鼠标事件（供 BIOS / 无 OS 主机控制）。
pub const CMD_HID_INJECT: u8 = 0x25;
/// HID 注入确认。
pub const CMD_HID_ACK: u8 = 0xA5;
/// 读取指定地址内存或 MMIO 寄存器。
pub const CMD_MEM_READ: u8 = 0x26;
/// 内存数据响应。
pub const CMD_MEM_DATA: u8 = 0xA6;
/// 写入指定地址内存或 MMIO 寄存器。
pub const CMD_MEM_WRITE: u8 = 0x27;
/// 内存写入确认。
pub const CMD_MEM_ACK: u8 = 0xA7;
/// 读取裸机帧缓冲（OLED / 简易显卡）分片。
pub const CMD_FB_READ: u8 = 0x28;
/// 裸机帧缓冲数据分片响应。
pub const CMD_FB_DATA: u8 = 0xA8;
/// 执行无操作系统固件监视器命令（如 `info`、`uptime`、`regs`）。
pub const CMD_MONITOR_EXEC: u8 = 0x29;
/// 固件监视器文本响应。
pub const CMD_MONITOR_RESP: u8 = 0xA9;
/// 硬件复位 / 电源控制请求。
pub const CMD_POWER_RESET: u8 = 0x2A;
/// 会话内命令错误响应。
pub const CMD_ERR: u8 = 0xFE;

/// 裸机设备能力位图。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BareCaps(pub u64);

impl BareCaps {
    /// 空能力集。
    pub const EMPTY: Self = Self(0);
    /// 串口 / 控制台字节流。
    pub const SERIAL: u64 = 1 << 0;
    /// GPIO / 电源继电器读写。
    pub const GPIO: u64 = 1 << 1;
    /// 原始 USB-HID 键鼠注入。
    pub const HID: u64 = 1 << 2;
    /// 内存 / MMIO 只读探测。
    pub const MEM_READ: u64 = 1 << 3;
    /// 内存 / MMIO 写入调试。
    pub const MEM_WRITE: u64 = 1 << 4;
    /// 帧缓冲回读（OLED / 简易屏幕）。
    pub const FRAMEBUFFER: u64 = 1 << 5;
    /// 固件监视器命令。
    pub const MONITOR: u64 = 1 << 6;
    /// 硬件复位 / 电源开关。
    pub const POWER: u64 = 1 << 7;

    /// 包含某项能力。
    pub const fn contains(self, bit: u64) -> bool {
        (self.0 & bit) == bit
    }

    /// 组合两套能力。
    #[must_use]
    pub const fn with(self, bit: u64) -> Self {
        Self(self.0 | bit)
    }

    /// 交集。
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// 裸机设备身份与硬件元数据（全静态切片，零堆分配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BareDeviceInfo<'a> {
    /// 设备名（例如 `"esp32-s3-lab"` 或 `"bios-kvm-01"`）。
    pub name: &'a str,
    /// 目标架构（例如 `"riscv32imc"`、`"thumbv7em"`、`"wasm32"`、`"ch9329-bridge"`）。
    pub arch: &'a str,
    /// 固件版本（例如 `"1.1.0-bare"`）。
    pub firmware: &'a str,
    /// 支持的能力位图。
    pub caps: BareCaps,
    /// 可选帧缓冲宽度（像素，0 表示无帧缓冲）。
    pub fb_width: u16,
    /// 可选帧缓冲高度（像素，0 表示无帧缓冲）。
    pub fb_height: u16,
}

/// 裸机原始 HID 报告（键盘、绝对鼠标、相对鼠标或全部释放）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareHidReport {
    /// USB HID 键盘报告（修饰键 + 最多 6 键码）。
    Keyboard {
        /// HID 修饰键位图（Ctrl/Shift/Alt/Meta）。
        modifiers: u8,
        /// 当前按下的 USB HID Usage 键码。
        keys: [u8; 6],
    },
    /// 绝对坐标鼠标（`x`/`y` 为 `0..=4095`，直接兼容 CH9329 与 USB-HID Tablet）。
    MouseAbs {
        /// 按键位图（bit0 左键、bit1 右键、bit2 中键）。
        buttons: u8,
        /// 归一化横坐标 `0..=4095`。
        x: u16,
        /// 归一化纵坐标 `0..=4095`。
        y: u16,
        /// 滚轮增量。
        wheel: i8,
    },
    /// 相对位移鼠标。
    MouseRel {
        /// 按键位图。
        buttons: u8,
        /// 横向相对位移。
        dx: i8,
        /// 纵向相对位移。
        dy: i8,
        /// 滚轮增量。
        wheel: i8,
    },
    /// 释放全部按键与鼠标键。
    ReleaseAll,
}

impl BareHidReport {
    /// 编码为 9 字节定长载荷。
    pub const fn encode(self) -> [u8; 9] {
        match self {
            BareHidReport::Keyboard { modifiers, keys } => [
                0x01, modifiers, keys[0], keys[1], keys[2], keys[3], keys[4], keys[5], 0,
            ],
            BareHidReport::MouseAbs {
                buttons,
                x,
                y,
                wheel,
            } => {
                let xb = x.to_le_bytes();
                let yb = y.to_le_bytes();
                [0x02, buttons, xb[0], xb[1], yb[0], yb[1], wheel as u8, 0, 0]
            }
            BareHidReport::MouseRel {
                buttons,
                dx,
                dy,
                wheel,
            } => [0x03, buttons, dx as u8, dy as u8, wheel as u8, 0, 0, 0, 0],
            BareHidReport::ReleaseAll => [0x00, 0, 0, 0, 0, 0, 0, 0, 0],
        }
    }

    /// 从 9 字节定长载荷解码。
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 9 {
            return None;
        }
        match data[0] {
            0x00 => Some(BareHidReport::ReleaseAll),
            0x01 => Some(BareHidReport::Keyboard {
                modifiers: data[1],
                keys: [data[2], data[3], data[4], data[5], data[6], data[7]],
            }),
            0x02 => Some(BareHidReport::MouseAbs {
                buttons: data[1],
                x: u16::from_le_bytes([data[2], data[3]]),
                y: u16::from_le_bytes([data[4], data[5]]),
                wheel: data[6] as i8,
            }),
            0x03 => Some(BareHidReport::MouseRel {
                buttons: data[1],
                dx: data[2] as i8,
                dy: data[3] as i8,
                wheel: data[4] as i8,
            }),
            _ => None,
        }
    }
}

/// 将 `BareDeviceInfo` + 静态公钥编码进 `out`（用于 `OP_PROBE_RESP` 与 `CMD_INFO_RESP`）。
pub fn encode_device_info(
    info: &BareDeviceInfo<'_>,
    static_pub: &[u8; 32],
    out: &mut [u8],
) -> Option<usize> {
    let name_b = info.name.as_bytes();
    let arch_b = info.arch.as_bytes();
    let fw_b = info.firmware.as_bytes();
    if name_b.len() > 255 || arch_b.len() > 255 || fw_b.len() > 255 {
        return None;
    }
    let needed = 1 + 32 + 8 + 2 + 2 + 1 + name_b.len() + 1 + arch_b.len() + 1 + fw_b.len();
    if out.len() < needed {
        return None;
    }
    let mut pos = 0;
    out[pos] = BARE_PROTOCOL_VERSION;
    pos += 1;
    out[pos..pos + 32].copy_from_slice(static_pub);
    pos += 32;
    out[pos..pos + 8].copy_from_slice(&info.caps.0.to_le_bytes());
    pos += 8;
    out[pos..pos + 2].copy_from_slice(&info.fb_width.to_le_bytes());
    pos += 2;
    out[pos..pos + 2].copy_from_slice(&info.fb_height.to_le_bytes());
    pos += 2;

    for slice in [name_b, arch_b, fw_b] {
        out[pos] = slice.len() as u8;
        pos += 1;
        out[pos..pos + slice.len()].copy_from_slice(slice);
        pos += slice.len();
    }
    Some(pos)
}

/// 解码后的设备信息视图（零拷贝引用原载荷缓冲）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedDeviceInfo<'a> {
    /// 协议版本。
    pub version: u8,
    /// 对端 32 字节 X25519 静态公钥。
    pub static_pub: [u8; 32],
    /// 设备元信息。
    pub info: BareDeviceInfo<'a>,
}

/// 从载荷切片零拷贝解码设备信息。
pub fn decode_device_info(data: &[u8]) -> Option<DecodedDeviceInfo<'_>> {
    if data.len() < 1 + 32 + 8 + 2 + 2 + 3 {
        return None;
    }
    let version = data[0];
    let mut static_pub = [0u8; 32];
    static_pub.copy_from_slice(&data[1..33]);
    let caps = BareCaps(u64::from_le_bytes([
        data[33], data[34], data[35], data[36], data[37], data[38], data[39], data[40],
    ]));
    let fb_width = u16::from_le_bytes([data[41], data[42]]);
    let fb_height = u16::from_le_bytes([data[43], data[44]]);
    let mut pos = 45;

    let read_str = |pos: &mut usize| -> Option<&str> {
        let len = usize::from(*data.get(*pos)?);
        *pos += 1;
        let slice = data.get(*pos..*pos + len)?;
        *pos += len;
        core::str::from_utf8(slice).ok()
    };

    let name = read_str(&mut pos)?;
    let arch = read_str(&mut pos)?;
    let firmware = read_str(&mut pos)?;

    Some(DecodedDeviceInfo {
        version,
        static_pub,
        info: BareDeviceInfo {
            name,
            arch,
            firmware,
            caps,
            fb_width,
            fb_height,
        },
    })
}
