//! 长度前缀分帧（sans-IO）。
//!
//! 帧格式：`u32 大端长度 || 载荷`。解码器在读到 4 字节长度头时立即检查上限，
//! 超限直接报错，不会为超长帧预留内存。任何错误都会使解码器进入 poisoned
//! 状态：调用方必须重置对应的流，不能尝试重新同步。

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::channel::ChannelKind;

/// 长度前缀的字节数。
pub const LEN_PREFIX: usize = 4;

/// 分帧错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    /// 帧长度超过上限。
    #[error("frame length {len} exceeds limit {max}")]
    TooLong {
        /// 声明或实际的长度。
        len: u64,
        /// 上限。
        max: u32,
    },
    /// 未被取走的缓冲字节超过解码器上限。调用方应在两次 `push` 之间取走已完成的帧。
    #[error("{buffered} buffered bytes exceed decoder bound {max}")]
    BufferOverflow {
        /// 追加后将达到的缓冲字节数。
        buffered: usize,
        /// 上限。
        max: usize,
    },
    /// 之前已经出错，流必须重置。
    #[error("decoder poisoned by an earlier error; the stream must be reset")]
    Poisoned,
    /// 流在帧中间结束。
    #[error("stream ended inside a frame ({buffered} bytes pending)")]
    Truncated {
        /// 残留字节数。
        buffered: usize,
    },
}

/// 写入一帧。载荷超过 `max_len` 时不写入任何字节。
pub fn encode_frame(payload: &[u8], max_len: u32, dst: &mut BytesMut) -> Result<(), FrameError> {
    let len = checked_len(payload.len(), max_len)?;
    dst.reserve(LEN_PREFIX + payload.len());
    dst.put_u32(len);
    dst.put_slice(payload);
    Ok(())
}

pub(crate) fn checked_len(len: usize, max_len: u32) -> Result<u32, FrameError> {
    match u32::try_from(len) {
        Ok(l) if l <= max_len => Ok(l),
        _ => Err(FrameError::TooLong {
            len: len as u64,
            max: max_len,
        }),
    }
}

/// 增量帧解码器。
#[derive(Debug)]
pub struct FrameDecoder {
    max_len: u32,
    max_buffered: usize,
    buf: BytesMut,
    poisoned: bool,
}

impl FrameDecoder {
    /// 单帧上限为 `max_len`，缓冲上限为两个最大帧。
    pub fn new(max_len: u32) -> Self {
        let one = LEN_PREFIX + max_len as usize;
        Self::with_buffer_bound(max_len, one.saturating_mul(2))
    }

    /// 使用通道的默认上限。
    pub fn for_channel(kind: ChannelKind) -> Self {
        Self::new(kind.max_frame_len())
    }

    /// 自定义缓冲上限。`max_buffered` 小于一个最大帧时会被提高到一个最大帧。
    pub fn with_buffer_bound(max_len: u32, max_buffered: usize) -> Self {
        let one = LEN_PREFIX + max_len as usize;
        Self {
            max_len,
            max_buffered: max_buffered.max(one),
            buf: BytesMut::new(),
            poisoned: false,
        }
    }

    /// 追加从流中读到的字节。
    pub fn push(&mut self, data: &[u8]) -> Result<(), FrameError> {
        if self.poisoned {
            return Err(FrameError::Poisoned);
        }
        let buffered = self.buf.len().saturating_add(data.len());
        if buffered > self.max_buffered {
            return Err(self.poison(FrameError::BufferOverflow {
                buffered,
                max: self.max_buffered,
            }));
        }
        self.buf.extend_from_slice(data);
        // 尽早拒绝超长帧：长度头一到就检查。
        self.peek_len().map(|_| ())
    }

    /// 取出下一个完整帧。数据不足时返回 `Ok(None)`。
    pub fn next_frame(&mut self) -> Result<Option<Bytes>, FrameError> {
        if self.poisoned {
            return Err(FrameError::Poisoned);
        }
        let Some(len) = self.peek_len()? else {
            return Ok(None);
        };
        let len = len as usize;
        if self.buf.len() < LEN_PREFIX + len {
            return Ok(None);
        }
        self.buf.advance(LEN_PREFIX);
        Ok(Some(self.buf.split_to(len).freeze()))
    }

    /// 流正常结束时调用：残留未完成的帧视为错误。
    pub fn finish(&self) -> Result<(), FrameError> {
        if self.poisoned {
            return Err(FrameError::Poisoned);
        }
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(FrameError::Truncated {
                buffered: self.buf.len(),
            })
        }
    }

    /// 当前缓冲的字节数。
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// 是否已因错误停止工作。
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn peek_len(&mut self) -> Result<Option<u32>, FrameError> {
        if self.buf.len() < LEN_PREFIX {
            return Ok(None);
        }
        let mut hdr = [0u8; LEN_PREFIX];
        hdr.copy_from_slice(&self.buf[..LEN_PREFIX]);
        let len = u32::from_be_bytes(hdr);
        if len > self.max_len {
            return Err(self.poison(FrameError::TooLong {
                len: u64::from(len),
                max: self.max_len,
            }));
        }
        Ok(Some(len))
    }

    fn poison(&mut self, err: FrameError) -> FrameError {
        self.poisoned = true;
        self.buf = BytesMut::new();
        err
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(payloads: &[&[u8]], max: u32) -> BytesMut {
        let mut out = BytesMut::new();
        for p in payloads {
            encode_frame(p, max, &mut out).unwrap();
        }
        out
    }

    #[test]
    fn roundtrip_byte_by_byte() {
        let wire = encoded(&[b"hello", b"", b"world!"], 64);
        let mut dec = FrameDecoder::new(64);
        let mut frames = Vec::new();
        for b in wire.iter() {
            dec.push(&[*b]).unwrap();
            while let Some(f) = dec.next_frame().unwrap() {
                frames.push(f);
            }
        }
        assert_eq!(frames, vec![&b"hello"[..], &b""[..], &b"world!"[..]]);
        dec.finish().unwrap();
    }

    #[test]
    fn oversize_header_rejected_before_payload_arrives() {
        let mut dec = FrameDecoder::new(16);
        // 只送长度头，声明 1 GiB。
        let err = dec.push(&(1u32 << 30).to_be_bytes()).unwrap_err();
        assert_eq!(
            err,
            FrameError::TooLong {
                len: 1 << 30,
                max: 16
            }
        );
        assert!(dec.is_poisoned());
        assert_eq!(dec.buffered(), 0);
        assert_eq!(dec.push(b"x").unwrap_err(), FrameError::Poisoned);
        assert_eq!(dec.next_frame().unwrap_err(), FrameError::Poisoned);
    }

    #[test]
    fn oversize_second_frame_rejected_on_next_frame() {
        let mut wire = encoded(&[b"ok"], 4);
        wire.extend_from_slice(&100u32.to_be_bytes());
        let mut dec = FrameDecoder::new(4);
        dec.push(&wire).unwrap();
        assert_eq!(dec.next_frame().unwrap().as_deref(), Some(&b"ok"[..]));
        assert!(matches!(
            dec.next_frame(),
            Err(FrameError::TooLong { len: 100, max: 4 })
        ));
    }

    #[test]
    fn encode_rejects_oversize_payload_without_writing() {
        let mut out = BytesMut::new();
        assert!(matches!(
            encode_frame(&[0u8; 9], 8, &mut out),
            Err(FrameError::TooLong { len: 9, max: 8 })
        ));
        assert!(out.is_empty());
    }

    #[test]
    fn buffer_bound_enforced() {
        let mut dec = FrameDecoder::with_buffer_bound(4, 8);
        dec.push(&[0, 0, 0, 1, 7]).unwrap();
        let err = dec.push(&[0; 4]).unwrap_err();
        assert!(matches!(
            err,
            FrameError::BufferOverflow {
                buffered: 9,
                max: 8
            }
        ));
    }

    #[test]
    fn truncated_stream_detected() {
        let mut dec = FrameDecoder::new(16);
        dec.push(&[0, 0, 0, 5, 1, 2]).unwrap();
        assert_eq!(dec.next_frame().unwrap(), None);
        assert_eq!(dec.finish(), Err(FrameError::Truncated { buffered: 6 }));
    }
}
