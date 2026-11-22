use rf_capture::CapturedFrame;
use rf_codec::DecodedFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotOffer<T> {
    Stored { replaced: Option<T> },
    Stale(T),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlotStats {
    pub published: u64,
    pub taken: u64,
    pub overwritten: u64,
    pub stale_dropped: u64,
}

#[derive(Debug)]
pub struct LatestFrameSlot<T> {
    latest: Option<(u64, T)>,
    stats: SlotStats,
}

impl<T> LatestFrameSlot<T> {
    pub fn new() -> Self {
        Self {
            latest: None,
            stats: SlotStats::default(),
        }
    }

    pub fn offer(&mut self, sequence: u64, value: T) -> SlotOffer<T> {
        if let Some((current, _)) = &self.latest
            && sequence <= *current
        {
            self.stats.stale_dropped = self.stats.stale_dropped.saturating_add(1);
            return SlotOffer::Stale(value);
        }
        let replaced = self.latest.replace((sequence, value)).map(|(_, old)| old);
        if replaced.is_some() {
            self.stats.overwritten = self.stats.overwritten.saturating_add(1);
        }
        self.stats.published = self.stats.published.saturating_add(1);
        SlotOffer::Stored { replaced }
    }

    pub fn take(&mut self) -> Option<(u64, T)> {
        let value = self.latest.take();
        if value.is_some() {
            self.stats.taken = self.stats.taken.saturating_add(1);
        }
        value
    }

    pub fn peek(&self) -> Option<(u64, &T)> {
        self.latest
            .as_ref()
            .map(|(sequence, value)| (*sequence, value))
    }

    pub fn latest_sequence(&self) -> Option<u64> {
        self.latest.as_ref().map(|(sequence, _)| *sequence)
    }

    pub fn is_empty(&self) -> bool {
        self.latest.is_none()
    }

    pub fn clear(&mut self) -> Option<(u64, T)> {
        self.latest.take()
    }

    pub const fn stats(&self) -> SlotStats {
        self.stats
    }
}

impl<T> Default for LatestFrameSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

pub type CapturedFrameSlot = LatestFrameSlot<CapturedFrame>;
pub type DecodedFrameSlot = LatestFrameSlot<DecodedFrame>;
