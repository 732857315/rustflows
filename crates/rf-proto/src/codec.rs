//! Protobuf 消息与帧之间的转换。

use bytes::{BufMut, Bytes, BytesMut};
use prost::Message;

use crate::channel::ChannelKind;
use crate::frame::{self, FrameError, LEN_PREFIX};

/// 编解码错误。
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    /// 分帧错误。
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// Protobuf 编码失败（缓冲区容量不足，正常情况下不会发生）。
    #[error("protobuf encode failed: {0}")]
    Encode(#[from] prost::EncodeError),
    /// Protobuf 解码失败。
    #[error("protobuf decode failed: {0}")]
    Decode(#[from] prost::DecodeError),
}

/// 编码一条消息并写成一帧。消息超过通道上限时不写入任何字节。
pub fn encode_message<M: Message>(
    msg: &M,
    channel: ChannelKind,
    dst: &mut BytesMut,
) -> Result<(), ProtoError> {
    let len = frame::checked_len(msg.encoded_len(), channel.max_frame_len())?;
    dst.reserve(LEN_PREFIX + len as usize);
    dst.put_u32(len);
    msg.encode(dst)?;
    Ok(())
}

/// 从一帧载荷解码消息。帧长度已由 [`crate::FrameDecoder`] 按通道上限检查过。
pub fn decode_message<M: Message + Default>(frame: Bytes) -> Result<M, ProtoError> {
    Ok(M::decode(frame)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FrameDecoder;
    use crate::msg::{CloseReason, ControlMessage, InputMessage, control_message};

    #[test]
    fn control_message_roundtrip_through_frames() {
        let msg = ControlMessage::close(CloseReason::ConsentDenied);
        let mut wire = BytesMut::new();
        encode_message(&msg, ChannelKind::Control, &mut wire).unwrap();

        let mut dec = FrameDecoder::for_channel(ChannelKind::Control);
        dec.push(&wire).unwrap();
        let frame = dec.next_frame().unwrap().unwrap();
        let back: ControlMessage = decode_message(frame).unwrap();
        assert_eq!(back, msg);
        assert!(matches!(
            back.body,
            Some(control_message::Body::Close(c)) if c.reason() == CloseReason::ConsentDenied
        ));
    }

    #[test]
    fn channel_limit_enforced_on_encode() {
        let msg = ControlMessage::new(control_message::Body::HelloReply(crate::msg::HelloReply {
            minor: 0,
            accepted_features: vec!["x".repeat(8 * 1024)],
            ..crate::msg::HelloReply::default()
        }));
        let mut wire = BytesMut::new();
        assert!(matches!(
            encode_message(&msg, ChannelKind::Input, &mut wire),
            Err(ProtoError::Frame(FrameError::TooLong { .. }))
        ));
        assert!(wire.is_empty());
    }

    #[test]
    fn garbage_payload_is_a_decode_error_not_a_panic() {
        let garbage = Bytes::from_static(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        assert!(matches!(
            decode_message::<InputMessage>(garbage),
            Err(ProtoError::Decode(_))
        ));
    }

    #[test]
    fn empty_frame_decodes_to_empty_body() {
        let msg: InputMessage = decode_message(Bytes::new()).unwrap();
        assert!(msg.body.is_none());
    }

    #[test]
    fn every_logical_channel_roundtrips_its_envelope() {
        fn roundtrip<M: Message + Default + PartialEq + std::fmt::Debug>(
            message: M,
            channel: ChannelKind,
        ) {
            let mut wire = BytesMut::new();
            encode_message(&message, channel, &mut wire).unwrap();
            let mut decoder = FrameDecoder::for_channel(channel);
            decoder.push(&wire).unwrap();
            let decoded: M = decode_message(decoder.next_frame().unwrap().unwrap()).unwrap();
            assert_eq!(decoded, message);
        }

        roundtrip(
            ControlMessage::close(CloseReason::Normal),
            ChannelKind::Control,
        );
        roundtrip(InputMessage::default(), ChannelKind::Input);
        roundtrip(
            crate::media::VideoMessage {
                body: Some(crate::media::video_message::Body::EndOfStream(true)),
            },
            ChannelKind::Video,
        );
        roundtrip(
            crate::terminal::TerminalMessage {
                body: Some(crate::terminal::terminal_message::Body::Close(true)),
            },
            ChannelKind::Terminal,
        );
        roundtrip(
            crate::media::AudioMessage {
                body: Some(crate::media::audio_message::Body::Muted(true)),
            },
            ChannelKind::Audio,
        );
        roundtrip(
            crate::data::DataMessage {
                body: Some(crate::data::data_message::Body::Cursor(
                    crate::data::CursorUpdate::default(),
                )),
            },
            ChannelKind::Data,
        );
        roundtrip(
            crate::data::FileMessage {
                body: Some(crate::data::file_message::Body::Cancel(
                    crate::data::TransferCancel::default(),
                )),
            },
            ChannelKind::File,
        );
        roundtrip(
            crate::route::RendezvousMessage {
                body: Some(crate::route::rendezvous_message::Body::Select(
                    crate::route::PathSelect::default(),
                )),
            },
            ChannelKind::Rendezvous,
        );
    }
}
