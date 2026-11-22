use std::collections::BTreeMap;
use std::fmt;

use rf_account::{AccountId, DeviceId, Timestamp};
use rf_proto::CapabilitySet;

use crate::text::{decode_hex, encode_hex};

const INVITATION_ID_BYTES: usize = 16;
const MAX_INVITATION_LIFETIME: u64 = 30 * 24 * 60 * 60;
const MAX_INVITATIONS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invitation id must be 32 lowercase hexadecimal characters and non-zero")]
pub struct InvalidInvitationId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InvitationId([u8; INVITATION_ID_BYTES]);

impl InvitationId {
    pub fn parse(text: &str) -> Result<Self, InvalidInvitationId> {
        let bytes = decode_hex(text).ok_or(InvalidInvitationId)?;
        if bytes.len() != INVITATION_ID_BYTES {
            return Err(InvalidInvitationId);
        }
        let mut id = [0u8; INVITATION_ID_BYTES];
        id.copy_from_slice(&bytes);
        if id.iter().all(|byte| *byte == 0) {
            return Err(InvalidInvitationId);
        }
        Ok(InvitationId(id))
    }

    pub const fn from_bytes(bytes: [u8; INVITATION_ID_BYTES]) -> Result<Self, InvalidInvitationId> {
        let mut index = 0;
        let mut zero = true;
        while index < INVITATION_ID_BYTES {
            if bytes[index] != 0 {
                zero = false;
            }
            index += 1;
        }
        if zero {
            Err(InvalidInvitationId)
        } else {
            Ok(InvitationId(bytes))
        }
    }

    pub const fn as_bytes(&self) -> &[u8; INVITATION_ID_BYTES] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        encode_hex(&self.0)
    }
}

impl fmt::Display for InvitationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl std::str::FromStr for InvitationId {
    type Err = InvalidInvitationId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidInvitation {
    #[error("invitation expiry must be later than its issue time")]
    ExpiryNotAfterIssue,
    #[error("invitation lifetime exceeds {MAX_INVITATION_LIFETIME} seconds")]
    LifetimeTooLong,
    #[error("invitation nonce must not be all zero")]
    ZeroNonce,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invitation {
    id: InvitationId,
    account: AccountId,
    target: DeviceId,
    capabilities: CapabilitySet,
    issued_at: Timestamp,
    expires_at: Timestamp,
    nonce: [u8; INVITATION_ID_BYTES],
}

impl Invitation {
    pub fn new(
        id: InvitationId,
        account: AccountId,
        target: DeviceId,
        capabilities: CapabilitySet,
        issued_at: Timestamp,
        expires_at: Timestamp,
        nonce: [u8; INVITATION_ID_BYTES],
    ) -> Result<Self, InvalidInvitation> {
        if expires_at <= issued_at {
            return Err(InvalidInvitation::ExpiryNotAfterIssue);
        }
        let lifetime = expires_at.as_secs() - issued_at.as_secs();
        if lifetime > MAX_INVITATION_LIFETIME {
            return Err(InvalidInvitation::LifetimeTooLong);
        }
        if nonce.iter().all(|byte| *byte == 0) {
            return Err(InvalidInvitation::ZeroNonce);
        }
        Ok(Invitation {
            id,
            account,
            target,
            capabilities,
            issued_at,
            expires_at,
            nonce,
        })
    }

    pub const fn id(&self) -> InvitationId {
        self.id
    }

    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub const fn target(&self) -> DeviceId {
        self.target
    }

    pub const fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }

    pub const fn issued_at(&self) -> Timestamp {
        self.issued_at
    }

    pub const fn expires_at(&self) -> Timestamp {
        self.expires_at
    }

    pub const fn nonce(&self) -> &[u8; INVITATION_ID_BYTES] {
        &self.nonce
    }

    pub fn is_expired(&self, now: Timestamp) -> bool {
        now >= self.expires_at
    }

    pub fn is_valid_at(&self, now: Timestamp) -> bool {
        now >= self.issued_at && now < self.expires_at
    }

    pub const fn is_one_time(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvitationError {
    #[error("invitation {0} is already registered")]
    DuplicateId(InvitationId),
    #[error("invitation nonce is already registered")]
    DuplicateNonce,
    #[error("invitation ledger is full")]
    Full,
    #[error("invitation {0} is unknown")]
    Unknown(InvitationId),
    #[error("invitation {0} is not valid yet")]
    NotYetValid(InvitationId),
    #[error("invitation {0} expired")]
    Expired(InvitationId),
    #[error("invitation {id} was already consumed at {consumed_at}")]
    AlreadyConsumed {
        id: InvitationId,
        consumed_at: Timestamp,
    },
}

#[derive(Debug, Clone)]
struct LedgerEntry {
    invitation: Invitation,
    consumed_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Default)]
pub struct InvitationLedger {
    entries: BTreeMap<InvitationId, LedgerEntry>,
}

impl InvitationLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn register(&mut self, invitation: Invitation) -> Result<(), InvitationError> {
        if self.entries.contains_key(&invitation.id) {
            return Err(InvitationError::DuplicateId(invitation.id));
        }
        if self.entries.len() >= MAX_INVITATIONS {
            return Err(InvitationError::Full);
        }
        if self
            .entries
            .values()
            .any(|entry| entry.invitation.nonce == invitation.nonce)
        {
            return Err(InvitationError::DuplicateNonce);
        }
        self.entries.insert(
            invitation.id,
            LedgerEntry {
                invitation,
                consumed_at: None,
            },
        );
        Ok(())
    }

    pub fn validate(
        &self,
        id: InvitationId,
        now: Timestamp,
    ) -> Result<&Invitation, InvitationError> {
        let entry = self.entries.get(&id).ok_or(InvitationError::Unknown(id))?;
        validate_entry(id, entry, now)?;
        Ok(&entry.invitation)
    }

    pub fn consume(
        &mut self,
        id: InvitationId,
        now: Timestamp,
    ) -> Result<Invitation, InvitationError> {
        let entry = self
            .entries
            .get_mut(&id)
            .ok_or(InvitationError::Unknown(id))?;
        validate_entry(id, entry, now)?;
        entry.consumed_at = Some(now);
        Ok(entry.invitation.clone())
    }

    pub fn is_consumed(&self, id: InvitationId) -> Option<bool> {
        self.entries
            .get(&id)
            .map(|entry| entry.consumed_at.is_some())
    }

    pub fn outstanding(&self) -> impl Iterator<Item = &Invitation> {
        self.entries
            .values()
            .filter(|entry| entry.consumed_at.is_none())
            .map(|entry| &entry.invitation)
    }
}

fn validate_entry(
    id: InvitationId,
    entry: &LedgerEntry,
    now: Timestamp,
) -> Result<(), InvitationError> {
    if let Some(consumed_at) = entry.consumed_at {
        return Err(InvitationError::AlreadyConsumed { id, consumed_at });
    }
    if now < entry.invitation.issued_at {
        return Err(InvitationError::NotYetValid(id));
    }
    if now >= entry.invitation.expires_at {
        return Err(InvitationError::Expired(id));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_account::Timestamp;
    use rf_proto::Capability;

    const ACCOUNT: &str = "00112233445566778899aabbccddeeff";
    const DEVICE: &str = "10212233445566778899aabbccddeeff";
    const INVITATION_A: &str = "a0212233445566778899aabbccddeeff";
    const INVITATION_B: &str = "b0212233445566778899aabbccddeeff";

    fn invitation(id: &str, nonce: u8) -> Invitation {
        Invitation::new(
            InvitationId::parse(id).unwrap(),
            AccountId::parse(ACCOUNT).unwrap(),
            DeviceId::parse(DEVICE).unwrap(),
            [Capability::View, Capability::Terminal]
                .into_iter()
                .collect(),
            Timestamp::from_secs(100),
            Timestamp::from_secs(200),
            [nonce; 16],
        )
        .unwrap()
    }

    #[test]
    fn invitations_expire_and_are_single_use() {
        let mut ledger = InvitationLedger::new();
        let id = InvitationId::parse(INVITATION_A).unwrap();
        ledger.register(invitation(INVITATION_A, 1)).unwrap();
        assert!(ledger.validate(id, Timestamp::from_secs(99)).is_err());
        assert!(ledger.validate(id, Timestamp::from_secs(150)).is_ok());
        assert!(ledger.consume(id, Timestamp::from_secs(150)).is_ok());
        assert_eq!(
            ledger.consume(id, Timestamp::from_secs(151)).unwrap_err(),
            InvitationError::AlreadyConsumed {
                id,
                consumed_at: Timestamp::from_secs(150)
            }
        );
        assert_eq!(ledger.is_consumed(id), Some(true));
    }

    #[test]
    fn expired_invitations_fail_closed() {
        let mut ledger = InvitationLedger::new();
        let id = InvitationId::parse(INVITATION_A).unwrap();
        ledger.register(invitation(INVITATION_A, 1)).unwrap();
        assert_eq!(
            ledger.consume(id, Timestamp::from_secs(200)).unwrap_err(),
            InvitationError::Expired(id)
        );
        assert_eq!(ledger.is_consumed(id), Some(false));
    }

    #[test]
    fn duplicate_ids_and_nonces_are_rejected() {
        let mut ledger = InvitationLedger::new();
        ledger.register(invitation(INVITATION_A, 1)).unwrap();
        assert_eq!(
            ledger.register(invitation(INVITATION_A, 2)).unwrap_err(),
            InvitationError::DuplicateId(InvitationId::parse(INVITATION_A).unwrap())
        );
        assert_eq!(
            ledger.register(invitation(INVITATION_B, 1)).unwrap_err(),
            InvitationError::DuplicateNonce
        );
    }

    #[test]
    fn lifetime_and_nonce_are_validated() {
        let id = InvitationId::parse(INVITATION_A).unwrap();
        assert_eq!(
            Invitation::new(
                id,
                AccountId::parse(ACCOUNT).unwrap(),
                DeviceId::parse(DEVICE).unwrap(),
                CapabilitySet::EMPTY,
                Timestamp::from_secs(100),
                Timestamp::from_secs(100 + MAX_INVITATION_LIFETIME + 1),
                [1; 16],
            )
            .unwrap_err(),
            InvalidInvitation::LifetimeTooLong
        );
        assert_eq!(
            Invitation::new(
                id,
                AccountId::parse(ACCOUNT).unwrap(),
                DeviceId::parse(DEVICE).unwrap(),
                CapabilitySet::EMPTY,
                Timestamp::from_secs(100),
                Timestamp::from_secs(200),
                [0; 16],
            )
            .unwrap_err(),
            InvalidInvitation::ZeroNonce
        );
    }
}
