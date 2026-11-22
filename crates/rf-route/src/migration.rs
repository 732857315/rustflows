use rf_proto::DeviceId;
use thiserror::Error;

use crate::path::{AuthStrength, CryptoProfile, PathSecurity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityContext {
    device: DeviceId,
    profile: CryptoProfile,
    auth: AuthStrength,
}

impl SecurityContext {
    pub const fn new(device: DeviceId, profile: CryptoProfile, auth: AuthStrength) -> Self {
        Self {
            device,
            profile,
            auth,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MigrationError {
    #[error("path is not encrypted")]
    Plaintext,
    #[error("path has not completed authenticated handshake")]
    Unauthenticated,
    #[error("device identity would change during migration")]
    IdentityChanged,
    #[error("crypto profile would change from {current:?} to {target:?}")]
    ProfileChanged {
        current: CryptoProfile,
        target: CryptoProfile,
    },
    #[error("authentication strength would weaken from {current:?} to {target:?}")]
    AuthWeakened {
        current: AuthStrength,
        target: AuthStrength,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationDecision {
    pub allowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MigrationGuard;

impl MigrationGuard {
    pub fn evaluate(
        current: &SecurityContext,
        target: &PathSecurity,
    ) -> Result<(), MigrationError> {
        if !target.is_encrypted() {
            return Err(MigrationError::Plaintext);
        }
        if !target.is_authenticated() {
            return Err(MigrationError::Unauthenticated);
        }
        if target.device() != current.device {
            return Err(MigrationError::IdentityChanged);
        }
        if target.profile() != current.profile {
            return Err(MigrationError::ProfileChanged {
                current: current.profile,
                target: target.profile(),
            });
        }
        if target.auth().rank() < current.auth.rank() {
            return Err(MigrationError::AuthWeakened {
                current: current.auth,
                target: target.auth(),
            });
        }
        Ok(())
    }

    pub fn decide(current: &SecurityContext, target: &PathSecurity) -> MigrationDecision {
        MigrationDecision {
            allowed: Self::evaluate(current, target).is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(byte: u8) -> DeviceId {
        DeviceId([byte; 16])
    }

    fn context() -> SecurityContext {
        SecurityContext::new(
            device(1),
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        )
    }

    #[test]
    fn secure_same_identity_and_profile_is_allowed() {
        let target = PathSecurity::secure(
            device(1),
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(MigrationGuard::evaluate(&context(), &target), Ok(()));
        assert!(MigrationGuard::decide(&context(), &target).allowed);
    }

    #[test]
    fn plaintext_identity_profile_and_auth_downgrades_are_rejected() {
        let current = context();
        let plaintext = PathSecurity::unencrypted(
            device(1),
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(
            MigrationGuard::evaluate(&current, &plaintext),
            Err(MigrationError::Plaintext)
        );
        let unauthenticated = PathSecurity::unauthenticated(
            device(1),
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(
            MigrationGuard::evaluate(&current, &unauthenticated),
            Err(MigrationError::Unauthenticated)
        );
        let other_device = PathSecurity::secure(
            device(2),
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(
            MigrationGuard::evaluate(&current, &other_device),
            Err(MigrationError::IdentityChanged)
        );
        let other_profile = PathSecurity::secure(
            device(1),
            CryptoProfile::CnTls13,
            AuthStrength::MutualWithConsent,
        );
        assert!(matches!(
            MigrationGuard::evaluate(&current, &other_profile),
            Err(MigrationError::ProfileChanged { .. })
        ));
        let weaker = PathSecurity::secure(device(1), CryptoProfile::Intl, AuthStrength::Mutual);
        assert!(matches!(
            MigrationGuard::evaluate(&current, &weaker),
            Err(MigrationError::AuthWeakened { .. })
        ));
        assert!(
            MigrationGuard::evaluate(
                &current,
                &PathSecurity::secure(
                    device(1),
                    CryptoProfile::Intl,
                    AuthStrength::MutualWithConsent
                )
            )
            .is_ok()
        );
    }
}
