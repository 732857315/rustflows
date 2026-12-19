use std::collections::BTreeMap;

use thiserror::Error;

use crate::id::{PathId, SessionId};
use crate::migration::{MigrationError, MigrationGuard, SecurityContext};
use crate::path::{CandidateError, CandidateState, PathCandidate};
use crate::policy::RoutePolicy;
use crate::scoring::{PathScore, ScoringProfile, Workload};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterConfig {
    pub min_dwell_ms: u64,
    pub switch_margin: u64,
    pub failure_cooldown_ms: u64,
    pub max_candidates: usize,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            min_dwell_ms: 2_000,
            switch_margin: 40,
            failure_cooldown_ms: 5_000,
            max_candidates: 32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RouteError {
    #[error("unknown path {0}")]
    UnknownPath(PathId),
    #[error("duplicate path {0}")]
    DuplicatePath(PathId),
    #[error("candidate limit {0} reached")]
    CandidateLimit(usize),
    #[error("path identity does not match the session identity")]
    IdentityMismatch,
    #[error("path does not provide authenticated encryption")]
    InsecurePath,
    #[error("candidate transition failed: {0}")]
    Candidate(#[from] CandidateError),
    #[error("migration rejected: {0}")]
    Migration(#[from] MigrationError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteStatus {
    pub active: Option<PathId>,
    pub standby: Option<PathId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteReason {
    Initial,
    BetterScore,
    ActiveFailed,
    ActiveUnusable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteDecision {
    pub previous: Option<PathId>,
    pub selected: PathId,
    pub standby: Option<PathId>,
    pub reason: RouteReason,
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteUpdate {
    Unchanged(RouteStatus),
    Switched {
        decision: RouteDecision,
        status: RouteStatus,
    },
    NoViablePath {
        previous: Option<PathId>,
        status: RouteStatus,
        at: u64,
    },
}

impl RouteUpdate {
    pub const fn status(self) -> RouteStatus {
        match self {
            Self::Unchanged(status)
            | Self::Switched { status, .. }
            | Self::NoViablePath { status, .. } => status,
        }
    }

    pub const fn decision(self) -> Option<RouteDecision> {
        match self {
            Self::Switched { decision, .. } => Some(decision),
            Self::Unchanged(_) | Self::NoViablePath { .. } => None,
        }
    }

    pub const fn active(self) -> Option<PathId> {
        self.status().active
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TickReport {
    pub expired: Vec<PathId>,
    pub revived: Vec<PathId>,
}

impl TickReport {
    pub fn is_empty(&self) -> bool {
        self.expired.is_empty() && self.revived.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct PathRouter {
    session: SessionId,
    context: SecurityContext,
    policy: RoutePolicy,
    workload: Workload,
    profile: ScoringProfile,
    config: RouterConfig,
    candidates: BTreeMap<PathId, PathCandidate>,
    active: Option<PathId>,
    standby: Option<PathId>,
    last_switch: Option<u64>,
}

impl PathRouter {
    pub fn new(
        session: SessionId,
        context: SecurityContext,
        policy: RoutePolicy,
        workload: Workload,
        config: RouterConfig,
    ) -> Self {
        Self {
            session,
            context,
            policy,
            workload,
            profile: ScoringProfile::for_workload(workload),
            config,
            candidates: BTreeMap::new(),
            active: None,
            standby: None,
            last_switch: None,
        }
    }

    pub const fn session(&self) -> SessionId {
        self.session
    }

    pub const fn context(&self) -> SecurityContext {
        self.context
    }

    pub fn policy(&self) -> &RoutePolicy {
        &self.policy
    }

    pub const fn workload(&self) -> Workload {
        self.workload
    }

    pub const fn config(&self) -> &RouterConfig {
        &self.config
    }

    pub const fn active(&self) -> Option<PathId> {
        self.active
    }

    pub const fn standby(&self) -> Option<PathId> {
        self.standby
    }

    pub const fn status(&self) -> RouteStatus {
        RouteStatus {
            active: self.active,
            standby: self.standby,
        }
    }

    pub fn candidate(&self, path: PathId) -> Option<&PathCandidate> {
        self.candidates.get(&path)
    }

    pub fn candidates(&self) -> impl Iterator<Item = &PathCandidate> {
        self.candidates.values()
    }

    pub fn set_policy(&mut self, policy: RoutePolicy) {
        self.policy = policy;
    }

    pub fn set_workload(&mut self, workload: Workload) {
        self.workload = workload;
        self.profile = ScoringProfile::for_workload(workload);
    }

    pub fn add_candidate(&mut self, candidate: PathCandidate) -> Result<(), RouteError> {
        let id = candidate.id();
        if self.candidates.contains_key(&id) {
            return Err(RouteError::DuplicatePath(id));
        }
        if self.candidates.len() >= self.config.max_candidates {
            return Err(RouteError::CandidateLimit(self.config.max_candidates));
        }
        if candidate.security().device() != self.context.device() {
            return Err(RouteError::IdentityMismatch);
        }
        if !candidate.security().is_secure() {
            return Err(RouteError::InsecurePath);
        }
        self.candidates.insert(id, candidate);
        Ok(())
    }

    pub fn start_probe(&mut self, path: PathId) -> Result<(), RouteError> {
        self.candidate_mut(path)?.start_probe()?;
        Ok(())
    }

    pub fn report_probe(
        &mut self,
        path: PathId,
        success: bool,
        now: u64,
    ) -> Result<(), RouteError> {
        let candidate = self.candidate_mut(path)?;
        if success {
            candidate.probe_succeeded()?;
        } else {
            candidate.probe_failed(now)?;
        }
        Ok(())
    }

    pub fn update_metrics(
        &mut self,
        path: PathId,
        metrics: crate::metrics::PathMetrics,
    ) -> Result<(), RouteError> {
        self.candidate_mut(path)?.set_metrics(metrics);
        Ok(())
    }

    pub fn migration_check(&self, path: PathId) -> Result<(), RouteError> {
        let candidate = self
            .candidates
            .get(&path)
            .ok_or(RouteError::UnknownPath(path))?;
        Ok(MigrationGuard::evaluate(
            &self.context,
            &candidate.security(),
        )?)
    }

    pub fn score_for(&self, path: PathId) -> Option<PathScore> {
        self.candidates
            .get(&path)
            .map(|candidate| self.score(candidate))
    }

    pub fn select(&mut self, now: u64) -> Result<RouteUpdate, RouteError> {
        self.tick(now);
        self.evaluate(now, RouteReason::Initial, None)
    }

    pub fn fail_path(&mut self, path: PathId, now: u64) -> Result<RouteUpdate, RouteError> {
        self.tick(now);
        let was_active = self.active == Some(path);
        let was_standby = self.standby == Some(path);
        self.candidate_mut(path)?.fail(now)?;
        if was_active {
            self.active = None;
            self.standby = None;
            self.evaluate(now, RouteReason::ActiveFailed, Some(path))
        } else {
            if was_standby {
                self.standby = None;
            }
            let active = self.active;
            let standby = self.best_standby(now, active);
            self.set_route(active, standby, now)?;
            Ok(RouteUpdate::Unchanged(self.status()))
        }
    }

    pub fn tick(&mut self, now: u64) -> TickReport {
        let mut report = TickReport::default();
        let ids: Vec<PathId> = self.candidates.keys().copied().collect();
        let cooldown = self.config.failure_cooldown_ms;
        let mut standby_expired = false;
        for id in ids {
            let Some(candidate) = self.candidates.get_mut(&id) else {
                continue;
            };
            if self.active != Some(id) && candidate.is_expired_at(now) {
                if !matches!(candidate.state(), CandidateState::Expired)
                    && candidate.expire().is_ok()
                {
                    report.expired.push(id);
                    if self.standby == Some(id) {
                        standby_expired = true;
                    }
                }
                continue;
            }
            if matches!(candidate.state(), CandidateState::Failed)
                && matches!(candidate.revive(now, cooldown), Ok(true))
            {
                report.revived.push(id);
            }
        }
        if standby_expired {
            self.standby = None;
        }
        report
    }

    fn evaluate(
        &mut self,
        now: u64,
        new_reason: RouteReason,
        previous_override: Option<PathId>,
    ) -> Result<RouteUpdate, RouteError> {
        let prior_active = self.active;
        let reported_previous = prior_active.or(previous_override);
        let active_valid = prior_active
            .and_then(|id| self.candidates.get(&id))
            .is_some_and(|candidate| self.active_eligible(candidate));
        let metered_weight = self.metered_weight();
        let mut scored: Vec<(PathId, PathScore)> = self
            .candidates
            .values()
            .filter(|candidate| {
                (prior_active == Some(candidate.id()) && active_valid)
                    || self.selectable(candidate, now)
            })
            .map(|candidate| {
                (
                    candidate.id(),
                    self.profile.score_candidate(candidate, metered_weight),
                )
            })
            .collect();
        scored.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));

        if active_valid {
            let active_score = prior_active
                .and_then(|id| scored.iter().find(|(path, _)| Some(*path) == Some(id)))
                .map(|(_, score)| *score)
                .unwrap_or(PathScore::new(0));
            let challenger = scored
                .iter()
                .find(|(path, _)| Some(*path) != prior_active)
                .copied();
            let dwell_ok = self
                .last_switch
                .is_none_or(|at| now.saturating_sub(at) >= self.config.min_dwell_ms);
            if let Some((challenger_id, challenger_score)) = challenger
                && dwell_ok
                && challenger_score.get()
                    > active_score.get().saturating_add(self.config.switch_margin)
            {
                let standby = scored
                    .iter()
                    .find(|(path, _)| *path != challenger_id)
                    .map(|(path, _)| *path);
                self.set_route(Some(challenger_id), standby, now)?;
                let decision = RouteDecision {
                    previous: prior_active,
                    selected: challenger_id,
                    standby,
                    reason: RouteReason::BetterScore,
                    at: now,
                };
                return Ok(RouteUpdate::Switched {
                    decision,
                    status: self.status(),
                });
            }
            let standby = scored
                .iter()
                .find(|(path, _)| Some(*path) != prior_active)
                .map(|(path, _)| *path);
            self.set_route(prior_active, standby, now)?;
            return Ok(RouteUpdate::Unchanged(self.status()));
        }

        let selected = scored.first().map(|(path, _)| *path);
        let standby = scored
            .iter()
            .find(|(path, _)| Some(*path) != selected)
            .map(|(path, _)| *path);
        self.set_route(selected, standby, now)?;
        match selected {
            Some(selected) => {
                let reason = if prior_active.is_some() {
                    RouteReason::ActiveUnusable
                } else {
                    new_reason
                };
                let decision = RouteDecision {
                    previous: reported_previous,
                    selected,
                    standby,
                    reason,
                    at: now,
                };
                Ok(RouteUpdate::Switched {
                    decision,
                    status: self.status(),
                })
            }
            None => Ok(RouteUpdate::NoViablePath {
                previous: reported_previous,
                status: self.status(),
                at: now,
            }),
        }
    }

    fn set_route(
        &mut self,
        active: Option<PathId>,
        standby: Option<PathId>,
        now: u64,
    ) -> Result<(), RouteError> {
        for (id, candidate) in &mut self.candidates {
            if Some(*id) == active {
                if candidate.state() != CandidateState::Active {
                    candidate.activate()?;
                }
            } else if Some(*id) == standby {
                if candidate.state() != CandidateState::Standby {
                    candidate.mark_standby()?;
                }
            } else if matches!(
                candidate.state(),
                CandidateState::Active | CandidateState::Standby
            ) {
                candidate.demote()?;
            }
        }
        if self.active != active {
            self.last_switch = Some(now);
        }
        self.active = active;
        self.standby = standby;
        Ok(())
    }

    fn best_standby(&self, now: u64, active: Option<PathId>) -> Option<PathId> {
        let metered_weight = self.metered_weight();
        let mut scored: Vec<(PathId, PathScore)> = self
            .candidates
            .values()
            .filter(|candidate| Some(candidate.id()) != active && self.selectable(candidate, now))
            .map(|candidate| {
                (
                    candidate.id(),
                    self.profile.score_candidate(candidate, metered_weight),
                )
            })
            .collect();
        scored.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        scored.first().map(|(path, _)| *path)
    }

    fn selectable(&self, candidate: &PathCandidate, now: u64) -> bool {
        candidate.is_ready_at(now)
            && candidate.security().is_secure()
            && self.policy.check(candidate).is_ok()
            && MigrationGuard::evaluate(&self.context, &candidate.security()).is_ok()
    }

    fn active_eligible(&self, candidate: &PathCandidate) -> bool {
        candidate.is_active()
            && candidate.security().is_secure()
            && self.policy.check(candidate).is_ok()
            && MigrationGuard::evaluate(&self.context, &candidate.security()).is_ok()
    }

    fn metered_weight(&self) -> u32 {
        match self.policy.metered_policy() {
            crate::policy::MeteredPolicy::PreferUnmetered => self.profile.metered,
            crate::policy::MeteredPolicy::Allow | crate::policy::MeteredPolicy::Deny => 0,
        }
    }

    fn score(&self, candidate: &PathCandidate) -> PathScore {
        self.profile
            .score_candidate(candidate, self.metered_weight())
    }

    fn candidate_mut(&mut self, path: PathId) -> Result<&mut PathCandidate, RouteError> {
        self.candidates
            .get_mut(&path)
            .ok_or(RouteError::UnknownPath(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::PathMetrics;
    use crate::path::{AuthStrength, CryptoProfile, PathKind, PathSecurity};
    use rf_proto::DeviceId;

    fn device(byte: u8) -> DeviceId {
        DeviceId([byte; 16])
    }

    fn context() -> SecurityContext {
        SecurityContext::new(device(1), CryptoProfile::Intl, AuthStrength::Mutual)
    }

    fn candidate(id: u64, kind: PathKind, rtt: u32, bandwidth: u64, cost: u32) -> PathCandidate {
        PathCandidate::new(
            PathId::new(id).unwrap(),
            kind,
            PathSecurity::secure(device(1), CryptoProfile::Intl, AuthStrength::Mutual),
            None,
        )
        .with_metrics(PathMetrics::new(rtt, 2, 0, bandwidth, cost).unwrap())
    }

    fn router(policy: RoutePolicy, config: RouterConfig) -> PathRouter {
        PathRouter::new(
            SessionId::new(10).unwrap(),
            context(),
            policy,
            Workload::Kvm,
            config,
        )
    }

    fn ready(router: &mut PathRouter, path: u64) {
        let id = PathId::new(path).unwrap();
        router.start_probe(id).unwrap();
        router.report_probe(id, true, 0).unwrap();
    }

    #[test]
    fn nat_failure_falls_back_to_relay() {
        let config = RouterConfig {
            min_dwell_ms: 10_000,
            switch_margin: 0,
            failure_cooldown_ms: 5_000,
            max_candidates: 8,
        };
        let mut router = router(RoutePolicy::all_paths(), config);
        let lan = PathId::new(1).unwrap();
        let relay = PathId::new(2).unwrap();
        router
            .add_candidate(candidate(1, PathKind::Lan, 5, 100_000, 1))
            .unwrap();
        router
            .add_candidate(candidate(2, PathKind::Relay, 60, 50_000, 4))
            .unwrap();
        ready(&mut router, 1);
        ready(&mut router, 2);
        let update = router.select(0).unwrap();
        assert_eq!(update.active(), Some(lan));
        assert_eq!(update.status().standby, Some(relay));
        let fallback = router.fail_path(lan, 1_000).unwrap();
        let decision = fallback.decision().unwrap();
        assert_eq!(decision.previous, Some(lan));
        assert_eq!(decision.selected, relay);
        assert_eq!(decision.reason, RouteReason::ActiveFailed);
        assert_eq!(router.active(), Some(relay));
        assert_eq!(
            router.candidate(lan).unwrap().state(),
            CandidateState::Failed
        );
        assert!(router.candidate(relay).unwrap().is_active());
    }

    #[test]
    fn direct_only_policy_never_falls_back_to_relay() {
        let mut router = router(RoutePolicy::direct_only(), RouterConfig::default());
        let lan = PathId::new(1).unwrap();
        router
            .add_candidate(candidate(1, PathKind::Lan, 5, 100_000, 1))
            .unwrap();
        router
            .add_candidate(candidate(2, PathKind::Relay, 10, 100_000, 1))
            .unwrap();
        ready(&mut router, 1);
        ready(&mut router, 2);
        assert_eq!(router.select(0).unwrap().active(), Some(lan));
        let update = router.fail_path(lan, 1_000).unwrap();
        assert!(matches!(update, RouteUpdate::NoViablePath { .. }));
        assert_eq!(router.active(), None);
        assert_eq!(
            router.candidate(PathId::new(2).unwrap()).unwrap().state(),
            CandidateState::Candidate
        );
    }

    #[test]
    fn hysteresis_and_minimum_dwell_suppress_oscillation() {
        let config = RouterConfig {
            min_dwell_ms: 1_000,
            switch_margin: 90,
            failure_cooldown_ms: 5_000,
            max_candidates: 8,
        };
        let mut router = router(RoutePolicy::all_paths(), config);
        let lan = PathId::new(1).unwrap();
        let p2p = PathId::new(2).unwrap();
        router
            .add_candidate(candidate(1, PathKind::Lan, 20, 100_000, 1))
            .unwrap();
        ready(&mut router, 1);
        assert_eq!(router.select(0).unwrap().active(), Some(lan));
        router
            .add_candidate(candidate(2, PathKind::P2p, 10, 100_000, 1))
            .unwrap();
        ready(&mut router, 2);
        assert!(matches!(
            router.select(100).unwrap(),
            RouteUpdate::Unchanged(_)
        ));
        assert!(matches!(
            router.select(1_100).unwrap(),
            RouteUpdate::Unchanged(_)
        ));
        router
            .update_metrics(p2p, PathMetrics::new(0, 0, 0, 200_000, 0).unwrap())
            .unwrap();
        router
            .update_metrics(lan, PathMetrics::new(900, 900, 9_000, 1_000, 900).unwrap())
            .unwrap();
        let switched = router.select(1_200).unwrap();
        assert_eq!(
            switched.decision().unwrap().reason,
            RouteReason::BetterScore
        );
        assert_eq!(router.active(), Some(p2p));
        router
            .update_metrics(lan, PathMetrics::new(0, 0, 0, 200_000, 0).unwrap())
            .unwrap();
        router
            .update_metrics(p2p, PathMetrics::new(900, 900, 9_000, 1_000, 900).unwrap())
            .unwrap();
        assert!(matches!(
            router.select(1_300).unwrap(),
            RouteUpdate::Unchanged(_)
        ));
        let back = router.select(2_300).unwrap();
        assert_eq!(back.decision().unwrap().selected, lan);
    }

    #[test]
    fn expiry_removes_standby_and_probe_timeout_is_observed() {
        let mut router = router(RoutePolicy::all_paths(), RouterConfig::default());
        let primary = PathId::new(1).unwrap();
        let standby = PathId::new(2).unwrap();
        router
            .add_candidate(candidate(1, PathKind::Lan, 5, 100_000, 1))
            .unwrap();
        router
            .add_candidate(
                PathCandidate::new(
                    PathId::new(2).unwrap(),
                    PathKind::P2p,
                    PathSecurity::secure(device(1), CryptoProfile::Intl, AuthStrength::Mutual),
                    Some(100),
                )
                .with_metrics(PathMetrics::new(10, 1, 0, 100_000, 1).unwrap()),
            )
            .unwrap();
        ready(&mut router, 1);
        ready(&mut router, 2);
        assert_eq!(router.select(0).unwrap().status().standby, Some(standby));
        assert!(router.tick(99).is_empty());
        let report = router.tick(100);
        assert_eq!(report.expired, vec![standby]);
        assert_eq!(router.standby(), None);
        assert_eq!(router.active(), Some(primary));
        assert_eq!(
            router.candidate(standby).unwrap().state(),
            CandidateState::Expired
        );
    }

    #[test]
    fn failed_candidates_revive_only_after_cooldown() {
        let config = RouterConfig {
            failure_cooldown_ms: 1_000,
            ..RouterConfig::default()
        };
        let mut router = router(RoutePolicy::all_paths(), config);
        let path = PathId::new(1).unwrap();
        router
            .add_candidate(candidate(1, PathKind::P2p, 10, 100_000, 1))
            .unwrap();
        router.start_probe(path).unwrap();
        router.report_probe(path, false, 200).unwrap();
        assert!(router.tick(1_199).is_empty());
        let report = router.tick(1_200);
        assert_eq!(report.revived, vec![path]);
        assert_eq!(
            router.candidate(path).unwrap().state(),
            CandidateState::Candidate
        );
        assert!(!router.candidate(path).unwrap().probe_passed());
    }

    #[test]
    fn policy_metrics_control_path_eligibility() {
        let policy = RoutePolicy::all_paths().with_max_rtt_ms(50);
        let mut router = router(policy, RouterConfig::default());
        let path = PathId::new(1).unwrap();
        router
            .add_candidate(candidate(1, PathKind::Tcp, 100, 100_000, 1))
            .unwrap();
        ready(&mut router, 1);
        assert!(matches!(
            router.select(0).unwrap(),
            RouteUpdate::NoViablePath { .. }
        ));
        router
            .update_metrics(path, PathMetrics::new(20, 1, 0, 100_000, 1).unwrap())
            .unwrap();
        assert_eq!(router.select(1).unwrap().active(), Some(path));
    }

    #[test]
    fn migration_preserves_identity_profile_and_auth() {
        let mut router = router(RoutePolicy::all_paths(), RouterConfig::default());
        let strong = PathId::new(1).unwrap();
        let weak = PathId::new(2).unwrap();
        let other_profile = PathId::new(3).unwrap();
        router
            .add_candidate(
                PathCandidate::new(
                    strong,
                    PathKind::Lan,
                    PathSecurity::secure(
                        device(1),
                        CryptoProfile::Intl,
                        AuthStrength::MutualWithConsent,
                    ),
                    None,
                )
                .with_metrics(PathMetrics::new(20, 1, 0, 100_000, 1).unwrap()),
            )
            .unwrap();
        ready(&mut router, 1);
        assert_eq!(router.select(0).unwrap().active(), Some(strong));
        router
            .add_candidate(
                PathCandidate::new(
                    weak,
                    PathKind::P2p,
                    PathSecurity::secure(device(1), CryptoProfile::Intl, AuthStrength::DeviceKey),
                    None,
                )
                .with_metrics(PathMetrics::new(1, 0, 0, 200_000, 0).unwrap()),
            )
            .unwrap();
        ready(&mut router, 2);
        assert_eq!(
            router.migration_check(weak),
            Err(RouteError::Migration(MigrationError::AuthWeakened {
                current: AuthStrength::Mutual,
                target: AuthStrength::DeviceKey,
            }))
        );
        assert!(matches!(
            router.select(500).unwrap(),
            RouteUpdate::Unchanged(_)
        ));
        router
            .add_candidate(
                PathCandidate::new(
                    other_profile,
                    PathKind::Tcp,
                    PathSecurity::secure(device(1), CryptoProfile::CnTls13, AuthStrength::Mutual),
                    None,
                )
                .with_metrics(PathMetrics::new(1, 0, 0, 200_000, 0).unwrap()),
            )
            .unwrap();
        ready(&mut router, 3);
        assert!(matches!(
            router.migration_check(other_profile),
            Err(RouteError::Migration(MigrationError::ProfileChanged { .. }))
        ));
        let plaintext = PathCandidate::new(
            PathId::new(4).unwrap(),
            PathKind::P2p,
            PathSecurity::unencrypted(device(1), CryptoProfile::Intl, AuthStrength::Mutual),
            None,
        );
        assert_eq!(
            router.add_candidate(plaintext),
            Err(RouteError::InsecurePath)
        );
        let other_device = PathCandidate::new(
            PathId::new(5).unwrap(),
            PathKind::P2p,
            PathSecurity::secure(device(2), CryptoProfile::Intl, AuthStrength::Mutual),
            None,
        );
        assert_eq!(
            router.add_candidate(other_device),
            Err(RouteError::IdentityMismatch)
        );
        assert_eq!(router.active(), Some(strong));
    }

    #[test]
    fn metered_preference_changes_score_without_policy_violation() {
        let policy = RoutePolicy::all_paths()
            .with_metered_policy(crate::policy::MeteredPolicy::PreferUnmetered);
        let mut router = router(policy, RouterConfig::default());
        let metered = PathId::new(1).unwrap();
        let unmetered = PathId::new(2).unwrap();
        router
            .add_candidate(candidate(1, PathKind::P2p, 10, 100_000, 1).with_metered())
            .unwrap();
        router
            .add_candidate(candidate(2, PathKind::P2p, 10, 100_000, 1))
            .unwrap();
        ready(&mut router, 1);
        ready(&mut router, 2);
        assert!(router.score_for(unmetered) > router.score_for(metered));
    }
}
