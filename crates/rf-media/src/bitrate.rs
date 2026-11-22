use crate::error::MediaError;

pub const MAX_LOSS_PPM: u32 = 1_000_000;
pub const MAX_SAMPLE_RTT_MS: u32 = 60_000;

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
            min_bps: 250_000,
            max_bps: 20_000_000,
            initial_bps: 2_000_000,
            increase_bps: 250_000,
            decrease_percent: 20,
            decrease_after: 1,
            loss_high_ppm: 50_000,
            loss_low_ppm: 10_000,
            target_rtt_ms: 150,
            good_samples_to_increase: 3,
        }
    }
}

impl BitrateConfig {
    pub fn new(min_bps: u32, max_bps: u32, initial_bps: u32) -> Result<Self, MediaError> {
        let config = Self {
            min_bps,
            max_bps,
            initial_bps,
            ..Self::default()
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), MediaError> {
        if self.min_bps == 0
            || self.max_bps < self.min_bps
            || self.initial_bps < self.min_bps
            || self.initial_bps > self.max_bps
        {
            return Err(MediaError::InvalidBitrateBounds {
                min: self.min_bps,
                initial: self.initial_bps,
                max: self.max_bps,
            });
        }
        if self.increase_bps == 0 {
            return Err(MediaError::InvalidBitrateIncrease);
        }
        if !(1..=100).contains(&self.decrease_percent) {
            return Err(MediaError::InvalidDecreasePercent(self.decrease_percent));
        }
        if self.loss_high_ppm > MAX_LOSS_PPM || self.loss_low_ppm >= self.loss_high_ppm {
            return Err(MediaError::InvalidLossThresholds {
                low: self.loss_low_ppm,
                high: self.loss_high_ppm,
            });
        }
        if self.target_rtt_ms == 0 {
            return Err(MediaError::InvalidTargetRtt);
        }
        if self.good_samples_to_increase == 0 {
            return Err(MediaError::InvalidGoodSamples);
        }
        if self.decrease_after == 0 {
            return Err(MediaError::InvalidBadSamples);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CongestionSample {
    loss_ppm: u32,
    rtt_ms: u32,
}

impl CongestionSample {
    pub fn new(loss_ppm: u32, rtt_ms: u32) -> Result<Self, MediaError> {
        if loss_ppm > MAX_LOSS_PPM {
            return Err(MediaError::InvalidSampleLoss(loss_ppm));
        }
        if rtt_ms > MAX_SAMPLE_RTT_MS {
            return Err(MediaError::InvalidSampleRtt(rtt_ms));
        }
        Ok(Self { loss_ppm, rtt_ms })
    }

    pub const fn loss_ppm(&self) -> u32 {
        self.loss_ppm
    }

    pub const fn rtt_ms(&self) -> u32 {
        self.rtt_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateChange {
    Increase,
    Decrease,
    Hold,
}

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

#[derive(Debug, Clone)]
pub struct BitrateEstimator {
    config: BitrateConfig,
    target_bps: u32,
    good_streak: u8,
    bad_streak: u8,
    samples: u64,
}

impl BitrateEstimator {
    pub fn new(config: BitrateConfig) -> Result<Self, MediaError> {
        config.validate()?;
        let target_bps = config.initial_bps;
        Ok(Self {
            config,
            target_bps,
            good_streak: 0,
            bad_streak: 0,
            samples: 0,
        })
    }

    pub const fn target_bps(&self) -> u32 {
        self.target_bps
    }

    pub const fn config(&self) -> &BitrateConfig {
        &self.config
    }

    pub const fn samples(&self) -> u64 {
        self.samples
    }

    pub fn on_sample(&mut self, sample: &CongestionSample) -> BitrateUpdate {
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
        self.samples = self.samples.saturating_add(1);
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
