//! 零堆分配 COBS（Consistent Overhead Byte Stuffing）+ CRC32C 字节流成帧。
//!
//! 帧线格式：`COBS(payload || crc32c_le4) || 0x00`。
//! 适用于任意无边界字节传输（UART 串口、SPI、USB-CDC、BLE GATT、原始以太网帧、TCP/Pipe），
//! 在丢包、复位、热插拔或中途接入后遇到下一个 `0x00` 定界符即可立即重新同步。

/// 帧编解码错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// 输出缓冲区容量不足。
    BufferTooSmall,
    /// COBS 编码非法（出现提前终止或非法偏移）。
    InvalidCobs,
    /// 帧长度短于最小 4 字节 CRC32C 校验尾。
    TooShort,
    /// CRC32C 校验失败（线路噪声或截断）。
    BadCrc,
    /// 接收缓冲溢出，已丢弃当前损坏帧并等待下一个 `0x00` 重同步。
    Overflow,
}

/// 计算 Castagnoli CRC32C（多项式 `0x82F6_3B78`，零查表占用，极小 Flash 体积）。
pub const fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut i = 0;
    while i < data.len() {
        crc ^= data[i] as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
            bit += 1;
        }
        i += 1;
    }
    !crc
}

/// 计算指定载荷经过 CRC32C + COBS + `0x00` 定界符后的最坏编码长度。
pub const fn max_encoded_len(payload_len: usize) -> usize {
    let raw = payload_len + 4;
    raw + (raw / 254) + 2
}

/// 将原始载荷附加 CRC32C 后做 COBS 编码并写入尾部 `0x00` 定界符。
///
/// 返回写入 `out` 的总字节数；绝不分配堆内存。
pub fn encode_frame(payload: &[u8], out: &mut [u8]) -> Result<usize, FrameError> {
    let crc = crc32c(payload).to_le_bytes();
    let total_raw = payload.len() + 4;
    if out.len() < max_encoded_len(payload.len()) {
        // 仍可尝试按实际所需检查，但预检可保证循环内永不越界。
        if out.len() < total_raw + 2 {
            return Err(FrameError::BufferTooSmall);
        }
    }

    let mut code_idx = 0usize;
    let mut write_idx = 1usize;
    let mut code = 1u8;

    let mut push_byte = |b: u8, out: &mut [u8]| -> Result<(), FrameError> {
        if b == 0 {
            if code_idx >= out.len() {
                return Err(FrameError::BufferTooSmall);
            }
            out[code_idx] = code;
            code_idx = write_idx;
            write_idx += 1;
            code = 1;
        } else {
            if write_idx >= out.len() {
                return Err(FrameError::BufferTooSmall);
            }
            out[write_idx] = b;
            write_idx += 1;
            code = code.wrapping_add(1);
            if code == 0xFF {
                if code_idx >= out.len() {
                    return Err(FrameError::BufferTooSmall);
                }
                out[code_idx] = code;
                code_idx = write_idx;
                write_idx += 1;
                code = 1;
            }
        }
        Ok(())
    };

    for &b in payload {
        push_byte(b, out)?;
    }
    for &b in &crc {
        push_byte(b, out)?;
    }

    if code_idx >= out.len() || write_idx >= out.len() {
        return Err(FrameError::BufferTooSmall);
    }
    out[code_idx] = code;
    out[write_idx] = 0x00;
    Ok(write_idx + 1)
}

/// 将单帧 COBS 编码数据（不含尾部 `0x00`）原地或跨缓冲解码并验证 CRC32C。
pub fn decode_frame(encoded: &[u8], out: &mut [u8]) -> Result<usize, FrameError> {
    if encoded.is_empty() {
        return Err(FrameError::TooShort);
    }
    let mut read_idx = 0usize;
    let mut write_idx = 0usize;

    while read_idx < encoded.len() {
        let code = encoded[read_idx];
        if code == 0 {
            return Err(FrameError::InvalidCobs);
        }
        read_idx += 1;
        let block_len = usize::from(code - 1);
        if read_idx + block_len > encoded.len() {
            return Err(FrameError::InvalidCobs);
        }
        if write_idx + block_len > out.len() {
            return Err(FrameError::BufferTooSmall);
        }
        for _ in 0..block_len {
            let b = encoded[read_idx];
            if b == 0 {
                return Err(FrameError::InvalidCobs);
            }
            out[write_idx] = b;
            read_idx += 1;
            write_idx += 1;
        }
        if code < 0xFF && read_idx < encoded.len() {
            if write_idx >= out.len() {
                return Err(FrameError::BufferTooSmall);
            }
            out[write_idx] = 0;
            write_idx += 1;
        }
    }

    if write_idx < 4 {
        return Err(FrameError::TooShort);
    }
    let payload_len = write_idx - 4;
    let expected = u32::from_le_bytes([
        out[payload_len],
        out[payload_len + 1],
        out[payload_len + 2],
        out[payload_len + 3],
    ]);
    let actual = crc32c(&out[..payload_len]);
    if actual != expected {
        return Err(FrameError::BadCrc);
    }
    Ok(payload_len)
}

/// 固定容量的流式 COBS 帧接收器（零堆分配）。
#[derive(Debug)]
pub struct CobsDecoder<const MAX: usize> {
    raw: [u8; MAX],
    len: usize,
    overflowed: bool,
}

impl<const MAX: usize> Default for CobsDecoder<MAX> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const MAX: usize> CobsDecoder<MAX> {
    /// 创建空解码器。
    pub const fn new() -> Self {
        Self {
            raw: [0u8; MAX],
            len: 0,
            overflowed: false,
        }
    }

    /// 重置内部状态。
    pub fn reset(&mut self) {
        self.len = 0;
        self.overflowed = false;
    }

    /// 喂入单个字节；遇到 `0x00` 定界符时尝试解码到 `out`。
    ///
    /// - 返回 `Ok(Some(n))`：成功解出一帧长度为 `n` 的有效载荷；
    /// - 返回 `Ok(None)`：帧尚未收完，或收到了空闲填充 `0x00`；
    /// - 返回 `Err(e)`：本帧校验失败或溢出，解码器已自动复位，可直接继续喂入后续字节。
    pub fn push(&mut self, byte: u8, out: &mut [u8]) -> Result<Option<usize>, FrameError> {
        if byte == 0 {
            let had_overflow = self.overflowed;
            let frame_len = self.len;
            self.len = 0;
            self.overflowed = false;
            if had_overflow {
                return Err(FrameError::Overflow);
            }
            if frame_len == 0 {
                return Ok(None);
            }
            return decode_frame(&self.raw[..frame_len], out).map(Some);
        }
        if self.overflowed {
            return Ok(None);
        }
        if self.len < MAX {
            self.raw[self.len] = byte;
            self.len += 1;
        } else {
            self.overflowed = true;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_matches_rfc3720_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn roundtrip_with_zeros_and_resync_after_garbage() {
        let payloads: &[&[u8]] = &[
            b"",
            b"\x00",
            b"\x00\x00\x00",
            b"hello\x00world\x00!",
            &[0x55u8; 300],
        ];
        let mut wire = [0u8; 512];
        let mut decoded = [0u8; 512];
        let mut dec: CobsDecoder<512> = CobsDecoder::new();

        // 先注入一段未同步噪声再送入合法帧：遇到 0x00 后必须能立即恢复。
        for &noise in &[0xFFu8, 0xAA, 0x12, 0x00] {
            let _ = dec.push(noise, &mut decoded);
        }

        for &p in payloads {
            let n = encode_frame(p, &mut wire).ok();
            assert!(n.is_some());
            let n = n.unwrap_or(0);
            assert_eq!(wire[n - 1], 0x00);
            assert!(!wire[..n - 1].contains(&0x00));

            let mut got = None;
            for &b in &wire[..n] {
                if let Ok(Some(len)) = dec.push(b, &mut decoded) {
                    got = Some(len);
                }
            }
            assert_eq!(got, Some(p.len()));
            assert_eq!(&decoded[..p.len()], p);
        }
    }

    #[test]
    fn corrupted_byte_detected_by_crc32c() {
        let mut wire = [0u8; 64];
        let mut out = [0u8; 64];
        let n = encode_frame(b"critical-command", &mut wire).unwrap_or(0);
        wire[3] ^= 0x01;
        assert_eq!(decode_frame(&wire[..n - 1], &mut out), Err(FrameError::BadCrc));
    }
}
