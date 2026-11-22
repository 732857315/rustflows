use std::fmt;

use crate::policy::{CryptoPolicy, PolicyMode};
use crate::profile::{ProfileId, ProfileRegistry, Transport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MigrationError {
    #[error("profile {0} is not present in the registry")]
    UnknownProfile(ProfileId),
    #[error("source and target profiles are identical")]
    NoChange,
    #[error("target profile {0} is not permitted by policy")]
    TargetNotPermitted(ProfileId),
    #[error("policy requires active profile {0}; migration away is not permitted")]
    RequiredProfileActive(ProfileId),
    #[error("migration from {from} to {to} reduces the policy mode")]
    DowngradeNotPermitted { from: ProfileId, to: ProfileId },
    #[error("profile {profile} does not support transport {transport}")]
    TransportUnsupported {
        profile: ProfileId,
        transport: Transport,
    },
    #[error("cross-transport migration from {from} to {to} requires explicit approval")]
    CrossTransportNotApproved { from: ProfileId, to: ProfileId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationRequest {
    from: ProfileId,
    to: ProfileId,
    transport: Transport,
    allow_downgrade: bool,
    allow_cross_transport: bool,
}

impl MigrationRequest {
    pub const fn new(from: ProfileId, to: ProfileId, transport: Transport) -> Self {
        MigrationRequest {
            from,
            to,
            transport,
            allow_downgrade: false,
            allow_cross_transport: false,
        }
    }

    pub const fn with_downgrade(mut self, allowed: bool) -> Self {
        self.allow_downgrade = allowed;
        self
    }

    pub const fn with_cross_transport(mut self, allowed: bool) -> Self {
        self.allow_cross_transport = allowed;
        self
    }

    pub const fn from(&self) -> ProfileId {
        self.from
    }

    pub const fn to(&self) -> ProfileId {
        self.to
    }

    pub const fn transport(&self) -> Transport {
        self.transport
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationPlan {
    from: ProfileId,
    to: ProfileId,
    transport: Transport,
    policy_mode: PolicyMode,
    downgraded: bool,
    cross_transport: bool,
}

impl MigrationPlan {
    pub const fn from(self) -> ProfileId {
        self.from
    }

    pub const fn to(self) -> ProfileId {
        self.to
    }

    pub const fn transport(self) -> Transport {
        self.transport
    }

    pub const fn policy_mode(self) -> PolicyMode {
        self.policy_mode
    }

    pub const fn is_downgrade(self) -> bool {
        self.downgraded
    }

    pub const fn is_cross_transport(self) -> bool {
        self.cross_transport
    }

    pub const fn requires_controlled_cutover(self) -> bool {
        self.downgraded || self.cross_transport
    }
}

pub fn check_migration(
    registry: &ProfileRegistry,
    policy: &CryptoPolicy,
    request: MigrationRequest,
) -> Result<MigrationPlan, MigrationError> {
    let from = registry
        .get(request.from)
        .ok_or(MigrationError::UnknownProfile(request.from))?;
    let to = registry
        .get(request.to)
        .ok_or(MigrationError::UnknownProfile(request.to))?;
    if request.from == request.to {
        return Err(MigrationError::NoChange);
    }
    let target_mode = policy
        .mode_for(request.to)
        .ok_or(MigrationError::TargetNotPermitted(request.to))?;
    if policy.mode_for(request.from) == Some(PolicyMode::Require) {
        return Err(MigrationError::RequiredProfileActive(request.from));
    }
    if !to.supports(request.transport) {
        return Err(MigrationError::TransportUnsupported {
            profile: request.to,
            transport: request.transport,
        });
    }
    let downgraded = policy
        .mode_for(request.from)
        .is_some_and(|mode| target_mode < mode);
    if downgraded && !request.allow_downgrade {
        return Err(MigrationError::DowngradeNotPermitted {
            from: request.from,
            to: request.to,
        });
    }
    let cross_transport = !from.supports(request.transport);
    if cross_transport && !request.allow_cross_transport {
        return Err(MigrationError::CrossTransportNotApproved {
            from: request.from,
            to: request.to,
        });
    }
    Ok(MigrationPlan {
        from: request.from,
        to: request.to,
        transport: request.transport,
        policy_mode: target_mode,
        downgraded,
        cross_transport,
    })
}

impl fmt::Display for MigrationPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} -> {} over {} ({})",
            self.from, self.to, self.transport, self.policy_mode
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ProfileRule;
    use crate::profile::Profile;

    #[test]
    fn upgrades_within_policy_are_allowed() {
        let intl = Profile::INTL.id();
        let hybrid = Profile::INTL_HYBRID.id();
        let policy =
            CryptoPolicy::new([ProfileRule::prefer(hybrid), ProfileRule::allow(intl)]).unwrap();
        let plan = check_migration(
            &ProfileRegistry::standard(),
            &policy,
            MigrationRequest::new(intl, hybrid, Transport::Quic),
        )
        .unwrap();
        assert_eq!(plan.to(), hybrid);
        assert!(!plan.is_downgrade());
        assert!(!plan.is_cross_transport());
        assert!(!plan.requires_controlled_cutover());
    }

    #[test]
    fn downgrade_requires_explicit_approval() {
        let intl = Profile::INTL.id();
        let hybrid = Profile::INTL_HYBRID.id();
        let policy =
            CryptoPolicy::new([ProfileRule::prefer(hybrid), ProfileRule::allow(intl)]).unwrap();
        let request = MigrationRequest::new(hybrid, intl, Transport::Quic);
        assert_eq!(
            check_migration(&ProfileRegistry::standard(), &policy, request).unwrap_err(),
            MigrationError::DowngradeNotPermitted {
                from: hybrid,
                to: intl
            }
        );
        let plan = check_migration(
            &ProfileRegistry::standard(),
            &policy,
            request.with_downgrade(true),
        )
        .unwrap();
        assert!(plan.is_downgrade());
        assert!(plan.requires_controlled_cutover());
    }

    #[test]
    fn required_and_cross_transport_migrations_are_controlled() {
        let intl = Profile::INTL.id();
        let tlcp = Profile::CN_TLCP.id();
        let required =
            CryptoPolicy::new([ProfileRule::require(intl), ProfileRule::allow(tlcp)]).unwrap();
        assert_eq!(
            check_migration(
                &ProfileRegistry::standard(),
                &required,
                MigrationRequest::new(intl, tlcp, Transport::TlcpTcp)
            )
            .unwrap_err(),
            MigrationError::RequiredProfileActive(intl)
        );

        let policy =
            CryptoPolicy::new([ProfileRule::allow(intl), ProfileRule::allow(tlcp)]).unwrap();
        let request = MigrationRequest::new(intl, tlcp, Transport::TlcpTcp);
        assert_eq!(
            check_migration(&ProfileRegistry::standard(), &policy, request).unwrap_err(),
            MigrationError::CrossTransportNotApproved {
                from: intl,
                to: tlcp
            }
        );
        let plan = check_migration(
            &ProfileRegistry::standard(),
            &policy,
            request.with_cross_transport(true),
        )
        .unwrap();
        assert!(plan.is_cross_transport());
        assert!(plan.requires_controlled_cutover());
    }

    #[test]
    fn unknown_target_and_transport_are_rejected() {
        let intl = Profile::INTL.id();
        let tlcp = Profile::CN_TLCP.id();
        let policy =
            CryptoPolicy::new([ProfileRule::allow(intl), ProfileRule::allow(tlcp)]).unwrap();
        assert_eq!(
            check_migration(
                &ProfileRegistry::standard(),
                &policy,
                MigrationRequest::new(intl, intl, Transport::Quic)
            )
            .unwrap_err(),
            MigrationError::NoChange
        );
        assert_eq!(
            check_migration(
                &ProfileRegistry::standard(),
                &policy,
                MigrationRequest::new(intl, tlcp, Transport::Quic)
            )
            .unwrap_err(),
            MigrationError::TransportUnsupported {
                profile: tlcp,
                transport: Transport::Quic
            }
        );
    }
}
