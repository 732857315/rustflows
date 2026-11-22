use std::collections::BTreeSet;

use thiserror::Error;

use crate::id::{InterfaceId, RegionId};
use crate::path::{PathCandidate, PathKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct PathKindSet(u8);

impl PathKindSet {
    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn all() -> Self {
        Self(0b1111)
    }

    pub const fn of(kind: PathKind) -> Self {
        Self(match kind {
            PathKind::Lan => 0b0001,
            PathKind::P2p => 0b0010,
            PathKind::Relay => 0b0100,
            PathKind::Tcp => 0b1000,
        })
    }

    pub fn insert(&mut self, kind: PathKind) {
        self.0 |= Self::of(kind).0;
    }

    pub const fn contains(self, kind: PathKind) -> bool {
        self.0 & Self::of(kind).0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }
}

impl FromIterator<PathKind> for PathKindSet {
    fn from_iter<T: IntoIterator<Item = PathKind>>(iter: T) -> Self {
        let mut set = Self::empty();
        for kind in iter {
            set.insert(kind);
        }
        set
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathMode {
    DirectOnly,
    RelayOnly,
    AllowedKinds(PathKindSet),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeteredPolicy {
    Allow,
    Deny,
    PreferUnmetered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PolicyError {
    #[error("allowed path kind set must not be empty")]
    EmptyKinds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PolicyViolation {
    #[error("path kind {0:?} is not allowed")]
    KindNotAllowed(PathKind),
    #[error("interface {0:?} is not allowed")]
    InterfaceNotAllowed(InterfaceId),
    #[error("path has no interface while the policy restricts interfaces")]
    InterfaceMissing,
    #[error("network region {0:?} is not allowed")]
    RegionNotAllowed(RegionId),
    #[error("path has no region while the policy restricts regions")]
    RegionMissing,
    #[error("relay region {actual:?} does not satisfy required region {required:?}")]
    RelayRegionMismatch {
        required: RegionId,
        actual: Option<RegionId>,
    },
    #[error("host candidates are disabled by policy")]
    HostCandidateDisallowed,
    #[error("metered paths are denied by policy")]
    MeteredDisallowed,
    #[error("{metric} {observed} exceeds policy limit {max}")]
    MetricTooHigh {
        metric: &'static str,
        observed: u64,
        max: u64,
    },
    #[error("{metric} {observed} is below policy minimum {min}")]
    MetricTooLow {
        metric: &'static str,
        observed: u64,
        min: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePolicy {
    mode: PathMode,
    allowed_interfaces: Option<BTreeSet<InterfaceId>>,
    allowed_regions: Option<BTreeSet<RegionId>>,
    allow_host_candidates: bool,
    metered: MeteredPolicy,
    max_rtt_ms: Option<u32>,
    max_jitter_ms: Option<u32>,
    max_loss_bp: Option<u16>,
    min_bandwidth_kbps: Option<u64>,
    max_cost: Option<u32>,
    max_relay_load: Option<u8>,
    relay_region: Option<RegionId>,
}

impl Default for RoutePolicy {
    fn default() -> Self {
        Self::all_paths()
    }
}

impl RoutePolicy {
    pub fn all_paths() -> Self {
        Self::base(PathMode::AllowedKinds(PathKindSet::all()))
    }

    pub fn direct_only() -> Self {
        Self::base(PathMode::DirectOnly)
    }

    pub fn relay_only() -> Self {
        Self::base(PathMode::RelayOnly)
    }

    pub fn allowing(kinds: PathKindSet) -> Result<Self, PolicyError> {
        if kinds.is_empty() {
            return Err(PolicyError::EmptyKinds);
        }
        Ok(Self::base(PathMode::AllowedKinds(kinds)))
    }

    fn base(mode: PathMode) -> Self {
        Self {
            mode,
            allowed_interfaces: None,
            allowed_regions: None,
            allow_host_candidates: true,
            metered: MeteredPolicy::Allow,
            max_rtt_ms: None,
            max_jitter_ms: None,
            max_loss_bp: None,
            min_bandwidth_kbps: None,
            max_cost: None,
            max_relay_load: None,
            relay_region: None,
        }
    }

    pub fn mode(&self) -> PathMode {
        self.mode
    }

    pub fn metered_policy(&self) -> MeteredPolicy {
        self.metered
    }

    pub fn allows_host_candidates(&self) -> bool {
        self.allow_host_candidates
    }

    pub fn with_allowed_interfaces(
        mut self,
        interfaces: impl IntoIterator<Item = InterfaceId>,
    ) -> Self {
        self.allowed_interfaces = Some(interfaces.into_iter().collect());
        self
    }

    pub fn with_allowed_regions(mut self, regions: impl IntoIterator<Item = RegionId>) -> Self {
        self.allowed_regions = Some(regions.into_iter().collect());
        self
    }

    pub const fn with_host_candidates(mut self, allowed: bool) -> Self {
        self.allow_host_candidates = allowed;
        self
    }

    pub const fn with_metered_policy(mut self, policy: MeteredPolicy) -> Self {
        self.metered = policy;
        self
    }

    pub const fn with_max_rtt_ms(mut self, max: u32) -> Self {
        self.max_rtt_ms = Some(max);
        self
    }

    pub const fn with_max_jitter_ms(mut self, max: u32) -> Self {
        self.max_jitter_ms = Some(max);
        self
    }

    pub const fn with_max_loss_bp(mut self, max: u16) -> Self {
        self.max_loss_bp = Some(max);
        self
    }

    pub const fn with_min_bandwidth_kbps(mut self, min: u64) -> Self {
        self.min_bandwidth_kbps = Some(min);
        self
    }

    pub const fn with_max_cost(mut self, max: u32) -> Self {
        self.max_cost = Some(max);
        self
    }

    pub const fn with_max_relay_load(mut self, max: u8) -> Self {
        self.max_relay_load = Some(max);
        self
    }

    pub const fn with_relay_region(mut self, region: RegionId) -> Self {
        self.relay_region = Some(region);
        self
    }

    pub fn check(&self, candidate: &PathCandidate) -> Result<(), PolicyViolation> {
        self.check_kind(candidate.kind())?;
        self.check_interface(candidate)?;
        self.check_region(candidate)?;
        if candidate.is_host_candidate() && !self.allow_host_candidates {
            return Err(PolicyViolation::HostCandidateDisallowed);
        }
        if candidate.is_metered() && matches!(self.metered, MeteredPolicy::Deny) {
            return Err(PolicyViolation::MeteredDisallowed);
        }
        self.check_metrics(candidate)
    }

    fn check_kind(&self, kind: PathKind) -> Result<(), PolicyViolation> {
        let allowed = match self.mode {
            PathMode::DirectOnly => kind.is_direct(),
            PathMode::RelayOnly => kind.is_relay(),
            PathMode::AllowedKinds(kinds) => kinds.contains(kind),
        };
        if allowed {
            Ok(())
        } else {
            Err(PolicyViolation::KindNotAllowed(kind))
        }
    }

    fn check_interface(&self, candidate: &PathCandidate) -> Result<(), PolicyViolation> {
        let Some(allowed) = self.allowed_interfaces.as_ref() else {
            return Ok(());
        };
        match candidate.interface() {
            Some(interface) if allowed.contains(&interface) => Ok(()),
            Some(interface) => Err(PolicyViolation::InterfaceNotAllowed(interface)),
            None => Err(PolicyViolation::InterfaceMissing),
        }
    }

    fn check_region(&self, candidate: &PathCandidate) -> Result<(), PolicyViolation> {
        if let Some(allowed) = self.allowed_regions.as_ref() {
            let region = candidate.region().or(candidate.relay_region());
            let Some(region) = region else {
                return Err(PolicyViolation::RegionMissing);
            };
            if !allowed.contains(&region) {
                return Err(PolicyViolation::RegionNotAllowed(region));
            }
        }
        if candidate.kind() == PathKind::Relay
            && let Some(required) = self.relay_region
        {
            let actual = candidate.relay_region().or(candidate.region());
            if actual != Some(required) {
                return Err(PolicyViolation::RelayRegionMismatch { required, actual });
            }
        }
        Ok(())
    }

    fn check_metrics(&self, candidate: &PathCandidate) -> Result<(), PolicyViolation> {
        let metrics = candidate.metrics();
        if let Some(max) = self.max_rtt_ms
            && metrics.rtt_ms() > max
        {
            return Err(PolicyViolation::MetricTooHigh {
                metric: "rtt_ms",
                observed: u64::from(metrics.rtt_ms()),
                max: u64::from(max),
            });
        }
        if let Some(max) = self.max_jitter_ms
            && metrics.jitter_ms() > max
        {
            return Err(PolicyViolation::MetricTooHigh {
                metric: "jitter_ms",
                observed: u64::from(metrics.jitter_ms()),
                max: u64::from(max),
            });
        }
        if let Some(max) = self.max_loss_bp
            && metrics.loss_bp() > max
        {
            return Err(PolicyViolation::MetricTooHigh {
                metric: "loss_bp",
                observed: u64::from(metrics.loss_bp()),
                max: u64::from(max),
            });
        }
        if let Some(min) = self.min_bandwidth_kbps
            && metrics.bandwidth_kbps() < min
        {
            return Err(PolicyViolation::MetricTooLow {
                metric: "bandwidth_kbps",
                observed: metrics.bandwidth_kbps(),
                min,
            });
        }
        if let Some(max) = self.max_cost
            && metrics.cost() > max
        {
            return Err(PolicyViolation::MetricTooHigh {
                metric: "cost",
                observed: u64::from(metrics.cost()),
                max: u64::from(max),
            });
        }
        if let Some(max) = self.max_relay_load
            && metrics.relay_load() > max
        {
            return Err(PolicyViolation::MetricTooHigh {
                metric: "relay_load",
                observed: u64::from(metrics.relay_load()),
                max: u64::from(max),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::PathId;
    use crate::metrics::PathMetrics;
    use crate::path::{AuthStrength, CryptoProfile, PathSecurity};

    fn device(byte: u8) -> rf_proto::DeviceId {
        rf_proto::DeviceId([byte; 16])
    }

    fn candidate(kind: PathKind) -> PathCandidate {
        PathCandidate::new(
            PathId::new(1).unwrap(),
            kind,
            PathSecurity::secure(
                device(1),
                CryptoProfile::Intl,
                AuthStrength::MutualWithConsent,
            ),
            None,
        )
        .with_metrics(PathMetrics::new(20, 2, 10, 50_000, 2).unwrap())
    }

    #[test]
    fn modes_enforce_direct_and_relay_only() {
        let direct = RoutePolicy::direct_only();
        assert!(direct.check(&candidate(PathKind::Lan)).is_ok());
        assert_eq!(
            direct.check(&candidate(PathKind::Relay)),
            Err(PolicyViolation::KindNotAllowed(PathKind::Relay))
        );
        let relay = RoutePolicy::relay_only();
        assert!(relay.check(&candidate(PathKind::Relay)).is_ok());
        assert_eq!(
            relay.check(&candidate(PathKind::P2p)),
            Err(PolicyViolation::KindNotAllowed(PathKind::P2p))
        );
    }

    #[test]
    fn allowed_kind_set_rejects_empty_and_other_kinds() {
        assert_eq!(
            RoutePolicy::allowing(PathKindSet::empty()),
            Err(PolicyError::EmptyKinds)
        );
        let policy =
            RoutePolicy::allowing([PathKind::Lan, PathKind::Tcp].into_iter().collect()).unwrap();
        assert!(policy.check(&candidate(PathKind::Tcp)).is_ok());
        assert_eq!(
            policy.check(&candidate(PathKind::P2p)),
            Err(PolicyViolation::KindNotAllowed(PathKind::P2p))
        );
        assert_eq!(PathKindSet::all().len(), 4);
    }

    #[test]
    fn interface_region_host_and_metered_rules_are_enforced() {
        let interface = InterfaceId::new(2).unwrap();
        let region = RegionId::new(7).unwrap();
        let policy = RoutePolicy::all_paths()
            .with_allowed_interfaces([interface])
            .with_allowed_regions([region])
            .with_host_candidates(false)
            .with_metered_policy(MeteredPolicy::Deny);
        let base = candidate(PathKind::Lan)
            .with_interface(interface)
            .with_region(region);
        assert!(policy.check(&base).is_ok());
        let other_interface = base.clone().with_interface(InterfaceId::new(3).unwrap());
        assert!(matches!(
            policy.check(&other_interface),
            Err(PolicyViolation::InterfaceNotAllowed(_))
        ));
        let other_region = base.clone().with_region(RegionId::new(8).unwrap());
        assert!(matches!(
            policy.check(&other_region),
            Err(PolicyViolation::RegionNotAllowed(_))
        ));
        let host = base.clone().with_host_candidate();
        assert_eq!(
            policy.check(&host),
            Err(PolicyViolation::HostCandidateDisallowed)
        );
        let metered = base.clone().with_metered();
        assert_eq!(
            policy.check(&metered),
            Err(PolicyViolation::MeteredDisallowed)
        );
    }

    #[test]
    fn relay_region_and_metric_limits_are_enforced() {
        let region = RegionId::new(5).unwrap();
        let policy = RoutePolicy::all_paths()
            .with_relay_region(region)
            .with_max_rtt_ms(30)
            .with_max_jitter_ms(5)
            .with_max_loss_bp(20)
            .with_min_bandwidth_kbps(10_000)
            .with_max_cost(3)
            .with_max_relay_load(100);
        let relay = candidate(PathKind::Relay).with_relay_region(region);
        assert!(policy.check(&relay).is_ok());
        let wrong_region = relay.clone().with_relay_region(RegionId::new(6).unwrap());
        assert_eq!(
            policy.check(&wrong_region),
            Err(PolicyViolation::RelayRegionMismatch {
                required: region,
                actual: Some(RegionId::new(6).unwrap()),
            })
        );
        let slow = relay.clone().with_metrics(
            PathMetrics::new(31, 2, 10, 50_000, 2)
                .unwrap()
                .with_relay_load(200),
        );
        assert!(matches!(
            policy.check(&slow),
            Err(PolicyViolation::MetricTooHigh {
                metric: "rtt_ms",
                ..
            })
        ));
        let costly = relay.with_metrics(PathMetrics::new(10, 2, 10, 5_000, 4).unwrap());
        assert!(matches!(
            policy.check(&costly),
            Err(PolicyViolation::MetricTooLow { .. })
        ));
    }
}
