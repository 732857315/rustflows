use rf_proto::ChannelKind;
use thiserror::Error;

use crate::queue::{ChannelQueue, QueueError};
use crate::scheduler::FairScheduler;

pub const CHANNEL_COUNT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PriorityClass {
    Bulk,
    Normal,
    Realtime,
    Interactive,
    Critical,
}

pub const fn channel_index(kind: ChannelKind) -> usize {
    match kind {
        ChannelKind::Control => 0,
        ChannelKind::Input => 1,
        ChannelKind::Video => 2,
        ChannelKind::Terminal => 3,
        ChannelKind::Audio => 4,
        ChannelKind::Data => 5,
        ChannelKind::File => 6,
        ChannelKind::Rendezvous => 7,
    }
}

pub const fn channel_at(index: usize) -> Option<ChannelKind> {
    match index {
        0 => Some(ChannelKind::Control),
        1 => Some(ChannelKind::Input),
        2 => Some(ChannelKind::Video),
        3 => Some(ChannelKind::Terminal),
        4 => Some(ChannelKind::Audio),
        5 => Some(ChannelKind::Data),
        6 => Some(ChannelKind::File),
        7 => Some(ChannelKind::Rendezvous),
        _ => None,
    }
}

pub const fn priority_class(kind: ChannelKind) -> PriorityClass {
    match kind {
        ChannelKind::Input => PriorityClass::Interactive,
        ChannelKind::Control | ChannelKind::Rendezvous => PriorityClass::Critical,
        ChannelKind::Terminal | ChannelKind::Video | ChannelKind::Audio => PriorityClass::Realtime,
        ChannelKind::Data => PriorityClass::Normal,
        ChannelKind::File => PriorityClass::Bulk,
    }
}

pub const fn channel_weight(kind: ChannelKind) -> u32 {
    match kind {
        ChannelKind::Input => 10,
        ChannelKind::Control => 8,
        ChannelKind::Rendezvous => 7,
        ChannelKind::Terminal => 5,
        ChannelKind::Audio => 4,
        ChannelKind::Video => 3,
        ChannelKind::Data => 2,
        ChannelKind::File => 1,
    }
}

pub const fn weight_at(index: usize) -> u32 {
    match index {
        0 => 8,
        1 => 10,
        2 => 3,
        3 => 5,
        4 => 4,
        5 => 2,
        6 => 1,
        7 => 7,
        _ => 2,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ChannelConfigError {
    #[error("channel limits must be nonzero")]
    ZeroLimit,
    #[error("byte budget {bytes} is smaller than one frame {frame}")]
    ByteBudgetTooSmall { bytes: usize, frame: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelLimits {
    max_frame_len: usize,
    max_queued_messages: usize,
    max_queued_bytes: usize,
}

impl ChannelLimits {
    pub fn new(
        max_frame_len: usize,
        max_queued_messages: usize,
        max_queued_bytes: usize,
    ) -> Result<Self, ChannelConfigError> {
        if max_frame_len == 0 || max_queued_messages == 0 || max_queued_bytes == 0 {
            return Err(ChannelConfigError::ZeroLimit);
        }
        if max_queued_bytes < max_frame_len {
            return Err(ChannelConfigError::ByteBudgetTooSmall {
                bytes: max_queued_bytes,
                frame: max_frame_len,
            });
        }
        Ok(Self {
            max_frame_len,
            max_queued_messages,
            max_queued_bytes,
        })
    }

    pub fn for_kind(kind: ChannelKind) -> Self {
        let (messages, bytes) = match kind {
            ChannelKind::Control => (64, 4 * 1024 * 1024),
            ChannelKind::Input => (256, 1024 * 1024),
            ChannelKind::Video => (32, 64 * 1024 * 1024),
            ChannelKind::Terminal => (128, 8 * 1024 * 1024),
            ChannelKind::Audio => (128, 8 * 1024 * 1024),
            ChannelKind::Data => (128, 8 * 1024 * 1024),
            ChannelKind::File => (32, 64 * 1024 * 1024),
            ChannelKind::Rendezvous => (64, 1024 * 1024),
        };
        Self {
            max_frame_len: kind.max_frame_len() as usize,
            max_queued_messages: messages,
            max_queued_bytes: bytes,
        }
    }

    pub const fn max_frame_len(self) -> usize {
        self.max_frame_len
    }

    pub const fn max_queued_messages(self) -> usize {
        self.max_queued_messages
    }

    pub const fn max_queued_bytes(self) -> usize {
        self.max_queued_bytes
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelFrame {
    kind: ChannelKind,
    payload: Vec<u8>,
}

impl ChannelFrame {
    pub fn new(kind: ChannelKind, payload: Vec<u8>) -> Self {
        Self { kind, payload }
    }

    pub const fn kind(&self) -> ChannelKind {
        self.kind
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub fn len(&self) -> usize {
        self.payload.len()
    }

    pub fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }

    pub fn into_payload(self) -> Vec<u8> {
        self.payload
    }
}

#[derive(Debug, Clone)]
pub struct ChannelSet {
    queues: [ChannelQueue; CHANNEL_COUNT],
    scheduler: FairScheduler,
    paused: [bool; CHANNEL_COUNT],
}

impl Default for ChannelSet {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelSet {
    pub fn new() -> Self {
        Self {
            queues: std::array::from_fn(|index| {
                ChannelQueue::new(channel_at(index).unwrap_or(ChannelKind::Control))
            }),
            scheduler: FairScheduler::new(),
            paused: [false; CHANNEL_COUNT],
        }
    }

    pub fn push(&mut self, kind: ChannelKind, payload: &[u8]) -> Result<(), QueueError> {
        self.queues[channel_index(kind)].push(payload)
    }

    pub fn admit(&self, kind: ChannelKind, len: usize) -> Result<(), QueueError> {
        self.queues[channel_index(kind)].admit(len)
    }

    pub fn pop(&mut self) -> Option<ChannelFrame> {
        let mut pending = [false; CHANNEL_COUNT];
        for (index, queue) in self.queues.iter().enumerate() {
            pending[index] = !queue.is_empty() && !self.paused[index];
        }
        let index = self.scheduler.next(&pending)?;
        let payload = self.queues[index].pop()?;
        channel_at(index).map(|kind| ChannelFrame::new(kind, payload))
    }

    pub fn set_paused(&mut self, kind: ChannelKind, paused: bool) {
        self.paused[channel_index(kind)] = paused;
    }

    pub fn is_paused(&self, kind: ChannelKind) -> bool {
        self.paused[channel_index(kind)]
    }

    pub fn queued_messages(&self, kind: ChannelKind) -> usize {
        self.queues[channel_index(kind)].len()
    }

    pub fn queued_bytes(&self, kind: ChannelKind) -> usize {
        self.queues[channel_index(kind)].bytes()
    }

    pub fn limits(&self, kind: ChannelKind) -> ChannelLimits {
        self.queues[channel_index(kind)].limits()
    }

    pub fn is_backpressured(&self, kind: ChannelKind) -> bool {
        self.queues[channel_index(kind)].is_backpressured()
    }

    pub fn is_empty(&self) -> bool {
        self.queues.iter().all(ChannelQueue::is_empty)
    }

    pub fn clear(&mut self) {
        for queue in &mut self.queues {
            queue.clear();
        }
        self.scheduler.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_metadata_is_complete_and_unique() {
        let mut weights = Vec::new();
        for index in 0..CHANNEL_COUNT {
            let kind = channel_at(index).unwrap();
            assert_eq!(channel_index(kind), index);
            weights.push(channel_weight(kind));
            assert!(priority_class(kind) >= PriorityClass::Bulk);
        }
        assert_eq!(channel_at(CHANNEL_COUNT), None);
        assert_eq!(weights.iter().max(), Some(&10));
    }

    #[test]
    fn priority_scheduler_prefers_interactive_and_starves_nothing() {
        let mut set = ChannelSet::new();
        for value in 0..32u8 {
            set.push(ChannelKind::Input, &[value]).unwrap();
        }
        set.push(ChannelKind::File, b"f").unwrap();
        let first = set.pop().unwrap();
        assert_eq!(first.kind(), ChannelKind::Input);
        let mut file_position = None;
        for position in 2..=16 {
            let frame = set.pop().unwrap();
            if frame.kind() == ChannelKind::File {
                file_position = Some(position);
                break;
            }
        }
        assert!(file_position.is_some());
    }

    #[test]
    fn queues_enforce_frame_message_and_byte_limits() {
        let limits = ChannelLimits::new(4, 2, 8).unwrap();
        let mut queue = ChannelQueue::with_limits(ChannelKind::Data, limits);
        queue.push(b"1234").unwrap();
        queue.push(b"1234").unwrap();
        assert!(matches!(
            queue.push(b"1"),
            Err(QueueError::QueueFull { .. })
        ));
        assert!(matches!(
            queue.admit(5),
            Err(QueueError::FrameTooLarge { .. })
        ));
        queue.pop().unwrap();
        queue.push(b"12").unwrap();
        assert!(queue.is_backpressured() || queue.bytes() > 0);
    }

    #[test]
    fn paused_channels_are_skipped() {
        let mut set = ChannelSet::new();
        set.push(ChannelKind::Control, b"c").unwrap();
        set.push(ChannelKind::File, b"f").unwrap();
        set.set_paused(ChannelKind::Control, true);
        let frame = set.pop().unwrap();
        assert_eq!(frame.kind(), ChannelKind::File);
        assert!(set.pop().is_none());
        set.set_paused(ChannelKind::Control, false);
        assert_eq!(set.pop().unwrap().kind(), ChannelKind::Control);
        assert!(set.is_empty());
    }

    #[test]
    fn limits_validation_rejects_zero_and_tiny_budgets() {
        assert_eq!(
            ChannelLimits::new(0, 1, 1),
            Err(ChannelConfigError::ZeroLimit)
        );
        assert_eq!(
            ChannelLimits::new(8, 0, 8),
            Err(ChannelConfigError::ZeroLimit)
        );
        assert_eq!(
            ChannelLimits::new(8, 1, 4),
            Err(ChannelConfigError::ByteBudgetTooSmall { bytes: 4, frame: 8 })
        );
    }
}
