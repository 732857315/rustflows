use rf_proto::DeviceId;
use thiserror::Error;

use crate::id::{InterfaceId, PathId, RegionId};
use crate::metrics::PathMetrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PathKind {
    Lan,
    P2p,
    Relay,
    Tcp,
}

impl PathKind {
    pub const fn is_direct(self) -> bool {
        !matches!(self, Self::Relay)
    }

    pub const fn is_relay(self) -> bool {
        matches!(self, Self::Relay)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CryptoProfile {
    Intl,
    IntlHybrid,
    CnTls13,
    CnTlcp,
    CnHybrid,
}

impl CryptoProfile {
    pub const fn rank(self) -> u8 {
        match self {
            Self::Intl => 1,
            Self::IntlHybrid => 2,
            Self::CnTls13 => 3,
            Self::CnTlcp => 4,
            Self::CnHybrid => 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AuthStrength {
    DeviceKey,
    Mutual,
    MutualWithConsent,
}

impl AuthStrength {
    pub const fn rank(self) -> u8 {
        match self {
            Self::DeviceKey => 1,
            Self::Mutual => 2,
            Self::MutualWithConsent => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathSecurity {
    device: DeviceId,
    profile: CryptoProfile,
    auth: AuthStrength,
    encrypted: bool,
    authenticated: bool,
}

impl PathSecurity {
    pub const fn secure(device: DeviceId, profile: CryptoProfile, auth: AuthStrength) -> Self {
        Self {
            device,
            profile,
            auth,
            encrypted: true,
            authenticated: true,
        }
    }

    pub const fn unencrypted(device: DeviceId, profile: CryptoProfile, auth: AuthStrength) -> Self {
        Self {
            device,
            profile,
            auth,
            encrypted: false,
            authenticated: true,
        }
    }

    pub const fn unauthenticated(
        device: DeviceId,
        profile: CryptoProfile,
        auth: AuthStrength,
    ) -> Self {
        Self {
            device,
            profile,
            auth,
            encrypted: true,
            authenticated: false,
        }
    }

    pub const fn device(self) -> DeviceId {
        self.device
    }

    pub const fn profile(self) -> CryptoProfile {
        self.profile
    }

    pub const fn auth(self) -> AuthStrength {
        self.auth
    }

    pub const fn is_encrypted(self) -> bool {
        self.encrypted
    }

    pub const fn is_authenticated(self) -> bool {
        self.authenticated
    }

    pub const fn is_secure(self) -> bool {
        self.encrypted && self.authenticated
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CandidateState {
    Candidate,
    Probing,
    Active,
    Standby,
    Failed,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CandidateAction {
    StartProbe,
    ProbeSucceeded,
    ProbeFailed,
    Activate,
    Standby,
    Demote,
    Fail,
    Expire,
    Revive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CandidateError {
    #[error("candidate in state {state:?} cannot {action:?}")]
    InvalidTransition {
        state: CandidateState,
        action: CandidateAction,
    },
    #[error("expired candidates cannot be revived")]
    Expired,
}

#[derive(Debug, Clone)]
pub struct PathCandidate {
    id: PathId,
    kind: PathKind,
    state: CandidateState,
    probe_passed: bool,
    metrics: PathMetrics,
    interface: Option<InterfaceId>,
    region: Option<RegionId>,
    relay_region: Option<RegionId>,
    host_candidate: bool,
    metered: bool,
    expires_at: Option<u64>,
    failed_at: Option<u64>,
    security: PathSecurity,
}

impl PathCandidate {
    pub fn new(
        id: PathId,
        kind: PathKind,
        security: PathSecurity,
        expires_at: Option<u64>,
    ) -> Self {
        Self {
            id,
            kind,
            state: CandidateState::Candidate,
            probe_passed: false,
            metrics: PathMetrics::zero(),
            interface: None,
            region: None,
            relay_region: None,
            host_candidate: false,
            metered: false,
            expires_at,
            failed_at: None,
            security,
        }
    }

    pub const fn id(&self) -> PathId {
        self.id
    }

    pub const fn kind(&self) -> PathKind {
        self.kind
    }

    pub const fn state(&self) -> CandidateState {
        self.state
    }

    pub const fn probe_passed(&self) -> bool {
        self.probe_passed
    }

    pub const fn metrics(&self) -> PathMetrics {
        self.metrics
    }

    pub const fn security(&self) -> PathSecurity {
        self.security
    }

    pub const fn interface(&self) -> Option<InterfaceId> {
        self.interface
    }

    pub const fn region(&self) -> Option<RegionId> {
        self.region
    }

    pub const fn relay_region(&self) -> Option<RegionId> {
        self.relay_region
    }

    pub const fn is_host_candidate(&self) -> bool {
        self.host_candidate
    }

    pub const fn is_metered(&self) -> bool {
        self.metered
    }

    pub const fn expires_at(&self) -> Option<u64> {
        self.expires_at
    }

    pub const fn failed_at(&self) -> Option<u64> {
        self.failed_at
    }

    pub fn with_metrics(mut self, metrics: PathMetrics) -> Self {
        self.metrics = metrics;
        self
    }

    pub fn with_interface(mut self, interface: InterfaceId) -> Self {
        self.interface = Some(interface);
        self
    }

    pub fn with_region(mut self, region: RegionId) -> Self {
        self.region = Some(region);
        self
    }

    pub fn with_relay_region(mut self, region: RegionId) -> Self {
        self.relay_region = Some(region);
        self
    }

    pub const fn with_host_candidate(mut self) -> Self {
        self.host_candidate = true;
        self
    }

    pub const fn with_metered(mut self) -> Self {
        self.metered = true;
        self
    }

    pub fn set_metrics(&mut self, metrics: PathMetrics) {
        self.metrics = metrics;
    }

    pub const fn is_expired_at(&self, now: u64) -> bool {
        match self.expires_at {
            Some(deadline) => now >= deadline,
            None => false,
        }
    }

    pub const fn is_ready_at(&self, now: u64) -> bool {
        matches!(
            self.state,
            CandidateState::Candidate | CandidateState::Standby
        ) && self.probe_passed
            && !self.is_expired_at(now)
    }

    pub const fn is_active(&self) -> bool {
        matches!(self.state, CandidateState::Active)
    }

    pub fn start_probe(&mut self) -> Result<(), CandidateError> {
        if !matches!(self.state, CandidateState::Candidate) {
            return Err(self.invalid(CandidateAction::StartProbe));
        }
        self.state = CandidateState::Probing;
        self.probe_passed = false;
        Ok(())
    }

    pub fn probe_succeeded(&mut self) -> Result<(), CandidateError> {
        if !matches!(self.state, CandidateState::Probing) {
            return Err(self.invalid(CandidateAction::ProbeSucceeded));
        }
        self.state = CandidateState::Candidate;
        self.probe_passed = true;
        Ok(())
    }

    pub fn probe_failed(&mut self, now: u64) -> Result<(), CandidateError> {
        if !matches!(self.state, CandidateState::Probing) {
            return Err(self.invalid(CandidateAction::ProbeFailed));
        }
        self.state = CandidateState::Failed;
        self.probe_passed = false;
        self.failed_at = Some(now);
        Ok(())
    }

    pub fn activate(&mut self) -> Result<(), CandidateError> {
        if !self.probe_passed
            || !matches!(
                self.state,
                CandidateState::Candidate | CandidateState::Standby
            )
        {
            return Err(self.invalid(CandidateAction::Activate));
        }
        self.state = CandidateState::Active;
        Ok(())
    }

    pub fn mark_standby(&mut self) -> Result<(), CandidateError> {
        if !self.probe_passed
            || !matches!(
                self.state,
                CandidateState::Candidate | CandidateState::Active
            )
        {
            return Err(self.invalid(CandidateAction::Standby));
        }
        self.state = CandidateState::Standby;
        Ok(())
    }

    pub fn demote(&mut self) -> Result<(), CandidateError> {
        if !matches!(self.state, CandidateState::Active | CandidateState::Standby) {
            return Err(self.invalid(CandidateAction::Demote));
        }
        self.state = CandidateState::Candidate;
        Ok(())
    }

    pub fn fail(&mut self, now: u64) -> Result<(), CandidateError> {
        if matches!(self.state, CandidateState::Expired) {
            return Err(CandidateError::Expired);
        }
        self.state = CandidateState::Failed;
        self.probe_passed = false;
        self.failed_at = Some(now);
        Ok(())
    }

    pub fn expire(&mut self) -> Result<(), CandidateError> {
        if matches!(self.state, CandidateState::Active | CandidateState::Expired) {
            return Err(self.invalid(CandidateAction::Expire));
        }
        self.state = CandidateState::Expired;
        self.probe_passed = false;
        Ok(())
    }

    pub fn revive(&mut self, now: u64, cooldown_ms: u64) -> Result<bool, CandidateError> {
        if !matches!(self.state, CandidateState::Failed) {
            return Err(self.invalid(CandidateAction::Revive));
        }
        let ready_at = self.failed_at.unwrap_or(0).saturating_add(cooldown_ms);
        if now < ready_at {
            return Ok(false);
        }
        self.state = CandidateState::Candidate;
        self.probe_passed = false;
        self.failed_at = None;
        Ok(true)
    }

    fn invalid(&self, action: CandidateAction) -> CandidateError {
        CandidateError::InvalidTransition {
            state: self.state,
            action,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::PathMetrics;

    fn device(byte: u8) -> DeviceId {
        DeviceId([byte; 16])
    }

    fn candidate() -> PathCandidate {
        PathCandidate::new(
            PathId::new(1).unwrap(),
            PathKind::Lan,
            PathSecurity::secure(
                device(1),
                CryptoProfile::Intl,
                AuthStrength::MutualWithConsent,
            ),
            None,
        )
        .with_metrics(PathMetrics::new(10, 1, 0, 100_000, 1).unwrap())
    }

    #[test]
    fn probe_lifecycle_is_strict() {
        let mut c = candidate();
        assert_eq!(c.state(), CandidateState::Candidate);
        assert!(!c.is_ready_at(0));
        c.start_probe().unwrap();
        assert_eq!(c.state(), CandidateState::Probing);
        c.probe_succeeded().unwrap();
        assert_eq!(c.state(), CandidateState::Candidate);
        assert!(c.is_ready_at(0));
        c.activate().unwrap();
        assert!(c.is_active());
        c.mark_standby().unwrap();
        assert_eq!(c.state(), CandidateState::Standby);
        c.demote().unwrap();
        assert_eq!(c.state(), CandidateState::Candidate);
    }

    #[test]
    fn invalid_transitions_and_expiry_are_reported() {
        let mut c = candidate();
        assert!(c.probe_succeeded().is_err());
        c.start_probe().unwrap();
        c.probe_failed(100).unwrap();
        assert_eq!(c.state(), CandidateState::Failed);
        assert_eq!(c.failed_at(), Some(100));
        assert!(!c.revive(200, 500).unwrap());
        assert!(c.revive(600, 500).unwrap());
        assert_eq!(c.state(), CandidateState::Candidate);
        assert!(!c.probe_passed());
        c.expire().unwrap();
        assert_eq!(c.state(), CandidateState::Expired);
        assert_eq!(c.fail(1000), Err(CandidateError::Expired));
    }

    #[test]
    fn security_constructors_expose_insecure_values_for_validation() {
        let d = device(3);
        assert!(PathSecurity::secure(d, CryptoProfile::Intl, AuthStrength::Mutual).is_secure());
        assert!(
            !PathSecurity::unencrypted(d, CryptoProfile::Intl, AuthStrength::Mutual).is_secure()
        );
        assert!(
            !PathSecurity::unauthenticated(d, CryptoProfile::Intl, AuthStrength::Mutual)
                .is_secure()
        );
    }
}
