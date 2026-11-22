use bytes::BytesMut;
use prost::Message;
use rf_proto::{ChannelKind, FrameDecoder, FrameError, ProtoError, decode_message, encode_message};

#[derive(Debug, thiserror::Error)]
pub enum TestkitError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Proto(#[from] ProtoError),
    #[error("a complete frame was not available")]
    IncompleteFrame,
    #[error("monotonic clock cannot move backwards")]
    BackwardsClock,
}

#[derive(Debug)]
pub struct MessageWire {
    kind: ChannelKind,
    decoder: FrameDecoder,
    encoded: BytesMut,
}

impl MessageWire {
    pub fn new(kind: ChannelKind) -> Self {
        Self {
            kind,
            decoder: FrameDecoder::for_channel(kind),
            encoded: BytesMut::new(),
        }
    }

    pub fn encode<M: Message>(&mut self, message: &M) -> Result<&[u8], TestkitError> {
        self.encoded.clear();
        encode_message(message, self.kind, &mut self.encoded)?;
        Ok(&self.encoded)
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<(), TestkitError> {
        self.decoder.push(bytes)?;
        Ok(())
    }

    pub fn next_message<M: Message + Default>(&mut self) -> Result<Option<M>, TestkitError> {
        self.decoder
            .next_frame()?
            .map(|frame| decode_message(frame).map_err(TestkitError::from))
            .transpose()
    }

    pub fn carry<M: Message + Default>(&mut self, message: &M) -> Result<M, TestkitError> {
        let bytes = self.encode(message)?.to_vec();
        self.push(&bytes)?;
        self.next_message()?.ok_or(TestkitError::IncompleteFrame)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ManualClock {
    now_ms: u64,
}

impl ManualClock {
    pub fn new(now_ms: u64) -> Self {
        Self { now_ms }
    }

    pub fn now_ms(self) -> u64 {
        self.now_ms
    }

    pub fn advance(&mut self, delta_ms: u64) -> u64 {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
        self.now_ms
    }

    pub fn set(&mut self, now_ms: u64) -> Result<(), TestkitError> {
        if now_ms < self.now_ms {
            return Err(TestkitError::BackwardsClock);
        }
        self.now_ms = now_ms;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rf_proto::msg::ControlMessage;

    use super::*;

    #[test]
    fn wire_roundtrips_and_reports_truncation() {
        let mut wire = MessageWire::new(ChannelKind::Control);
        let message = ControlMessage::close(rf_proto::msg::CloseReason::Normal);
        let bytes = wire.encode(&message).unwrap().to_vec();
        for byte in &bytes[..bytes.len() - 1] {
            wire.push(&[*byte]).unwrap();
        }
        assert!(matches!(wire.next_message::<ControlMessage>(), Ok(None)));
        wire.push(&bytes[bytes.len() - 1..]).unwrap();
        assert_eq!(
            wire.next_message::<ControlMessage>().unwrap(),
            Some(message)
        );
    }

    #[test]
    fn manual_clock_is_monotonic() {
        let mut clock = ManualClock::new(10);
        assert_eq!(clock.advance(5), 15);
        assert!(matches!(clock.set(14), Err(TestkitError::BackwardsClock)));
        assert!(clock.set(20).is_ok());
        assert_eq!(clock.now_ms(), 20);
    }
}
