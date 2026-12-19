use crate::metrics::PathMetrics;
use crate::path::PathCandidate;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Workload {
    Desktop,
    Kvm,
    Ssh,
    Grid,
    File,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PathScore(u64);

impl PathScore {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScoringProfile {
    pub rtt: u32,
    pub jitter: u32,
    pub loss: u32,
    pub bandwidth: u32,
    pub cost: u32,
    pub relay_load: u32,
    pub metered: u32,
}

impl ScoringProfile {
    pub const fn for_workload(workload: Workload) -> Self {
        match workload {
            Workload::Desktop => Self {
                rtt: 4,
                jitter: 2,
                loss: 3,
                bandwidth: 3,
                cost: 1,
                relay_load: 1,
                metered: 1,
            },
            Workload::Kvm => Self {
                rtt: 5,
                jitter: 4,
                loss: 4,
                bandwidth: 2,
                cost: 1,
                relay_load: 2,
                metered: 1,
            },
            Workload::Ssh => Self {
                rtt: 5,
                jitter: 3,
                loss: 5,
                bandwidth: 1,
                cost: 1,
                relay_load: 1,
                metered: 1,
            },
            Workload::Grid => Self {
                rtt: 2,
                jitter: 2,
                loss: 3,
                bandwidth: 4,
                cost: 2,
                relay_load: 2,
                metered: 1,
            },
            Workload::File => Self {
                rtt: 1,
                jitter: 1,
                loss: 4,
                bandwidth: 6,
                cost: 4,
                relay_load: 1,
                metered: 3,
            },
            Workload::Audio => Self {
                rtt: 4,
                jitter: 5,
                loss: 4,
                bandwidth: 2,
                cost: 2,
                relay_load: 1,
                metered: 1,
            },
        }
    }

    pub const fn with_metered_weight(mut self, metered: u32) -> Self {
        self.metered = metered;
        self
    }

    pub fn score(&self, metrics: PathMetrics, metered: bool) -> PathScore {
        self.score_with_metered_weight(metrics, metered, self.metered)
    }

    pub fn score_with_metered_weight(
        &self,
        metrics: PathMetrics,
        metered: bool,
        metered_weight: u32,
    ) -> PathScore {
        let bandwidth = metrics.bandwidth_kbps().min(200_000) / 200;
        let relay = 1_000 - (u64::from(metrics.relay_load()) * 1_000 / 255);
        let components = [
            (self.rtt, latency_component(metrics.rtt_ms())),
            (self.jitter, latency_component(metrics.jitter_ms())),
            (self.loss, loss_component(metrics.loss_bp())),
            (self.bandwidth, bandwidth),
            (self.cost, cost_component(metrics.cost())),
            (self.relay_load, relay),
            (metered_weight, if metered { 0 } else { 1_000 }),
        ];
        let mut total_weight = 0u128;
        let mut weighted = 0u128;
        for (weight, component) in components {
            let weight = u128::from(weight);
            total_weight += weight;
            weighted += weight * u128::from(component);
        }
        if total_weight == 0 {
            return PathScore(0);
        }
        let score = weighted / total_weight;
        PathScore(u64::try_from(score).unwrap_or(u64::MAX))
    }

    pub fn score_candidate(&self, candidate: &PathCandidate, metered_weight: u32) -> PathScore {
        self.score_with_metered_weight(candidate.metrics(), candidate.is_metered(), metered_weight)
    }
}

fn latency_component(value: u32) -> u64 {
    1_000 - u64::from(value.min(1_000))
}

fn loss_component(loss_bp: u16) -> u64 {
    1_000 - u64::from(loss_bp) / 10
}

fn cost_component(cost: u32) -> u64 {
    1_000 - u64::from(cost.min(1_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(rtt: u32, jitter: u32, loss: u16, bandwidth: u64, cost: u32) -> PathMetrics {
        PathMetrics::new(rtt, jitter, loss, bandwidth, cost).unwrap()
    }

    #[test]
    fn workload_weights_favor_expected_resources() {
        let low_latency = metrics(5, 1, 0, 10_000, 1);
        let high_bandwidth = metrics(300, 5, 0, 200_000, 1);
        let ssh = ScoringProfile::for_workload(Workload::Ssh);
        assert!(ssh.score(low_latency, false) > ssh.score(high_bandwidth, false));
        let file = ScoringProfile::for_workload(Workload::File);
        assert!(file.score(high_bandwidth, false) > file.score(low_latency, false));
        let audio = ScoringProfile::for_workload(Workload::Audio);
        let stable = metrics(25, 1, 0, 20_000, 1);
        let jittery = metrics(25, 200, 0, 20_000, 1);
        assert!(audio.score(stable, false) > audio.score(jittery, false));
    }

    #[test]
    fn metered_penalty_and_cost_change_selection() {
        let profile = ScoringProfile::for_workload(Workload::File);
        let same = metrics(20, 2, 10, 100_000, 1);
        assert!(profile.score(same, false) > profile.score(same, true));
        let cheap = metrics(20, 2, 10, 100_000, 1);
        let expensive = metrics(20, 2, 10, 100_000, 800);
        assert!(profile.score(cheap, false) > profile.score(expensive, false));
    }

    #[test]
    fn scores_are_deterministic_and_bounded() {
        let profile = ScoringProfile::for_workload(Workload::Desktop);
        let m = metrics(0, 0, 0, 1_000_000, 0);
        assert_eq!(profile.score(m, false), PathScore::new(1_000));
        let zero = ScoringProfile {
            rtt: 0,
            jitter: 0,
            loss: 0,
            bandwidth: 0,
            cost: 0,
            relay_load: 0,
            metered: 0,
        };
        assert_eq!(zero.score(m, true), PathScore::new(0));
    }

    #[test]
    fn score_candidate_uses_candidate_metering() {
        use crate::id::PathId;
        use crate::path::{AuthStrength, CryptoProfile, PathKind, PathSecurity};
        let candidate = PathCandidate::new(
            PathId::new(1).unwrap(),
            PathKind::Lan,
            PathSecurity::secure(
                rf_proto::DeviceId([1; 16]),
                CryptoProfile::Intl,
                AuthStrength::Mutual,
            ),
            None,
        )
        .with_metrics(metrics(10, 1, 0, 100_000, 1))
        .with_metered();
        let profile = ScoringProfile::for_workload(Workload::Kvm);
        assert_eq!(
            profile.score_candidate(&candidate, profile.metered),
            profile.score(candidate.metrics(), true)
        );
    }
}
