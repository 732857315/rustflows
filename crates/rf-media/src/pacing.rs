use crate::error::MediaError;
use crate::subscription::MAX_SUBSCRIPTION_FPS;

pub const NANOS_PER_SECOND: u64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaceOutcome {
    Emit,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramePacer {
    interval_ns: u64,
    next_deadline_ns: Option<u64>,
    last_emitted_ns: Option<u64>,
    skipped: u64,
}

impl FramePacer {
    pub fn new(fps: u16) -> Result<Self, MediaError> {
        if !(1..=MAX_SUBSCRIPTION_FPS).contains(&fps) {
            return Err(MediaError::InvalidFps(fps));
        }
        Ok(Self {
            interval_ns: NANOS_PER_SECOND / u64::from(fps),
            next_deadline_ns: None,
            last_emitted_ns: None,
            skipped: 0,
        })
    }

    pub const fn interval_ns(&self) -> u64 {
        self.interval_ns
    }

    pub const fn next_deadline_ns(&self) -> Option<u64> {
        self.next_deadline_ns
    }

    pub const fn last_emitted_ns(&self) -> Option<u64> {
        self.last_emitted_ns
    }

    pub const fn skipped(&self) -> u64 {
        self.skipped
    }

    pub fn offer(&mut self, now_ns: u64) -> PaceOutcome {
        match self.next_deadline_ns {
            None => {
                self.next_deadline_ns = Some(now_ns.saturating_add(self.interval_ns));
                self.last_emitted_ns = Some(now_ns);
                PaceOutcome::Emit
            }
            Some(deadline) if now_ns < deadline => {
                self.skipped = self.skipped.saturating_add(1);
                PaceOutcome::Skip
            }
            Some(deadline) => {
                let next = if now_ns.saturating_sub(deadline) >= self.interval_ns {
                    now_ns.saturating_add(self.interval_ns)
                } else {
                    deadline.saturating_add(self.interval_ns)
                };
                self.next_deadline_ns = Some(next);
                self.last_emitted_ns = Some(now_ns);
                PaceOutcome::Emit
            }
        }
    }

    pub fn reset(&mut self) {
        self.next_deadline_ns = None;
        self.last_emitted_ns = None;
        self.skipped = 0;
    }

    pub fn set_fps(&mut self, fps: u16) -> Result<(), MediaError> {
        if !(1..=MAX_SUBSCRIPTION_FPS).contains(&fps) {
            return Err(MediaError::InvalidFps(fps));
        }
        self.interval_ns = NANOS_PER_SECOND / u64::from(fps);
        self.next_deadline_ns = self
            .last_emitted_ns
            .map(|last| last.saturating_add(self.interval_ns));
        Ok(())
    }
}
