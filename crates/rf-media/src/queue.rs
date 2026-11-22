use std::collections::VecDeque;

use rf_capture::CapturedFrame;
use rf_codec::EncodedFrame;

use crate::error::MediaError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropPolicy {
    Oldest,
    Newest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enqueue<T> {
    Queued,
    Replaced(T),
    Rejected(T),
}

#[derive(Debug)]
pub struct BoundedQueue<T> {
    capacity: usize,
    policy: DropPolicy,
    items: VecDeque<T>,
    accepted: u64,
    dropped: u64,
}

impl<T> BoundedQueue<T> {
    pub fn new(capacity: usize) -> Result<Self, MediaError> {
        Self::with_policy(capacity, DropPolicy::Oldest)
    }

    pub fn with_policy(capacity: usize, policy: DropPolicy) -> Result<Self, MediaError> {
        if capacity == 0 {
            return Err(MediaError::QueueCapacityZero);
        }
        Ok(Self {
            capacity,
            policy,
            items: VecDeque::with_capacity(capacity),
            accepted: 0,
            dropped: 0,
        })
    }

    pub fn push(&mut self, value: T) -> Enqueue<T> {
        if self.items.len() < self.capacity {
            self.items.push_back(value);
            self.accepted = self.accepted.saturating_add(1);
            return Enqueue::Queued;
        }
        match self.policy {
            DropPolicy::Oldest => {
                let old = self.items.pop_front();
                self.items.push_back(value);
                self.accepted = self.accepted.saturating_add(1);
                self.dropped = self.dropped.saturating_add(1);
                match old {
                    Some(old) => Enqueue::Replaced(old),
                    None => Enqueue::Queued,
                }
            }
            DropPolicy::Newest => {
                self.dropped = self.dropped.saturating_add(1);
                Enqueue::Rejected(value)
            }
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    pub fn peek(&self) -> Option<&T> {
        self.items.front()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.items.len() == self.capacity
    }

    pub const fn policy(&self) -> DropPolicy {
        self.policy
    }

    pub const fn accepted(&self) -> u64 {
        self.accepted
    }

    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

pub type CapturedFrameQueue = BoundedQueue<CapturedFrame>;
pub type EncodedFrameQueue = BoundedQueue<EncodedFrame>;
