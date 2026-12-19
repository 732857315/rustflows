//! 自适应 H.264 目标码率估算器（改编自历史 `rf-media/src/bitrate.rs`）。
//!
//! 根据发送端拥塞采样（估算丢帧/积压率与 RTT）执行迟滞 AIMD 调速，避免在弱网或中继下
//! 长时间卡顿或在抖动链路中剧烈震荡。

/// 丢包/拥塞率上限（百万分率，100%）。
pub(crate) const MAX_LOSS_PPM: u32 = 1_000_000;
/// 采样 RTT 上限（毫秒）。
pub(crate) const MAX_SAMPLE_RTT_MS: u32 = 60_000;

/// 码率估算参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitrateConfig {
    pub min_bps: u32,
    pub max_bps: u32,
    pub initial_bps: u32,
    pub increase_bps: u32,
    pub decrease_percent: u8,
    pub decrease_after: u8,
    pub loss_high_ppm: u32,
    pub loss_low_ppm: u32,
    pub target_rtt_ms: u32,
    pub good_samples_to_increase: u8,
}

impl Default for BitrateConfig {
    fn default() -> Self {
        Self {
            min_bps: 500_000,
            max_bps: 24_000_000,
            initial_bps: 8_000_000,
            increase_bps: 500_000,
            decrease_percent: 25,
            decrease_after: 1,
            loss_high_ppm: 50_000,
            loss_low_ppm: 10_000,
            target_rtt_ms: 150,
            good_samples_to_increase: 3,
        }
    }
}

/// 一次拥塞采样。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CongestionSample {
    loss_ppm: u32,
    rtt_ms: u32,
}

impl CongestionSample {
    pub fn clamped(loss_ppm: u32, rtt_ms: u32) -> Self {
        Self {
            loss_ppm: loss_ppm.min(MAX_LOSS_PPM),
            rtt_ms: rtt_ms.min(MAX_SAMPLE_RTT_MS),
        }
    }
}

/// 码率变化方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateChange {
    Increase,
    Decrease,
    Hold,
}

/// 一次采样后的更新结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateUpdate {
    pub previous_bps: u32,
    pub target_bps: u32,
    pub change: BitrateChange,
}

impl BitrateUpdate {
    pub const fn changed(&self) -> bool {
        !matches!(self.change, BitrateChange::Hold)
    }
}

/// 迟滞 AIMD 码率估算器。
#[derive(Debug, Clone)]
pub struct BitrateEstimator {
    config: BitrateConfig,
    target_bps: u32,
    good_streak: u8,
    bad_streak: u8,
}

impl BitrateEstimator {
    pub fn new(mut config: BitrateConfig) -> Self {
        config.min_bps = config.min_bps.max(100_000);
        config.max_bps = config.max_bps.max(config.min_bps);
        config.initial_bps = config.initial_bps.clamp(config.min_bps, config.max_bps);
        config.increase_bps = config.increase_bps.max(50_000);
        config.decrease_percent = config.decrease_percent.clamp(5, 80);
        config.decrease_after = config.decrease_after.max(1);
        config.good_samples_to_increase = config.good_samples_to_increase.max(1);
        config.target_rtt_ms = config.target_rtt_ms.max(10);
        let target_bps = config.initial_bps;
        Self {
            config,
            target_bps,
            good_streak: 0,
            bad_streak: 0,
        }
    }

    pub const fn target_bps(&self) -> u32 {
        self.target_bps
    }

    pub fn on_sample(&mut self, sample: CongestionSample) -> BitrateUpdate {
        let previous_bps = self.target_bps;
        let congested = sample.loss_ppm >= self.config.loss_high_ppm
            || sample.rtt_ms > self.config.target_rtt_ms.saturating_mul(2);
        let good = !congested
            && sample.loss_ppm <= self.config.loss_low_ppm
            && sample.rtt_ms <= self.config.target_rtt_ms;
        if congested {
            self.good_streak = 0;
            self.bad_streak = self.bad_streak.saturating_add(1);
            if self.bad_streak >= self.config.decrease_after {
                let decrease =
                    (u64::from(self.target_bps) * u64::from(self.config.decrease_percent) / 100)
                        .max(1) as u32;
                self.target_bps = self
                    .target_bps
                    .saturating_sub(decrease)
                    .max(self.config.min_bps);
                self.bad_streak = 0;
            }
        } else if good {
            self.bad_streak = 0;
            self.good_streak = self.good_streak.saturating_add(1);
            if self.good_streak >= self.config.good_samples_to_increase {
                self.target_bps = self
                    .target_bps
                    .saturating_add(self.config.increase_bps)
                    .min(self.config.max_bps);
                self.good_streak = 0;
            }
        } else {
            self.good_streak = 0;
            self.bad_streak = 0;
        }
        let change = if self.target_bps > previous_bps {
            BitrateChange::Increase
        } else if self.target_bps < previous_bps {
            BitrateChange::Decrease
        } else {
            BitrateChange::Hold
        };
        BitrateUpdate {
            previous_bps,
            target_bps: self.target_bps,
            change,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aimd_decreases_fast_and_recovers_with_hysteresis() {
        let mut est = BitrateEstimator::new(BitrateConfig {
            min_bps: 1_000_000,
            max_bps: 10_000_000,
            initial_bps: 8_000_000,
            increase_bps: 1_000_000,
            decrease_percent: 25,
            decrease_after: 1,
            loss_high_ppm: 50_000,
            loss_low_ppm: 10_000,
            target_rtt_ms: 100,
            good_samples_to_increase: 2,
        });
        let u = est.on_sample(CongestionSample::clamped(100_000, 50));
        assert_eq!(u.change, BitrateChange::Decrease);
        assert_eq!(est.target_bps(), 6_000_000);
        let u1 = est.on_sample(CongestionSample::clamped(0, 20));
        assert_eq!(u1.change, BitrateChange::Hold);
        let u2 = est.on_sample(CongestionSample::clamped(0, 20));
        assert_eq!(u2.change, BitrateChange::Increase);
        assert_eq!(est.target_bps(), 7_000_000);
    }
}
