use std::collections::VecDeque;

use rf_proto::ChannelKind;
use thiserror::Error;

use crate::channel::ChannelLimits;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum QueueError {
    #[error("frame of {len} bytes exceeds channel limit {max}")]
    FrameTooLarge { len: usize, max: usize },
    #[error("channel queue is full with {queued} messages and {bytes} bytes")]
    QueueFull { queued: usize, bytes: usize },
    #[error("channel byte budget exceeded: {queued_bytes} + {incoming} > {max_bytes}")]
    ByteBudget {
        queued_bytes: usize,
        incoming: usize,
        max_bytes: usize,
    },
}

#[derive(Debug, Clone)]
pub struct ChannelQueue {
    kind: ChannelKind,
    limits: ChannelLimits,
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl ChannelQueue {
    pub fn new(kind: ChannelKind) -> Self {
        Self::with_limits(kind, ChannelLimits::for_kind(kind))
    }

    pub fn with_limits(kind: ChannelKind, limits: ChannelLimits) -> Self {
        Self {
            kind,
            limits,
            queue: VecDeque::new(),
            bytes: 0,
        }
    }

    pub const fn kind(&self) -> ChannelKind {
        self.kind
    }

    pub const fn limits(&self) -> ChannelLimits {
        self.limits
    }

    pub fn admit(&self, len: usize) -> Result<(), QueueError> {
        if len > self.limits.max_frame_len() {
            return Err(QueueError::FrameTooLarge {
                len,
                max: self.limits.max_frame_len(),
            });
        }
        if self.queue.len() >= self.limits.max_queued_messages() {
            return Err(QueueError::QueueFull {
                queued: self.queue.len(),
                bytes: self.bytes,
            });
        }
        let incoming = len;
        if self.bytes.saturating_add(incoming) > self.limits.max_queued_bytes() {
            return Err(QueueError::ByteBudget {
                queued_bytes: self.bytes,
                incoming,
                max_bytes: self.limits.max_queued_bytes(),
            });
        }
        Ok(())
    }

    pub fn push(&mut self, payload: &[u8]) -> Result<(), QueueError> {
        self.admit(payload.len())?;
        self.bytes = self.bytes.saturating_add(payload.len());
        self.queue.push_back(payload.to_vec());
        Ok(())
    }

    pub fn pop(&mut self) -> Option<Vec<u8>> {
        let payload = self.queue.pop_front()?;
        self.bytes = self.bytes.saturating_sub(payload.len());
        Some(payload)
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn fill_permille(&self) -> u32 {
        let by_messages = if self.limits.max_queued_messages() == 0 {
            0
        } else {
            self.queue.len().saturating_mul(1000) as u32 / self.limits.max_queued_messages() as u32
        };
        let by_bytes = if self.limits.max_queued_bytes() == 0 {
            0
        } else {
            (self.bytes.saturating_mul(1000) / self.limits.max_queued_bytes()) as u32
        };
        by_messages.max(by_bytes).min(1000)
    }

    pub fn is_backpressured(&self) -> bool {
        self.fill_permille() >= 750
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_queue_accepts_and_accounts_bytes() {
        let limits = ChannelLimits::new(8, 4, 16).unwrap();
        let mut queue = ChannelQueue::with_limits(ChannelKind::Terminal, limits);
        queue.push(b"hello").unwrap();
        queue.push(b"world!").unwrap();
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.bytes(), 11);
        assert_eq!(queue.pop(), Some(b"hello".to_vec()));
        assert_eq!(queue.bytes(), 6);
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.bytes(), 0);
    }

    #[test]
    fn byte_budget_is_checked_before_queueing() {
        let limits = ChannelLimits::new(8, 4, 10).unwrap();
        let mut queue = ChannelQueue::with_limits(ChannelKind::Data, limits);
        queue.push(b"12345678").unwrap();
        assert_eq!(
            queue.push(b"123"),
            Err(QueueError::ByteBudget {
                queued_bytes: 8,
                incoming: 3,
                max_bytes: 10,
            })
        );
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn backpressure_threshold_is_visible() {
        let limits = ChannelLimits::new(8, 4, 16).unwrap();
        let mut queue = ChannelQueue::with_limits(ChannelKind::Video, limits);
        queue.push(&[0; 8]).unwrap();
        assert!(!queue.is_backpressured());
        queue.push(&[0; 4]).unwrap();
        assert_eq!(queue.fill_permille(), 750);
        assert!(queue.is_backpressured());
    }
}
