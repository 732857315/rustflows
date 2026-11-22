use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MetricsError {
    #[error("loss {0} basis points exceeds 10000")]
    LossOutOfRange(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PathMetrics {
    rtt_ms: u32,
    jitter_ms: u32,
    loss_bp: u16,
    bandwidth_kbps: u64,
    cost: u32,
    relay_load: u8,
}

impl PathMetrics {
    pub const fn zero() -> Self {
        Self {
            rtt_ms: 0,
            jitter_ms: 0,
            loss_bp: 0,
            bandwidth_kbps: 0,
            cost: 0,
            relay_load: 0,
        }
    }

    pub fn new(
        rtt_ms: u32,
        jitter_ms: u32,
        loss_bp: u16,
        bandwidth_kbps: u64,
        cost: u32,
    ) -> Result<Self, MetricsError> {
        if loss_bp > 10_000 {
            return Err(MetricsError::LossOutOfRange(loss_bp));
        }
        Ok(Self {
            rtt_ms,
            jitter_ms,
            loss_bp,
            bandwidth_kbps,
            cost,
            relay_load: 0,
        })
    }

    pub const fn with_relay_load(mut self, relay_load: u8) -> Self {
        self.relay_load = relay_load;
        self
    }

    pub const fn with_bandwidth_kbps(mut self, bandwidth_kbps: u64) -> Self {
        self.bandwidth_kbps = bandwidth_kbps;
        self
    }

    pub const fn rtt_ms(self) -> u32 {
        self.rtt_ms
    }

    pub const fn jitter_ms(self) -> u32 {
        self.jitter_ms
    }

    pub const fn loss_bp(self) -> u16 {
        self.loss_bp
    }

    pub const fn bandwidth_kbps(self) -> u64 {
        self.bandwidth_kbps
    }

    pub const fn cost(self) -> u32 {
        self.cost
    }

    pub const fn relay_load(self) -> u8 {
        self.relay_load
    }

    pub fn blend(self, sample: Self, sample_permille: u16) -> Self {
        let weight = u64::from(sample_permille.min(1000));
        let keep = 1000 - weight;
        let mix = |old: u64, new: u64| -> u64 {
            (old.saturating_mul(keep)
                .saturating_add(new.saturating_mul(weight)))
                / 1000
        };
        Self {
            rtt_ms: mix(u64::from(self.rtt_ms), u64::from(sample.rtt_ms)) as u32,
            jitter_ms: mix(u64::from(self.jitter_ms), u64::from(sample.jitter_ms)) as u32,
            loss_bp: mix(u64::from(self.loss_bp), u64::from(sample.loss_bp)) as u16,
            bandwidth_kbps: mix(self.bandwidth_kbps, sample.bandwidth_kbps),
            cost: mix(u64::from(self.cost), u64::from(sample.cost)) as u32,
            relay_load: mix(u64::from(self.relay_load), u64::from(sample.relay_load)) as u8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_impossible_loss() {
        assert_eq!(
            PathMetrics::new(10, 1, 10_001, 100, 1),
            Err(MetricsError::LossOutOfRange(10_001))
        );
    }

    #[test]
    fn metrics_are_bounded_and_blended() {
        let old = PathMetrics::new(100, 20, 500, 10_000, 2)
            .unwrap()
            .with_relay_load(100);
        let sample = PathMetrics::new(200, 40, 1000, 20_000, 4)
            .unwrap()
            .with_relay_load(200);
        let blended = old.blend(sample, 250);
        assert_eq!(blended.rtt_ms(), 125);
        assert_eq!(blended.jitter_ms(), 25);
        assert_eq!(blended.loss_bp(), 625);
        assert_eq!(blended.bandwidth_kbps(), 12_500);
        assert_eq!(blended.cost(), 2);
        assert_eq!(blended.relay_load(), 125);
    }
}
