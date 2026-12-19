//! 纯硬件 USB-HID 串口芯片（CH9329）零堆分配二进制帧编码器（`#![no_std]`）。
//!
//! 可配合任意廉价 CH9329 USB-HID 硬件模块（或树莓派 USB-Gadget），对**完全没有操作系统**
//! 的目标设备（BIOS / UEFI 设置界面、安装盘、恢复模式、工控裸机）实现零软件侵入的键鼠控制。
//!
//! 帧格式：`0x57 0xAB <ADDR=0x00> <CMD> <LEN> <DATA[LEN]> <SUM>`，其中 `SUM = sum(all_prev) & 0xFF`。

/// 标准 8 字节 USB HID 键盘报告命令帧总长度（14 字节）。
pub const KB_PACKET_LEN: usize = 14;
/// 绝对坐标鼠标命令帧总长度（13 字节）。
pub const ABS_MOUSE_PACKET_LEN: usize = 13;
/// 相对位移鼠标命令帧总长度（11 字节）。
pub const REL_MOUSE_PACKET_LEN: usize = 11;

const HEAD_0: u8 = 0x57;
const HEAD_1: u8 = 0xAB;
const ADDR_DEFAULT: u8 = 0x00;

const CMD_SEND_KB_GENERAL: u8 = 0x02;
const CMD_SEND_MS_ABS: u8 = 0x04;
const CMD_SEND_MS_REL: u8 = 0x05;

fn checksum(bytes: &[u8]) -> u8 {
    let mut sum = 0u8;
    for &b in bytes {
        sum = sum.wrapping_add(b);
    }
    sum
}

/// 编码 CH9329 标准键盘报告（`modifiers` 为 USB HID 修饰键位图，`keys` 最多 6 个同时按下键码）。
pub fn encode_keyboard(modifiers: u8, keys: [u8; 6]) -> [u8; KB_PACKET_LEN] {
    let mut pkt = [0u8; KB_PACKET_LEN];
    pkt[0] = HEAD_0;
    pkt[1] = HEAD_1;
    pkt[2] = ADDR_DEFAULT;
    pkt[3] = CMD_SEND_KB_GENERAL;
    pkt[4] = 8;
    pkt[5] = modifiers;
    pkt[6] = 0x00;
    pkt[7..13].copy_from_slice(&keys);
    pkt[13] = checksum(&pkt[..13]);
    pkt
}

/// 编码释放全部按键的键盘报告。
pub fn encode_keyboard_release_all() -> [u8; KB_PACKET_LEN] {
    encode_keyboard(0, [0; 6])
}

/// 编码 CH9329 绝对坐标鼠标报告（`x`/`y` 为 `0..=4095`，`buttons` 位 0=左、1=右、2=中）。
pub fn encode_mouse_abs(buttons: u8, x_norm_0_4095: u16, y_norm_0_4095: u16, wheel: i8) -> [u8; ABS_MOUSE_PACKET_LEN] {
    let x = x_norm_0_4095.min(4095).to_le_bytes();
    let y = y_norm_0_4095.min(4095).to_le_bytes();
    let mut pkt = [0u8; ABS_MOUSE_PACKET_LEN];
    pkt[0] = HEAD_0;
    pkt[1] = HEAD_1;
    pkt[2] = ADDR_DEFAULT;
    pkt[3] = CMD_SEND_MS_ABS;
    pkt[4] = 7;
    pkt[5] = 0x02; // CH9329 绝对鼠标固定子类型
    pkt[6] = buttons & 0x07;
    pkt[7] = x[0];
    pkt[8] = x[1];
    pkt[9] = y[0];
    pkt[10] = y[1];
    pkt[11] = wheel as u8;
    pkt[12] = checksum(&pkt[..12]);
    pkt
}

/// 编码 CH9329 相对位移鼠标报告（`dx`/`dy` ∈ `-127..=127`）。
pub fn encode_mouse_rel(buttons: u8, dx: i8, dy: i8, wheel: i8) -> [u8; REL_MOUSE_PACKET_LEN] {
    let mut pkt = [0u8; REL_MOUSE_PACKET_LEN];
    pkt[0] = HEAD_0;
    pkt[1] = HEAD_1;
    pkt[2] = ADDR_DEFAULT;
    pkt[3] = CMD_SEND_MS_REL;
    pkt[4] = 5;
    pkt[5] = 0x01; // CH9329 相对鼠标固定子类型
    pkt[6] = buttons & 0x07;
    pkt[7] = dx as u8;
    pkt[8] = dy as u8;
    pkt[9] = wheel as u8;
    pkt[10] = checksum(&pkt[..10]);
    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ch9329_keyboard_packet_matches_spec_checksum() {
        // 按下 'A'（HID Usage 0x04），无修饰键。
        let pkt = encode_keyboard(0x00, [0x04, 0, 0, 0, 0, 0]);
        assert_eq!(pkt[0..5], [0x57, 0xAB, 0x00, 0x02, 0x08]);
        assert_eq!(pkt[7], 0x04);
        let expected: u8 = pkt[..13].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        assert_eq!(pkt[13], expected);
    }

    #[test]
    fn ch9329_abs_mouse_clamps_coordinates_and_checksum() {
        let pkt = encode_mouse_abs(0x01, 5000, 2048, -1);
        assert_eq!(pkt[0..6], [0x57, 0xAB, 0x00, 0x04, 0x07, 0x02]);
        assert_eq!(u16::from_le_bytes([pkt[7], pkt[8]]), 4095);
        assert_eq!(u16::from_le_bytes([pkt[9], pkt[10]]), 2048);
        assert_eq!(pkt[11], 0xFF);
        let expected: u8 = pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        assert_eq!(pkt[12], expected);
    }
}
