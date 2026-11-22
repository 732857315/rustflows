use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use rf_proto::CapabilitySet;

use crate::id::{AccountId, AdministratorId};
use crate::identity::PublicIdentity;
use crate::time::Timestamp;

const MAX_SIGNATURE_BYTES: usize = 1024;
const POLICY_DOMAIN: &[u8] = b"rustflows-account-policy-v1";

fn policy_array<const N: usize>(
    bytes: &[u8],
    offset: &mut usize,
) -> Result<[u8; N], InvalidPolicy> {
    let end = offset
        .checked_add(N)
        .ok_or(InvalidPolicy::InvalidEncoding)?;
    let slice = bytes
        .get(*offset..end)
        .ok_or(InvalidPolicy::InvalidEncoding)?;
    *offset = end;
    slice.try_into().map_err(|_| InvalidPolicy::InvalidEncoding)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PolicyRevision(u64);

impl PolicyRevision {
    pub const FIRST: PolicyRevision = PolicyRevision(1);

    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(PolicyRevision(value))
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(value) => Some(PolicyRevision(value)),
            None => None,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || (text.len() > 1 && text.starts_with('0')) {
            return None;
        }
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse::<u64>().ok().and_then(PolicyRevision::new)
    }
}

impl fmt::Display for PolicyRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for PolicyRevision {
    type Err = InvalidPolicyRevision;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        PolicyRevision::parse(text).ok_or(InvalidPolicyRevision)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("policy revision must be a positive canonical decimal integer")]
pub struct InvalidPolicyRevision;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyValidity {
    Valid,
    NotYetValid,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidPolicy {
    #[error("policy expiry must be later than its issue time")]
    ExpiryNotAfterIssue,
    #[error("invalid canonical policy encoding")]
    InvalidEncoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdministratorPublicKey {
    id: AdministratorId,
    identity: PublicIdentity,
}

impl AdministratorPublicKey {
    pub const fn new(id: AdministratorId, identity: PublicIdentity) -> Self {
        AdministratorPublicKey { id, identity }
    }

    pub const fn id(&self) -> AdministratorId {
        self.id
    }

    pub fn identity(&self) -> &PublicIdentity {
        &self.identity
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPolicy {
    account: AccountId,
    revision: PolicyRevision,
    issued_at: Timestamp,
    expires_at: Timestamp,
    issuer: AdministratorId,
    max_capabilities: CapabilitySet,
}

impl AccountPolicy {
    pub fn new(
        account: AccountId,
        revision: PolicyRevision,
        issued_at: Timestamp,
        expires_at: Timestamp,
        issuer: AdministratorId,
        max_capabilities: CapabilitySet,
    ) -> Result<Self, InvalidPolicy> {
        if expires_at <= issued_at {
            return Err(InvalidPolicy::ExpiryNotAfterIssue);
        }
        Ok(AccountPolicy {
            account,
            revision,
            issued_at,
            expires_at,
            issuer,
            max_capabilities,
        })
    }

    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub const fn revision(&self) -> PolicyRevision {
        self.revision
    }

    pub const fn issued_at(&self) -> Timestamp {
        self.issued_at
    }

    pub const fn expires_at(&self) -> Timestamp {
        self.expires_at
    }

    pub const fn issuer(&self) -> AdministratorId {
        self.issuer
    }

    pub const fn max_capabilities(&self) -> CapabilitySet {
        self.max_capabilities
    }

    pub fn validity_at(&self, now: Timestamp) -> PolicyValidity {
        if now < self.issued_at {
            PolicyValidity::NotYetValid
        } else if now >= self.expires_at {
            PolicyValidity::Expired
        } else {
            PolicyValidity::Valid
        }
    }

    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(POLICY_DOMAIN.len() + 8 + 16 + 16 + 8 + 8 + 16 + 8);
        output.extend_from_slice(POLICY_DOMAIN);
        output.extend_from_slice(self.account.as_bytes());
        output.extend_from_slice(&self.revision.get().to_be_bytes());
        output.extend_from_slice(&self.issued_at.as_secs().to_be_bytes());
        output.extend_from_slice(&self.expires_at.as_secs().to_be_bytes());
        output.extend_from_slice(self.issuer.as_bytes());
        output.extend_from_slice(&self.max_capabilities.to_wire().to_be_bytes());
        output
    }

    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, InvalidPolicy> {
        if !bytes.starts_with(POLICY_DOMAIN) {
            return Err(InvalidPolicy::InvalidEncoding);
        }
        let mut offset = POLICY_DOMAIN.len();
        let account = AccountId::from_array(policy_array(bytes, &mut offset)?)
            .map_err(|_| InvalidPolicy::InvalidEncoding)?;
        let revision = PolicyRevision::new(u64::from_be_bytes(policy_array(bytes, &mut offset)?))
            .ok_or(InvalidPolicy::InvalidEncoding)?;
        let issued_at = Timestamp::from_secs(u64::from_be_bytes(policy_array(bytes, &mut offset)?));
        let expires_at =
            Timestamp::from_secs(u64::from_be_bytes(policy_array(bytes, &mut offset)?));
        let issuer = AdministratorId::from_array(policy_array(bytes, &mut offset)?)
            .map_err(|_| InvalidPolicy::InvalidEncoding)?;
        let capabilities = u64::from_be_bytes(policy_array(bytes, &mut offset)?);
        if offset != bytes.len() {
            return Err(InvalidPolicy::InvalidEncoding);
        }
        let max_capabilities =
            CapabilitySet::from_wire(capabilities).map_err(|_| InvalidPolicy::InvalidEncoding)?;
        Self::new(
            account,
            revision,
            issued_at,
            expires_at,
            issuer,
            max_capabilities,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidSignature {
    #[error("signature must contain between 1 and {MAX_SIGNATURE_BYTES} bytes")]
    InvalidLength,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyWireError {
    #[error(transparent)]
    InvalidPolicy(#[from] InvalidPolicy),
    #[error(transparent)]
    InvalidSignature(#[from] InvalidSignature),
    #[error("wire policy metadata does not match its signed payload")]
    MetadataMismatch,
    #[error("policy timestamp cannot be represented as milliseconds")]
    TimestampOverflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedPolicyEnvelope {
    policy: AccountPolicy,
    signature: Vec<u8>,
}

impl SignedPolicyEnvelope {
    pub fn new(policy: AccountPolicy, signature: Vec<u8>) -> Result<Self, InvalidSignature> {
        if signature.is_empty() || signature.len() > MAX_SIGNATURE_BYTES {
            return Err(InvalidSignature::InvalidLength);
        }
        Ok(SignedPolicyEnvelope { policy, signature })
    }

    pub fn policy(&self) -> &AccountPolicy {
        &self.policy
    }

    pub fn signature(&self) -> &[u8] {
        &self.signature
    }

    pub fn signing_bytes(&self) -> Vec<u8> {
        self.policy.canonical_bytes()
    }

    pub fn try_to_wire(&self) -> Result<rf_proto::account::PolicyEnvelope, PolicyWireError> {
        let issued_at_ms = self
            .policy
            .issued_at
            .as_secs()
            .checked_mul(1000)
            .ok_or(PolicyWireError::TimestampOverflow)?;
        let expires_at_ms = self
            .policy
            .expires_at
            .as_secs()
            .checked_mul(1000)
            .ok_or(PolicyWireError::TimestampOverflow)?;
        Ok(rf_proto::account::PolicyEnvelope {
            account: self.policy.account.as_bytes().to_vec(),
            revision: self.policy.revision.get(),
            issued_at_ms,
            expires_at_ms,
            administrator: self.policy.issuer.as_bytes().to_vec(),
            payload: self.policy.canonical_bytes(),
            signature: self.signature.clone(),
        })
    }

    pub fn from_wire(wire: &rf_proto::account::PolicyEnvelope) -> Result<Self, PolicyWireError> {
        let policy = AccountPolicy::from_canonical_bytes(&wire.payload)?;
        let matches_metadata = wire.account.as_slice() == policy.account.as_bytes()
            && wire.administrator.as_slice() == policy.issuer.as_bytes()
            && wire.revision == policy.revision.get()
            && wire.issued_at_ms.is_multiple_of(1000)
            && wire.expires_at_ms.is_multiple_of(1000)
            && wire.issued_at_ms / 1000 == policy.issued_at.as_secs()
            && wire.expires_at_ms / 1000 == policy.expires_at.as_secs();
        if !matches_metadata {
            return Err(PolicyWireError::MetadataMismatch);
        }
        Ok(Self::new(policy, wire.signature.clone())?)
    }

    pub fn verify<'a>(
        &'a self,
        administrators: &'a BTreeMap<AdministratorId, AdministratorPublicKey>,
        verifier: &dyn AdministratorVerifier,
    ) -> Result<VerifiedPolicy<'a>, PolicyVerificationError> {
        let issuer = self.policy.issuer();
        let administrator = administrators
            .get(&issuer)
            .ok_or(PolicyVerificationError::UnknownAdministrator(issuer))?;
        let signing_bytes = self.policy.canonical_bytes();
        if !verifier.verify(
            issuer,
            administrator.identity(),
            &signing_bytes,
            &self.signature,
        ) {
            return Err(PolicyVerificationError::BadSignature(issuer));
        }
        Ok(VerifiedPolicy {
            policy: &self.policy,
            administrator,
        })
    }
}

pub trait AdministratorVerifier {
    fn verify(
        &self,
        administrator: AdministratorId,
        public_key: &PublicIdentity,
        message: &[u8],
        signature: &[u8],
    ) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyVerificationError {
    #[error("policy issuer {0} is not a trusted administrator")]
    UnknownAdministrator(AdministratorId),
    #[error("policy signature by {0} is invalid")]
    BadSignature(AdministratorId),
}

#[derive(Debug, Clone, Copy)]
pub struct VerifiedPolicy<'a> {
    policy: &'a AccountPolicy,
    administrator: &'a AdministratorPublicKey,
}

impl<'a> VerifiedPolicy<'a> {
    pub const fn policy(&self) -> &'a AccountPolicy {
        self.policy
    }

    pub const fn administrator(&self) -> &'a AdministratorPublicKey {
        self.administrator
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "00112233445566778899aabbccddeeff";
    const ADMIN: &str = "30212233445566778899aabbccddeeff";
    const OTHER_ADMIN: &str = "40212233445566778899aabbccddeeff";

    fn identity(seed: u8) -> PublicIdentity {
        PublicIdentity::new(crate::identity::KeyAlgorithm::Ed25519, vec![seed; 32]).unwrap()
    }

    fn policy() -> AccountPolicy {
        AccountPolicy::new(
            AccountId::parse(ACCOUNT).unwrap(),
            PolicyRevision::new(7).unwrap(),
            Timestamp::from_secs(100),
            Timestamp::from_secs(200),
            AdministratorId::parse(ADMIN).unwrap(),
            [rf_proto::Capability::View].into_iter().collect(),
        )
        .unwrap()
    }

    struct ExactVerifier {
        issuer: AdministratorId,
        signature: Vec<u8>,
    }

    impl AdministratorVerifier for ExactVerifier {
        fn verify(
            &self,
            administrator: AdministratorId,
            _public_key: &PublicIdentity,
            message: &[u8],
            signature: &[u8],
        ) -> bool {
            administrator == self.issuer
                && message == policy().canonical_bytes()
                && signature == self.signature
        }
    }

    #[test]
    fn canonical_encoding_is_stable() {
        let first = policy();
        let second = policy();
        assert_eq!(first.canonical_bytes(), second.canonical_bytes());
        assert_eq!(
            first.validity_at(Timestamp::from_secs(99)),
            PolicyValidity::NotYetValid
        );
        assert_eq!(
            first.validity_at(Timestamp::from_secs(150)),
            PolicyValidity::Valid
        );
        assert_eq!(
            first.validity_at(Timestamp::from_secs(200)),
            PolicyValidity::Expired
        );
    }

    #[test]
    fn policy_rejects_invalid_expiry() {
        let result = AccountPolicy::new(
            AccountId::parse(ACCOUNT).unwrap(),
            PolicyRevision::FIRST,
            Timestamp::from_secs(100),
            Timestamp::from_secs(100),
            AdministratorId::parse(ADMIN).unwrap(),
            CapabilitySet::EMPTY,
        );
        assert_eq!(result.unwrap_err(), InvalidPolicy::ExpiryNotAfterIssue);
        assert_eq!(PolicyRevision::new(0), None);
        assert!(PolicyRevision::parse("01").is_none());
    }

    #[test]
    fn verification_distinguishes_unknown_admin_and_bad_signature() {
        let key = AdministratorPublicKey::new(AdministratorId::parse(ADMIN).unwrap(), identity(1));
        let administrators = BTreeMap::from([(key.id(), key)]);
        let envelope = SignedPolicyEnvelope::new(policy(), b"sig".to_vec()).unwrap();
        let verifier = ExactVerifier {
            issuer: AdministratorId::parse(ADMIN).unwrap(),
            signature: b"sig".to_vec(),
        };
        assert!(envelope.verify(&administrators, &verifier).is_ok());

        let bad = SignedPolicyEnvelope::new(policy(), b"other".to_vec()).unwrap();
        assert_eq!(
            bad.verify(&administrators, &verifier).unwrap_err(),
            PolicyVerificationError::BadSignature(AdministratorId::parse(ADMIN).unwrap())
        );

        let unknown = SignedPolicyEnvelope::new(
            AccountPolicy::new(
                AccountId::parse(ACCOUNT).unwrap(),
                PolicyRevision::FIRST,
                Timestamp::from_secs(100),
                Timestamp::from_secs(200),
                AdministratorId::parse(OTHER_ADMIN).unwrap(),
                CapabilitySet::EMPTY,
            )
            .unwrap(),
            b"sig".to_vec(),
        )
        .unwrap();
        assert_eq!(
            unknown.verify(&administrators, &verifier).unwrap_err(),
            PolicyVerificationError::UnknownAdministrator(
                AdministratorId::parse(OTHER_ADMIN).unwrap()
            )
        );
    }

    #[test]
    fn wire_envelope_preserves_exact_signed_bytes_and_metadata() {
        let envelope = SignedPolicyEnvelope::new(policy(), b"signature".to_vec()).unwrap();
        let wire = envelope.try_to_wire().unwrap();
        assert_eq!(wire.payload, envelope.signing_bytes());
        assert_eq!(SignedPolicyEnvelope::from_wire(&wire).unwrap(), envelope);
        let mut changed = wire;
        changed.revision += 1;
        assert_eq!(
            SignedPolicyEnvelope::from_wire(&changed).unwrap_err(),
            PolicyWireError::MetadataMismatch
        );
        assert!(AccountPolicy::from_canonical_bytes(&envelope.signing_bytes()).is_ok());
        assert!(AccountPolicy::from_canonical_bytes(b"bad").is_err());
    }
}
