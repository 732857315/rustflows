use crate::channel::{CHANNEL_COUNT, weight_at};

#[derive(Debug, Clone)]
pub struct FairScheduler {
    tokens: [u32; CHANNEL_COUNT],
    cursor: usize,
}

impl Default for FairScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl FairScheduler {
    pub const fn new() -> Self {
        Self {
            tokens: [0; CHANNEL_COUNT],
            cursor: 0,
        }
    }

    pub fn reset(&mut self) {
        self.tokens = [0; CHANNEL_COUNT];
        self.cursor = 0;
    }

    pub fn next(&mut self, pending: &[bool; CHANNEL_COUNT]) -> Option<usize> {
        let has_credit = pending
            .iter()
            .enumerate()
            .any(|(index, ready)| *ready && self.tokens[index] > 0);
        if has_credit {
            for (index, ready) in pending.iter().enumerate() {
                if !ready {
                    self.tokens[index] = 0;
                }
            }
        } else {
            for (index, ready) in pending.iter().enumerate() {
                self.tokens[index] = if *ready { weight_at(index) } else { 0 };
            }
        }

        let mut best: Option<usize> = None;
        for offset in 0..CHANNEL_COUNT {
            let index = (self.cursor + offset) % CHANNEL_COUNT;
            if !pending[index] || self.tokens[index] == 0 {
                continue;
            }
            match best {
                Some(current) if self.tokens[current] >= self.tokens[index] => {}
                _ => best = Some(index),
            }
        }
        let chosen = best?;
        self.tokens[chosen] = self.tokens[chosen].saturating_sub(1);
        self.cursor = (chosen + 1) % CHANNEL_COUNT;
        Some(chosen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn higher_weight_is_chosen_first() {
        let mut scheduler = FairScheduler::new();
        let mut pending = [false; CHANNEL_COUNT];
        pending[1] = true;
        pending[6] = true;
        assert_eq!(scheduler.next(&pending), Some(1));
        assert_eq!(scheduler.next(&pending), Some(1));
    }

    #[test]
    fn low_weight_channel_is_not_starved() {
        let mut scheduler = FairScheduler::new();
        let mut pending = [false; CHANNEL_COUNT];
        pending[1] = true;
        pending[6] = true;
        let mut file_seen = false;
        for _ in 0..12 {
            if scheduler.next(&pending) == Some(6) {
                file_seen = true;
                break;
            }
        }
        assert!(file_seen);
    }

    #[test]
    fn empty_channels_lose_credit_and_rotation_is_deterministic() {
        let mut scheduler = FairScheduler::new();
        let mut pending = [false; CHANNEL_COUNT];
        pending[0] = true;
        pending[7] = true;
        let first = scheduler.next(&pending).unwrap();
        let second = scheduler.next(&pending).unwrap();
        assert_ne!(first, second);
        scheduler.reset();
        let mut only_second = [false; CHANNEL_COUNT];
        only_second[second] = true;
        assert_eq!(scheduler.next(&only_second), Some(second));
    }
}
