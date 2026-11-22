use std::collections::{BTreeMap, BTreeSet};

use rf_proto::CapabilitySet;

use crate::device::{DeviceRecord, DeviceStateError, Revocation, RevocationReason};
use crate::id::{AccountId, AdministratorId, DeviceId};
use crate::identity::{Fingerprint, PublicIdentity};
use crate::policy::{
    AccountPolicy, AdministratorPublicKey, AdministratorVerifier, PolicyRevision, PolicyValidity,
    PolicyVerificationError, SignedPolicyEnvelope,
};
use crate::time::Timestamp;

const MAX_HIGH_SENSITIVITY_REVOCATION_AGE: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountError {
    #[error("account requires at least one trusted administrator")]
    NoAdministrators,
    #[error("administrator {0} is registered more than once")]
    DuplicateAdministrator(AdministratorId),
    #[error("administrator public identity {0} is registered more than once")]
    DuplicateAdministratorIdentity(Fingerprint),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnrollmentError {
    #[error("administrator {0} is not trusted")]
    UnknownAdministrator(AdministratorId),
    #[error("device belongs to account {actual}, expected {expected}")]
    AccountMismatch {
        expected: AccountId,
        actual: AccountId,
    },
    #[error("device {0} already exists")]
    DuplicateDevice(DeviceId),
    #[error("device identity {fingerprint} is already used by device {existing}")]
    DuplicateIdentity {
        fingerprint: Fingerprint,
        existing: DeviceId,
    },
    #[error("cannot enroll a record that is already revoked")]
    RevokedRecord,
    #[error("enrollment timestamp {enrolled_at} is later than {now}")]
    FutureEnrollment {
        enrolled_at: Timestamp,
        now: Timestamp,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RotationError {
    #[error("administrator {0} is not trusted")]
    UnknownAdministrator(AdministratorId),
    #[error("device {0} is unknown")]
    UnknownDevice(DeviceId),
    #[error("device identity {fingerprint} is already used by device {existing}")]
    DuplicateIdentity {
        fingerprint: Fingerprint,
        existing: DeviceId,
    },
    #[error("rotation timestamp {at} is later than {now}")]
    FutureTimestamp { at: Timestamp, now: Timestamp },
    #[error(transparent)]
    Device(#[from] DeviceStateError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RevocationError {
    #[error("administrator {0} is not trusted")]
    UnknownAdministrator(AdministratorId),
    #[error("device {0} is unknown")]
    UnknownDevice(DeviceId),
    #[error("revocation timestamp {at} is later than {now}")]
    FutureTimestamp { at: Timestamp, now: Timestamp },
    #[error(transparent)]
    Device(#[from] DeviceStateError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyApplyError {
    #[error("policy belongs to account {actual}, expected {expected}")]
    AccountMismatch {
        expected: AccountId,
        actual: AccountId,
    },
    #[error(transparent)]
    Verification(#[from] PolicyVerificationError),
    #[error("policy revision {offered} is stale; current revision is {current}")]
    StaleRevision {
        offered: PolicyRevision,
        current: PolicyRevision,
    },
    #[error("policy issue time {offered} is older than accepted issue time {current}")]
    NonMonotonicIssueTime {
        offered: Timestamp,
        current: Timestamp,
    },
    #[error("policy is not valid until {issued_at}; current time is {now}")]
    FuturePolicy {
        issued_at: Timestamp,
        now: Timestamp,
    },
    #[error("policy expired at {expires_at}; current time is {now}")]
    ExpiredPolicy {
        expires_at: Timestamp,
        now: Timestamp,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedPolicy {
    revision: PolicyRevision,
    issued_at: Timestamp,
    expires_at: Timestamp,
    max_capabilities: CapabilitySet,
}

impl AppliedPolicy {
    pub const fn revision(self) -> PolicyRevision {
        self.revision
    }

    pub const fn issued_at(self) -> Timestamp {
        self.issued_at
    }

    pub const fn expires_at(self) -> Timestamp {
        self.expires_at
    }

    pub const fn max_capabilities(self) -> CapabilitySet {
        self.max_capabilities
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authorization {
    device: DeviceId,
    policy_revision: PolicyRevision,
    granted: CapabilitySet,
}

impl Authorization {
    pub const fn device(self) -> DeviceId {
        self.device
    }

    pub const fn policy_revision(self) -> PolicyRevision {
        self.policy_revision
    }

    pub const fn granted(self) -> CapabilitySet {
        self.granted
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthorizationError {
    #[error("no policy has been accepted")]
    NoPolicy,
    #[error("policy is not valid until {issued_at}; current time is {now}")]
    PolicyNotYetValid {
        issued_at: Timestamp,
        now: Timestamp,
    },
    #[error("policy expired at {expires_at}; current time is {now}")]
    PolicyExpired {
        expires_at: Timestamp,
        now: Timestamp,
    },
    #[error("device {0} is unknown")]
    UnknownDevice(DeviceId),
    #[error("device {device} was revoked at {revoked_at}")]
    DeviceRevoked {
        device: DeviceId,
        revoked_at: Timestamp,
    },
    #[error("device is missing capabilities: {missing}")]
    CapabilityNotGranted { missing: CapabilitySet },
    #[error("account policy does not permit capabilities: {missing}")]
    CapabilityNotPermitted { missing: CapabilitySet },
    #[error("offline cache expired at {valid_until}; current time is {now}")]
    OfflineCacheExpired {
        valid_until: Timestamp,
        now: Timestamp,
    },
    #[error("revocation state from {checked_at} is too old at {now}")]
    RevocationStateStale {
        checked_at: Timestamp,
        now: Timestamp,
        max_age: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationSensitivity {
    Standard,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OfflineCacheError {
    #[error("no policy has been accepted")]
    NoPolicy,
    #[error("offline cache lifetime must end after {now}")]
    InvalidWindow { now: Timestamp },
    #[error("offline cache ending at {valid_until} outlives policy expiry {policy_expires_at}")]
    CacheOutlivesPolicy {
        valid_until: Timestamp,
        policy_expires_at: Timestamp,
    },
    #[error("policy is not currently valid")]
    PolicyNotValid,
}

#[derive(Debug, Clone)]
struct AcceptedPolicy {
    policy: AccountPolicy,
    accepted_at: Timestamp,
}

#[derive(Debug, Clone)]
pub struct Account {
    id: AccountId,
    administrators: BTreeMap<AdministratorId, AdministratorPublicKey>,
    devices: BTreeMap<DeviceId, DeviceRecord>,
    policy: Option<AcceptedPolicy>,
}

impl Account {
    pub fn new<I>(id: AccountId, administrators: I) -> Result<Self, AccountError>
    where
        I: IntoIterator<Item = AdministratorPublicKey>,
    {
        let mut admin_map = BTreeMap::new();
        let mut identities = BTreeSet::new();
        for administrator in administrators {
            if admin_map.contains_key(&administrator.id()) {
                return Err(AccountError::DuplicateAdministrator(administrator.id()));
            }
            if !identities.insert(administrator.identity().fingerprint()) {
                return Err(AccountError::DuplicateAdministratorIdentity(
                    administrator.identity().fingerprint(),
                ));
            }
            admin_map.insert(administrator.id(), administrator);
        }
        if admin_map.is_empty() {
            return Err(AccountError::NoAdministrators);
        }
        Ok(Account {
            id,
            administrators: admin_map,
            devices: BTreeMap::new(),
            policy: None,
        })
    }

    pub const fn id(&self) -> AccountId {
        self.id
    }

    pub fn administrators(&self) -> impl Iterator<Item = &AdministratorPublicKey> {
        self.administrators.values()
    }

    pub fn administrator(&self, id: AdministratorId) -> Option<&AdministratorPublicKey> {
        self.administrators.get(&id)
    }

    pub fn devices(&self) -> impl Iterator<Item = &DeviceRecord> {
        self.devices.values()
    }

    pub fn device(&self, id: DeviceId) -> Option<&DeviceRecord> {
        self.devices.get(&id)
    }

    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    pub fn current_policy(&self) -> Option<&AccountPolicy> {
        self.policy.as_ref().map(|accepted| &accepted.policy)
    }

    pub fn accepted_at(&self) -> Option<Timestamp> {
        self.policy.as_ref().map(|accepted| accepted.accepted_at)
    }

    pub fn policy_revision(&self) -> Option<PolicyRevision> {
        self.current_policy().map(AccountPolicy::revision)
    }

    pub fn enroll_device(
        &mut self,
        actor: AdministratorId,
        record: DeviceRecord,
        now: Timestamp,
    ) -> Result<(), EnrollmentError> {
        if !self.administrators.contains_key(&actor) {
            return Err(EnrollmentError::UnknownAdministrator(actor));
        }
        if record.account() != self.id {
            return Err(EnrollmentError::AccountMismatch {
                expected: self.id,
                actual: record.account(),
            });
        }
        if now < record.enrolled_at() {
            return Err(EnrollmentError::FutureEnrollment {
                enrolled_at: record.enrolled_at(),
                now,
            });
        }
        if self.devices.contains_key(&record.id()) {
            return Err(EnrollmentError::DuplicateDevice(record.id()));
        }
        if let Some(existing) = self.device_by_fingerprint(record.fingerprint()) {
            return Err(EnrollmentError::DuplicateIdentity {
                fingerprint: record.fingerprint(),
                existing,
            });
        }
        if record.is_revoked() {
            return Err(EnrollmentError::RevokedRecord);
        }
        self.devices.insert(record.id(), record);
        Ok(())
    }

    pub fn rotate_device_identity(
        &mut self,
        actor: AdministratorId,
        device_id: DeviceId,
        identity: PublicIdentity,
        rotated_at: Timestamp,
        now: Timestamp,
    ) -> Result<(), RotationError> {
        if !self.administrators.contains_key(&actor) {
            return Err(RotationError::UnknownAdministrator(actor));
        }
        if rotated_at > now {
            return Err(RotationError::FutureTimestamp {
                at: rotated_at,
                now,
            });
        }
        if let Some(existing) = self.device_by_fingerprint(identity.fingerprint())
            && existing != device_id
        {
            return Err(RotationError::DuplicateIdentity {
                fingerprint: identity.fingerprint(),
                existing,
            });
        }
        let device = self
            .devices
            .get_mut(&device_id)
            .ok_or(RotationError::UnknownDevice(device_id))?;
        device.apply_rotation(actor, identity, rotated_at)?;
        Ok(())
    }

    pub fn revoke_device(
        &mut self,
        actor: AdministratorId,
        device_id: DeviceId,
        revoked_at: Timestamp,
        reason: Option<RevocationReason>,
        now: Timestamp,
    ) -> Result<(), RevocationError> {
        if !self.administrators.contains_key(&actor) {
            return Err(RevocationError::UnknownAdministrator(actor));
        }
        if revoked_at > now {
            return Err(RevocationError::FutureTimestamp {
                at: revoked_at,
                now,
            });
        }
        let device = self
            .devices
            .get_mut(&device_id)
            .ok_or(RevocationError::UnknownDevice(device_id))?;
        device.apply_revocation(Revocation::new(revoked_at, reason))?;
        Ok(())
    }

    pub fn apply_policy(
        &mut self,
        envelope: &SignedPolicyEnvelope,
        verifier: &dyn AdministratorVerifier,
        now: Timestamp,
    ) -> Result<AppliedPolicy, PolicyApplyError> {
        let policy = envelope.policy();
        if policy.account() != self.id {
            return Err(PolicyApplyError::AccountMismatch {
                expected: self.id,
                actual: policy.account(),
            });
        }
        envelope.verify(&self.administrators, verifier)?;
        if let Some(current) = &self.policy {
            if policy.revision() <= current.policy.revision() {
                return Err(PolicyApplyError::StaleRevision {
                    offered: policy.revision(),
                    current: current.policy.revision(),
                });
            }
            if policy.issued_at() < current.policy.issued_at() {
                return Err(PolicyApplyError::NonMonotonicIssueTime {
                    offered: policy.issued_at(),
                    current: current.policy.issued_at(),
                });
            }
        }
        match policy.validity_at(now) {
            PolicyValidity::NotYetValid => {
                return Err(PolicyApplyError::FuturePolicy {
                    issued_at: policy.issued_at(),
                    now,
                });
            }
            PolicyValidity::Expired => {
                return Err(PolicyApplyError::ExpiredPolicy {
                    expires_at: policy.expires_at(),
                    now,
                });
            }
            PolicyValidity::Valid => {}
        }
        let applied = AppliedPolicy {
            revision: policy.revision(),
            issued_at: policy.issued_at(),
            expires_at: policy.expires_at(),
            max_capabilities: policy.max_capabilities(),
        };
        self.policy = Some(AcceptedPolicy {
            policy: policy.clone(),
            accepted_at: now,
        });
        Ok(applied)
    }

    pub fn authorize(
        &self,
        device_id: DeviceId,
        requested: CapabilitySet,
        now: Timestamp,
    ) -> Result<Authorization, AuthorizationError> {
        let policy = self.current_policy().ok_or(AuthorizationError::NoPolicy)?;
        authorize_against(policy, &self.devices, device_id, requested, now)
    }

    pub fn offline_cache(
        &self,
        now: Timestamp,
        valid_until: Timestamp,
    ) -> Result<OfflinePolicyCache, OfflineCacheError> {
        let policy = self.current_policy().ok_or(OfflineCacheError::NoPolicy)?;
        if policy.validity_at(now) != PolicyValidity::Valid {
            return Err(OfflineCacheError::PolicyNotValid);
        }
        if valid_until <= now {
            return Err(OfflineCacheError::InvalidWindow { now });
        }
        if valid_until > policy.expires_at() {
            return Err(OfflineCacheError::CacheOutlivesPolicy {
                valid_until,
                policy_expires_at: policy.expires_at(),
            });
        }
        Ok(OfflinePolicyCache {
            account: self.id,
            policy: policy.clone(),
            devices: self.devices.clone(),
            valid_until,
            revocation_checked_at: now,
        })
    }

    fn device_by_fingerprint(&self, fingerprint: Fingerprint) -> Option<DeviceId> {
        self.devices
            .values()
            .find(|device| device.fingerprint() == fingerprint)
            .map(DeviceRecord::id)
    }
}

#[derive(Debug, Clone)]
pub struct OfflinePolicyCache {
    account: AccountId,
    policy: AccountPolicy,
    devices: BTreeMap<DeviceId, DeviceRecord>,
    valid_until: Timestamp,
    revocation_checked_at: Timestamp,
}

impl OfflinePolicyCache {
    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub fn policy(&self) -> &AccountPolicy {
        &self.policy
    }

    pub const fn valid_until(&self) -> Timestamp {
        self.valid_until
    }

    pub const fn revocation_checked_at(&self) -> Timestamp {
        self.revocation_checked_at
    }

    pub fn device(&self, id: DeviceId) -> Option<&DeviceRecord> {
        self.devices.get(&id)
    }

    pub fn authorize(
        &self,
        device_id: DeviceId,
        requested: CapabilitySet,
        sensitivity: OperationSensitivity,
        now: Timestamp,
    ) -> Result<Authorization, AuthorizationError> {
        if now > self.valid_until {
            return Err(AuthorizationError::OfflineCacheExpired {
                valid_until: self.valid_until,
                now,
            });
        }
        if sensitivity == OperationSensitivity::High {
            let age = now.duration_since(self.revocation_checked_at);
            if age.is_none_or(|age| age > MAX_HIGH_SENSITIVITY_REVOCATION_AGE) {
                return Err(AuthorizationError::RevocationStateStale {
                    checked_at: self.revocation_checked_at,
                    now,
                    max_age: MAX_HIGH_SENSITIVITY_REVOCATION_AGE,
                });
            }
        }
        authorize_against(&self.policy, &self.devices, device_id, requested, now)
    }
}

fn missing_capabilities(requested: CapabilitySet, granted: CapabilitySet) -> CapabilitySet {
    requested
        .iter()
        .filter(|capability| !granted.contains(*capability))
        .collect()
}

fn authorize_against(
    policy: &AccountPolicy,
    devices: &BTreeMap<DeviceId, DeviceRecord>,
    device_id: DeviceId,
    requested: CapabilitySet,
    now: Timestamp,
) -> Result<Authorization, AuthorizationError> {
    match policy.validity_at(now) {
        PolicyValidity::NotYetValid => {
            return Err(AuthorizationError::PolicyNotYetValid {
                issued_at: policy.issued_at(),
                now,
            });
        }
        PolicyValidity::Expired => {
            return Err(AuthorizationError::PolicyExpired {
                expires_at: policy.expires_at(),
                now,
            });
        }
        PolicyValidity::Valid => {}
    }
    let device = devices
        .get(&device_id)
        .ok_or(AuthorizationError::UnknownDevice(device_id))?;
    if let Some(revocation) = device.revocation() {
        return Err(AuthorizationError::DeviceRevoked {
            device: device_id,
            revoked_at: revocation.revoked_at(),
        });
    }
    if !requested.is_subset_of(device.capabilities()) {
        return Err(AuthorizationError::CapabilityNotGranted {
            missing: missing_capabilities(requested, device.capabilities()),
        });
    }
    if !requested.is_subset_of(policy.max_capabilities()) {
        return Err(AuthorizationError::CapabilityNotPermitted {
            missing: missing_capabilities(requested, policy.max_capabilities()),
        });
    }
    Ok(Authorization {
        device: device_id,
        policy_revision: policy.revision(),
        granted: requested,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{DeviceName, GroupName, Tag};
    use crate::identity::KeyAlgorithm;
    use rf_proto::Capability;

    const ACCOUNT: &str = "00112233445566778899aabbccddeeff";
    const DEVICE: &str = "10212233445566778899aabbccddeeff";
    const DEVICE_TWO: &str = "20212233445566778899aabbccddeeff";
    const ADMIN: &str = "30212233445566778899aabbccddeeff";
    const OTHER_ADMIN: &str = "40212233445566778899aabbccddeeff";

    fn account_id() -> AccountId {
        AccountId::parse(ACCOUNT).unwrap()
    }

    fn admin_id() -> AdministratorId {
        AdministratorId::parse(ADMIN).unwrap()
    }

    fn device_id() -> DeviceId {
        DeviceId::parse(DEVICE).unwrap()
    }

    fn identity(seed: u8) -> PublicIdentity {
        PublicIdentity::new(KeyAlgorithm::Ed25519, vec![seed; 32]).unwrap()
    }

    fn admin_key(seed: u8) -> AdministratorPublicKey {
        AdministratorPublicKey::new(admin_id(), identity(seed))
    }

    fn record(seed: u8) -> DeviceRecord {
        DeviceRecord::new(
            device_id(),
            account_id(),
            identity(seed),
            DeviceName::new("Workstation").unwrap(),
            Timestamp::from_secs(100),
        )
        .with_groups([GroupName::parse("eng").unwrap()])
        .with_tags([Tag::parse("office").unwrap()])
        .with_capabilities([Capability::View, Capability::Input].into_iter().collect())
    }

    fn policy(revision: u64, issued: u64, expires: u64) -> AccountPolicy {
        AccountPolicy::new(
            account_id(),
            PolicyRevision::new(revision).unwrap(),
            Timestamp::from_secs(issued),
            Timestamp::from_secs(expires),
            admin_id(),
            [Capability::View, Capability::Input].into_iter().collect(),
        )
        .unwrap()
    }

    fn envelope(
        revision: u64,
        issued: u64,
        expires: u64,
        signature: &[u8],
    ) -> SignedPolicyEnvelope {
        SignedPolicyEnvelope::new(policy(revision, issued, expires), signature.to_vec()).unwrap()
    }

    struct TokenVerifier;

    impl AdministratorVerifier for TokenVerifier {
        fn verify(
            &self,
            administrator: AdministratorId,
            _public_key: &PublicIdentity,
            _message: &[u8],
            signature: &[u8],
        ) -> bool {
            administrator == admin_id() && signature == b"good"
        }
    }

    fn account() -> Account {
        Account::new(account_id(), [admin_key(1)]).unwrap()
    }

    #[test]
    fn account_requires_unique_known_administrators() {
        assert_eq!(
            Account::new(account_id(), Vec::new()).unwrap_err(),
            AccountError::NoAdministrators
        );
        assert_eq!(
            Account::new(account_id(), [admin_key(1), admin_key(2)]).unwrap_err(),
            AccountError::DuplicateAdministrator(admin_id())
        );
    }

    #[test]
    fn enrollment_rejects_duplicates_and_unknown_admins() {
        let mut account = account();
        account
            .enroll_device(admin_id(), record(1), Timestamp::from_secs(100))
            .unwrap();
        assert_eq!(
            account
                .enroll_device(admin_id(), record(1), Timestamp::from_secs(101))
                .unwrap_err(),
            EnrollmentError::DuplicateDevice(device_id())
        );
        let other_device = DeviceRecord::new(
            DeviceId::parse(DEVICE_TWO).unwrap(),
            account_id(),
            identity(1),
            DeviceName::new("Copy").unwrap(),
            Timestamp::from_secs(100),
        );
        assert!(matches!(
            account
                .enroll_device(admin_id(), other_device, Timestamp::from_secs(101))
                .unwrap_err(),
            EnrollmentError::DuplicateIdentity { .. }
        ));
        assert_eq!(
            account
                .enroll_device(
                    AdministratorId::parse(OTHER_ADMIN).unwrap(),
                    record(3),
                    Timestamp::from_secs(101)
                )
                .unwrap_err(),
            EnrollmentError::UnknownAdministrator(AdministratorId::parse(OTHER_ADMIN).unwrap())
        );
    }

    #[test]
    fn rotation_and_revocation_are_authorized_and_monotonic() {
        let mut account = account();
        account
            .enroll_device(admin_id(), record(1), Timestamp::from_secs(100))
            .unwrap();
        account
            .rotate_device_identity(
                admin_id(),
                device_id(),
                identity(2),
                Timestamp::from_secs(110),
                Timestamp::from_secs(110),
            )
            .unwrap();
        assert_eq!(account.device(device_id()).unwrap().rotations().len(), 1);
        assert!(matches!(
            account
                .rotate_device_identity(
                    admin_id(),
                    device_id(),
                    identity(2),
                    Timestamp::from_secs(111),
                    Timestamp::from_secs(111)
                )
                .unwrap_err(),
            RotationError::Device(DeviceStateError::SameIdentity)
        ));
        account
            .revoke_device(
                admin_id(),
                device_id(),
                Timestamp::from_secs(120),
                Some(RevocationReason::new("lost").unwrap()),
                Timestamp::from_secs(120),
            )
            .unwrap();
        assert!(account.device(device_id()).unwrap().is_revoked());
        assert_eq!(
            account
                .revoke_device(
                    admin_id(),
                    device_id(),
                    Timestamp::from_secs(121),
                    None,
                    Timestamp::from_secs(121)
                )
                .unwrap_err(),
            RevocationError::Device(DeviceStateError::AlreadyRevoked)
        );
    }

    #[test]
    fn policy_application_rejects_bad_signatures_and_rollback() {
        let mut account = account();
        account
            .apply_policy(
                &envelope(7, 100, 200, b"good"),
                &TokenVerifier,
                Timestamp::from_secs(120),
            )
            .unwrap();
        assert_eq!(
            account.policy_revision(),
            Some(PolicyRevision::new(7).unwrap())
        );
        assert_eq!(
            account
                .apply_policy(
                    &envelope(6, 100, 200, b"good"),
                    &TokenVerifier,
                    Timestamp::from_secs(120)
                )
                .unwrap_err(),
            PolicyApplyError::StaleRevision {
                offered: PolicyRevision::new(6).unwrap(),
                current: PolicyRevision::new(7).unwrap()
            }
        );
        assert_eq!(
            account
                .apply_policy(
                    &envelope(8, 100, 200, b"bad"),
                    &TokenVerifier,
                    Timestamp::from_secs(120)
                )
                .unwrap_err(),
            PolicyApplyError::Verification(PolicyVerificationError::BadSignature(admin_id()))
        );
    }

    #[test]
    fn policy_application_rejects_future_expired_and_foreign_policies() {
        let mut account = account();
        assert!(matches!(
            account
                .apply_policy(
                    &envelope(1, 130, 200, b"good"),
                    &TokenVerifier,
                    Timestamp::from_secs(120)
                )
                .unwrap_err(),
            PolicyApplyError::FuturePolicy { .. }
        ));
        assert!(matches!(
            account
                .apply_policy(
                    &envelope(1, 100, 120, b"good"),
                    &TokenVerifier,
                    Timestamp::from_secs(120)
                )
                .unwrap_err(),
            PolicyApplyError::ExpiredPolicy { .. }
        ));
        let foreign = AccountPolicy::new(
            AccountId::parse("ff112233445566778899aabbccddeeff").unwrap(),
            PolicyRevision::FIRST,
            Timestamp::from_secs(100),
            Timestamp::from_secs(200),
            admin_id(),
            CapabilitySet::EMPTY,
        )
        .unwrap();
        assert!(matches!(
            account
                .apply_policy(
                    &SignedPolicyEnvelope::new(foreign, b"good".to_vec()).unwrap(),
                    &TokenVerifier,
                    Timestamp::from_secs(120)
                )
                .unwrap_err(),
            PolicyApplyError::AccountMismatch { .. }
        ));
    }

    #[test]
    fn authorization_applies_device_caps_and_policy_ceiling() {
        let mut account = account();
        account
            .enroll_device(admin_id(), record(1), Timestamp::from_secs(100))
            .unwrap();
        account
            .apply_policy(
                &envelope(1, 100, 200, b"good"),
                &TokenVerifier,
                Timestamp::from_secs(100),
            )
            .unwrap();
        let grant: CapabilitySet = [Capability::View].into_iter().collect();
        assert_eq!(
            account
                .authorize(device_id(), grant, Timestamp::from_secs(110))
                .unwrap()
                .granted(),
            grant
        );
        assert!(matches!(
            account
                .authorize(
                    device_id(),
                    [Capability::View, Capability::FileIn].into_iter().collect(),
                    Timestamp::from_secs(110)
                )
                .unwrap_err(),
            AuthorizationError::CapabilityNotGranted { .. }
        ));
        assert!(matches!(
            account
                .authorize(
                    device_id(),
                    [Capability::Terminal].into_iter().collect(),
                    Timestamp::from_secs(110)
                )
                .unwrap_err(),
            AuthorizationError::CapabilityNotGranted { .. }
        ));
    }

    #[test]
    fn revoked_devices_and_expired_policies_fail_closed() {
        let mut account = account();
        account
            .enroll_device(admin_id(), record(1), Timestamp::from_secs(100))
            .unwrap();
        account
            .apply_policy(
                &envelope(1, 100, 200, b"good"),
                &TokenVerifier,
                Timestamp::from_secs(100),
            )
            .unwrap();
        account
            .revoke_device(
                admin_id(),
                device_id(),
                Timestamp::from_secs(110),
                None,
                Timestamp::from_secs(110),
            )
            .unwrap();
        assert!(matches!(
            account
                .authorize(
                    device_id(),
                    [Capability::View].into_iter().collect(),
                    Timestamp::from_secs(120)
                )
                .unwrap_err(),
            AuthorizationError::DeviceRevoked { .. }
        ));
        assert!(matches!(
            account
                .authorize(
                    device_id(),
                    [Capability::View].into_iter().collect(),
                    Timestamp::from_secs(200)
                )
                .unwrap_err(),
            AuthorizationError::PolicyExpired { .. }
        ));
    }

    #[test]
    fn offline_cache_is_bounded_and_staleness_aware() {
        let mut account = account();
        account
            .enroll_device(admin_id(), record(1), Timestamp::from_secs(100))
            .unwrap();
        account
            .apply_policy(
                &envelope(1, 100, 1000, b"good"),
                &TokenVerifier,
                Timestamp::from_secs(100),
            )
            .unwrap();
        let cache = account
            .offline_cache(Timestamp::from_secs(110), Timestamp::from_secs(500))
            .unwrap();
        let view: CapabilitySet = [Capability::View].into_iter().collect();
        assert!(
            cache
                .authorize(
                    device_id(),
                    view,
                    OperationSensitivity::Standard,
                    Timestamp::from_secs(300)
                )
                .is_ok()
        );
        assert!(matches!(
            cache
                .authorize(
                    device_id(),
                    view,
                    OperationSensitivity::High,
                    Timestamp::from_secs(411)
                )
                .unwrap_err(),
            AuthorizationError::RevocationStateStale { .. }
        ));
        assert!(matches!(
            cache
                .authorize(
                    device_id(),
                    view,
                    OperationSensitivity::Standard,
                    Timestamp::from_secs(501)
                )
                .unwrap_err(),
            AuthorizationError::OfflineCacheExpired { .. }
        ));
        assert!(matches!(
            account.offline_cache(Timestamp::from_secs(110), Timestamp::from_secs(1001)),
            Err(OfflineCacheError::CacheOutlivesPolicy { .. })
        ));
    }
}
