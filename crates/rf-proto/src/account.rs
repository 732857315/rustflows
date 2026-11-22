use prost::Message;

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PolicyEnvelope {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
    #[prost(uint64, tag = "3")]
    pub issued_at_ms: u64,
    #[prost(uint64, tag = "4")]
    pub expires_at_ms: u64,
    #[prost(bytes = "vec", tag = "5")]
    pub administrator: Vec<u8>,
    #[prost(bytes = "vec", tag = "6")]
    pub payload: Vec<u8>,
    #[prost(bytes = "vec", tag = "7")]
    pub signature: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct DeviceRecord {
    #[prost(bytes = "vec", tag = "1")]
    pub device: Vec<u8>,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(bytes = "vec", tag = "3")]
    pub public_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub fingerprint: Vec<u8>,
    #[prost(bytes = "vec", repeated, tag = "5")]
    pub groups: Vec<Vec<u8>>,
    #[prost(string, repeated, tag = "6")]
    pub tags: Vec<String>,
    #[prost(uint64, tag = "7")]
    pub capabilities: u64,
    #[prost(bool, tag = "8")]
    pub revoked: bool,
    #[prost(uint64, tag = "9")]
    pub revoked_at_revision: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AccountSnapshot {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
    #[prost(message, repeated, tag = "3")]
    pub devices: Vec<DeviceRecord>,
    #[prost(message, optional, tag = "4")]
    pub policy: Option<PolicyEnvelope>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct SyncRequest {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(uint64, tag = "2")]
    pub known_revision: u64,
    #[prost(bytes = "vec", tag = "3")]
    pub device: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct DeviceEnrollment {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(message, optional, tag = "2")]
    pub device: Option<DeviceRecord>,
    #[prost(bytes = "vec", tag = "3")]
    pub registration_nonce: Vec<u8>,
    #[prost(uint64, tag = "4")]
    pub expires_at_ms: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RevocationNotice {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub device: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub revision: u64,
    #[prost(uint64, tag = "4")]
    pub effective_at_ms: u64,
    #[prost(string, tag = "5")]
    pub reason: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AccountInvitation {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub target_device: Vec<u8>,
    #[prost(uint64, tag = "3")]
    pub capabilities: u64,
    #[prost(bytes = "vec", tag = "4")]
    pub nonce: Vec<u8>,
    #[prost(uint64, tag = "5")]
    pub expires_at_ms: u64,
    #[prost(bool, tag = "6")]
    pub single_use: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct AccountMessage {
    #[prost(oneof = "account_message::Body", tags = "1, 2, 3, 4, 5, 6")]
    pub body: Option<account_message::Body>,
}

pub mod account_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Sync(super::SyncRequest),
        #[prost(message, tag = "2")]
        Policy(super::PolicyEnvelope),
        #[prost(message, tag = "3")]
        Snapshot(super::AccountSnapshot),
        #[prost(message, tag = "4")]
        Enroll(super::DeviceEnrollment),
        #[prost(message, tag = "5")]
        Revoke(super::RevocationNotice),
        #[prost(message, tag = "6")]
        Invite(super::AccountInvitation),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountValidationError {
    #[error("invalid account, device, group or administrator identifier")]
    InvalidIdentity,
    #[error("invalid policy revision or validity interval")]
    InvalidRevision,
    #[error("invalid or oversized public key/signature payload")]
    InvalidKeyMaterial,
    #[error("invalid device record")]
    InvalidDevice,
    #[error("invalid account invitation")]
    InvalidInvitation,
}

impl PolicyEnvelope {
    pub fn validate(&self, now_ms: u64) -> Result<(), AccountValidationError> {
        if self.account.len() != crate::identity::AccountId::LEN
            || self.administrator.len() != crate::identity::AdministratorId::LEN
        {
            return Err(AccountValidationError::InvalidIdentity);
        }
        if self.revision == 0
            || self.expires_at_ms <= self.issued_at_ms
            || self.expires_at_ms <= now_ms
        {
            return Err(AccountValidationError::InvalidRevision);
        }
        if self.payload.is_empty()
            || self.payload.len() > 1024 * 1024
            || self.signature.is_empty()
            || self.signature.len() > 4096
        {
            return Err(AccountValidationError::InvalidKeyMaterial);
        }
        Ok(())
    }
}

impl DeviceRecord {
    pub fn validate(&self) -> Result<(), AccountValidationError> {
        if self.device.len() != crate::identity::DeviceId::LEN
            || self.fingerprint.len() != 32
            || self
                .groups
                .iter()
                .any(|g| g.len() != crate::identity::GroupId::LEN)
        {
            return Err(AccountValidationError::InvalidIdentity);
        }
        if self.name.is_empty()
            || self.name.len() > 255
            || self.public_key.is_empty()
            || self.public_key.len() > 4096
            || self.tags.len() > 64
            || self.tags.iter().any(|tag| tag.is_empty() || tag.len() > 64)
            || (self.revoked && self.revoked_at_revision == 0)
        {
            return Err(AccountValidationError::InvalidDevice);
        }
        crate::CapabilitySet::from_wire(self.capabilities)
            .map_err(|_| AccountValidationError::InvalidDevice)?;
        Ok(())
    }
}

impl AccountSnapshot {
    pub fn validate(&self, now_ms: u64) -> Result<(), AccountValidationError> {
        if self.account.len() != crate::identity::AccountId::LEN || self.revision == 0 {
            return Err(AccountValidationError::InvalidIdentity);
        }
        let policy = self
            .policy
            .as_ref()
            .ok_or(AccountValidationError::InvalidRevision)?;
        if policy.account != self.account || policy.revision != self.revision {
            return Err(AccountValidationError::InvalidRevision);
        }
        policy.validate(now_ms)?;
        let mut devices = std::collections::BTreeSet::new();
        for device in &self.devices {
            device.validate()?;
            if !devices.insert(device.device.clone()) {
                return Err(AccountValidationError::InvalidDevice);
            }
        }
        Ok(())
    }
}

impl AccountInvitation {
    pub fn validate(&self, now_ms: u64) -> Result<(), AccountValidationError> {
        if self.account.len() != crate::identity::AccountId::LEN
            || self.target_device.len() != crate::identity::DeviceId::LEN
            || self.nonce.len() != 32
            || self.expires_at_ms <= now_ms
        {
            return Err(AccountValidationError::InvalidInvitation);
        }
        crate::CapabilitySet::from_wire(self.capabilities)
            .map_err(|_| AccountValidationError::InvalidInvitation)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> PolicyEnvelope {
        PolicyEnvelope {
            account: vec![1; 16],
            revision: 1,
            issued_at_ms: 1,
            expires_at_ms: 1000,
            administrator: vec![2; 16],
            payload: vec![1],
            signature: vec![3; 64],
        }
    }

    #[test]
    fn account_messages_roundtrip() {
        let message = AccountMessage {
            body: Some(account_message::Body::Policy(policy())),
        };
        assert_eq!(
            AccountMessage::decode(message.encode_to_vec().as_slice()).unwrap(),
            message
        );
    }

    #[test]
    fn policy_and_device_validation_are_strict() {
        assert_eq!(policy().validate(100), Ok(()));
        assert!(policy().validate(1000).is_err());
        let device = DeviceRecord {
            device: vec![1; 16],
            name: "server".into(),
            public_key: vec![4; 64],
            fingerprint: vec![5; 32],
            groups: vec![vec![6; 16]],
            tags: vec!["production".into()],
            capabilities: 0,
            revoked: false,
            revoked_at_revision: 0,
        };
        assert_eq!(device.validate(), Ok(()));
        let snapshot = AccountSnapshot {
            account: vec![1; 16],
            revision: 1,
            devices: vec![device],
            policy: Some(policy()),
        };
        assert_eq!(snapshot.validate(100), Ok(()));
    }
}
