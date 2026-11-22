use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use rf_proto::CapabilitySet;

use crate::id::{AccountId, AdministratorId, DeviceId};
use crate::identity::{Fingerprint, PublicIdentity, contains_sensitive_marker};
use crate::time::Timestamp;

const MAX_LABEL_LEN: usize = 64;
const MAX_DEVICE_NAME_BYTES: usize = 128;
const MAX_REASON_BYTES: usize = 256;
const MAX_ROTATIONS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKind {
    Group,
    Tag,
}

impl fmt::Display for LabelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LabelKind::Group => f.write_str("group"),
            LabelKind::Tag => f.write_str("tag"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelErrorReason {
    Empty,
    TooLong,
    InvalidCharacter,
    Uppercase,
    Sensitive,
}

impl fmt::Display for LabelErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LabelErrorReason::Empty => f.write_str("must not be empty"),
            LabelErrorReason::TooLong => f.write_str("is too long"),
            LabelErrorReason::InvalidCharacter => f.write_str("contains a disallowed character"),
            LabelErrorReason::Uppercase => f.write_str("must use lowercase ASCII"),
            LabelErrorReason::Sensitive => f.write_str("contains a sensitive credential marker"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind}: {reason}")]
pub struct InvalidLabel {
    kind: LabelKind,
    reason: LabelErrorReason,
}

impl InvalidLabel {
    pub const fn kind(&self) -> LabelKind {
        self.kind
    }

    pub const fn reason(&self) -> LabelErrorReason {
        self.reason
    }
}

fn validate_label(kind: LabelKind, text: &str) -> Result<String, InvalidLabel> {
    if text.is_empty() {
        return Err(InvalidLabel {
            kind,
            reason: LabelErrorReason::Empty,
        });
    }
    if text.len() > MAX_LABEL_LEN {
        return Err(InvalidLabel {
            kind,
            reason: LabelErrorReason::TooLong,
        });
    }
    if contains_sensitive_marker(text.as_bytes()) {
        return Err(InvalidLabel {
            kind,
            reason: LabelErrorReason::Sensitive,
        });
    }
    for (index, byte) in text.bytes().enumerate() {
        let valid = byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || (index > 0 && matches!(byte, b'.' | b'_' | b'-'));
        if byte.is_ascii_uppercase() {
            return Err(InvalidLabel {
                kind,
                reason: LabelErrorReason::Uppercase,
            });
        }
        if !valid {
            return Err(InvalidLabel {
                kind,
                reason: LabelErrorReason::InvalidCharacter,
            });
        }
    }
    Ok(text.to_owned())
}

macro_rules! label_type {
    ($name:ident, $kind:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Result<Self, InvalidLabel> {
                validate_label($kind, text).map($name)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = InvalidLabel;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::parse(text)
            }
        }
    };
}

label_type!(GroupName, LabelKind::Group);
label_type!(Tag, LabelKind::Tag);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidDeviceName {
    #[error("device name must not be empty")]
    Empty,
    #[error("device name must not have leading or trailing whitespace")]
    SurroundingWhitespace,
    #[error("device name exceeds {MAX_DEVICE_NAME_BYTES} bytes")]
    TooLong,
    #[error("device name contains a control character")]
    ControlCharacter,
    #[error("device name contains a sensitive credential marker")]
    Sensitive,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceName(String);

impl DeviceName {
    pub fn new(name: impl Into<String>) -> Result<Self, InvalidDeviceName> {
        let name = name.into();
        if name.is_empty() {
            return Err(InvalidDeviceName::Empty);
        }
        if name.trim() != name {
            return Err(InvalidDeviceName::SurroundingWhitespace);
        }
        if name.len() > MAX_DEVICE_NAME_BYTES {
            return Err(InvalidDeviceName::TooLong);
        }
        if name.chars().any(char::is_control) {
            return Err(InvalidDeviceName::ControlCharacter);
        }
        if contains_sensitive_marker(name.as_bytes()) {
            return Err(InvalidDeviceName::Sensitive);
        }
        Ok(DeviceName(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRevocationReason {
    #[error("revocation reason must not be empty")]
    Empty,
    #[error("revocation reason must not have leading or trailing whitespace")]
    SurroundingWhitespace,
    #[error("revocation reason exceeds {MAX_REASON_BYTES} bytes")]
    TooLong,
    #[error("revocation reason contains a control character")]
    ControlCharacter,
    #[error("revocation reason contains a sensitive credential marker")]
    Sensitive,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RevocationReason(String);

impl RevocationReason {
    pub fn new(reason: impl Into<String>) -> Result<Self, InvalidRevocationReason> {
        let reason = reason.into();
        if reason.is_empty() {
            return Err(InvalidRevocationReason::Empty);
        }
        if reason.trim() != reason {
            return Err(InvalidRevocationReason::SurroundingWhitespace);
        }
        if reason.len() > MAX_REASON_BYTES {
            return Err(InvalidRevocationReason::TooLong);
        }
        if reason.chars().any(char::is_control) {
            return Err(InvalidRevocationReason::ControlCharacter);
        }
        if contains_sensitive_marker(reason.as_bytes()) {
            return Err(InvalidRevocationReason::Sensitive);
        }
        Ok(RevocationReason(reason))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevocationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RevocationReason {
    type Err = InvalidRevocationReason;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::new(text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revocation {
    revoked_at: Timestamp,
    reason: Option<RevocationReason>,
}

impl Revocation {
    pub const fn new(revoked_at: Timestamp, reason: Option<RevocationReason>) -> Self {
        Revocation { revoked_at, reason }
    }

    pub const fn revoked_at(&self) -> Timestamp {
        self.revoked_at
    }

    pub fn reason(&self) -> Option<&RevocationReason> {
        self.reason.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRotation {
    rotated_at: Timestamp,
    administrator: AdministratorId,
    previous: Fingerprint,
    current: Fingerprint,
}

impl KeyRotation {
    pub const fn rotated_at(&self) -> Timestamp {
        self.rotated_at
    }

    pub const fn administrator(&self) -> AdministratorId {
        self.administrator
    }

    pub const fn previous(&self) -> Fingerprint {
        self.previous
    }

    pub const fn current(&self) -> Fingerprint {
        self.current
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceStateError {
    #[error("device is revoked")]
    Revoked,
    #[error("device is already revoked")]
    AlreadyRevoked,
    #[error("new identity matches the current identity")]
    SameIdentity,
    #[error("change timestamp precedes device enrollment")]
    BeforeEnrollment,
    #[error("change timestamp precedes the previous change")]
    NonMonotonicTimestamp,
    #[error("device rotation history is full")]
    RotationHistoryFull,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRecord {
    id: DeviceId,
    account: AccountId,
    identity: PublicIdentity,
    name: DeviceName,
    groups: BTreeSet<GroupName>,
    tags: BTreeSet<Tag>,
    capabilities: CapabilitySet,
    enrolled_at: Timestamp,
    revocation: Option<Revocation>,
    rotations: Vec<KeyRotation>,
}

impl DeviceRecord {
    pub fn new(
        id: DeviceId,
        account: AccountId,
        identity: PublicIdentity,
        name: DeviceName,
        enrolled_at: Timestamp,
    ) -> Self {
        DeviceRecord {
            id,
            account,
            identity,
            name,
            groups: BTreeSet::new(),
            tags: BTreeSet::new(),
            capabilities: CapabilitySet::EMPTY,
            enrolled_at,
            revocation: None,
            rotations: Vec::new(),
        }
    }

    pub fn with_groups<I>(mut self, groups: I) -> Self
    where
        I: IntoIterator<Item = GroupName>,
    {
        self.groups = groups.into_iter().collect();
        self
    }

    pub fn with_tags<I>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = Tag>,
    {
        self.tags = tags.into_iter().collect();
        self
    }

    pub const fn with_capabilities(mut self, capabilities: CapabilitySet) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_revocation(mut self, revocation: Revocation) -> Self {
        self.revocation = Some(revocation);
        self
    }

    pub const fn id(&self) -> DeviceId {
        self.id
    }

    pub const fn account(&self) -> AccountId {
        self.account
    }

    pub fn identity(&self) -> &PublicIdentity {
        &self.identity
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.identity.fingerprint()
    }

    pub fn name(&self) -> &DeviceName {
        &self.name
    }

    pub fn groups(&self) -> &BTreeSet<GroupName> {
        &self.groups
    }

    pub fn tags(&self) -> &BTreeSet<Tag> {
        &self.tags
    }

    pub const fn capabilities(&self) -> CapabilitySet {
        self.capabilities
    }

    pub const fn enrolled_at(&self) -> Timestamp {
        self.enrolled_at
    }

    pub fn revocation(&self) -> Option<&Revocation> {
        self.revocation.as_ref()
    }

    pub fn rotations(&self) -> &[KeyRotation] {
        &self.rotations
    }

    pub fn is_revoked(&self) -> bool {
        self.revocation.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.revocation.is_none()
    }

    pub(crate) fn apply_rotation(
        &mut self,
        administrator: AdministratorId,
        identity: PublicIdentity,
        rotated_at: Timestamp,
    ) -> Result<KeyRotation, DeviceStateError> {
        if self.is_revoked() {
            return Err(DeviceStateError::Revoked);
        }
        if self.rotations.len() >= MAX_ROTATIONS {
            return Err(DeviceStateError::RotationHistoryFull);
        }
        if identity.fingerprint() == self.identity.fingerprint() {
            return Err(DeviceStateError::SameIdentity);
        }
        if rotated_at < self.enrolled_at {
            return Err(DeviceStateError::BeforeEnrollment);
        }
        if let Some(previous) = self.rotations.last()
            && rotated_at < previous.rotated_at
        {
            return Err(DeviceStateError::NonMonotonicTimestamp);
        }
        let rotation = KeyRotation {
            rotated_at,
            administrator,
            previous: self.identity.fingerprint(),
            current: identity.fingerprint(),
        };
        self.identity = identity;
        self.rotations.push(rotation.clone());
        Ok(rotation)
    }

    pub(crate) fn apply_revocation(
        &mut self,
        revocation: Revocation,
    ) -> Result<(), DeviceStateError> {
        if self.is_revoked() {
            return Err(DeviceStateError::AlreadyRevoked);
        }
        if revocation.revoked_at < self.enrolled_at {
            return Err(DeviceStateError::BeforeEnrollment);
        }
        if let Some(previous) = self.rotations.last()
            && revocation.revoked_at < previous.rotated_at
        {
            return Err(DeviceStateError::NonMonotonicTimestamp);
        }
        self.revocation = Some(revocation);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "00112233445566778899aabbccddeeff";
    const DEVICE: &str = "10212233445566778899aabbccddeeff";
    const DEVICE_TWO: &str = "20212233445566778899aabbccddeeff";
    const ADMIN: &str = "30212233445566778899aabbccddeeff";

    fn identity(seed: u8) -> PublicIdentity {
        PublicIdentity::new(crate::identity::KeyAlgorithm::Ed25519, vec![seed; 32]).unwrap()
    }

    fn record() -> DeviceRecord {
        DeviceRecord::new(
            DeviceId::parse(DEVICE).unwrap(),
            AccountId::parse(ACCOUNT).unwrap(),
            identity(1),
            DeviceName::new("Workstation").unwrap(),
            Timestamp::from_secs(100),
        )
        .with_groups([GroupName::parse("eng").unwrap()])
        .with_tags([Tag::parse("office").unwrap()])
        .with_capabilities(
            [rf_proto::Capability::View, rf_proto::Capability::Input]
                .into_iter()
                .collect(),
        )
    }

    #[test]
    fn labels_and_names_are_validated() {
        assert!(GroupName::parse("eng-team").is_ok());
        assert!(GroupName::parse("Eng").is_err());
        assert!(GroupName::parse("two words").is_err());
        assert!(GroupName::parse("").is_err());
        assert!(DeviceName::new(" padded ").is_err());
        assert!(DeviceName::new("ghp_abcdef").is_err());
        assert!(RevocationReason::new("line\nbreak").is_err());
    }

    #[test]
    fn rotation_updates_public_identity_only() {
        let mut device = record();
        let old = device.fingerprint();
        let next = identity(2);
        let rotation = device
            .apply_rotation(
                AdministratorId::parse(ADMIN).unwrap(),
                next.clone(),
                Timestamp::from_secs(110),
            )
            .unwrap();
        assert_eq!(rotation.previous(), old);
        assert_eq!(rotation.current(), next.fingerprint());
        assert_eq!(device.fingerprint(), next.fingerprint());
        assert_eq!(device.rotations().len(), 1);
        assert!(
            device
                .apply_rotation(
                    AdministratorId::parse(ADMIN).unwrap(),
                    next,
                    Timestamp::from_secs(120)
                )
                .is_err()
        );
    }

    #[test]
    fn revocation_is_explicit_and_monotonic() {
        let mut device = record();
        device
            .apply_revocation(Revocation::new(Timestamp::from_secs(105), None))
            .unwrap();
        assert!(device.is_revoked());
        assert_eq!(
            device.apply_revocation(Revocation::new(Timestamp::from_secs(106), None)),
            Err(DeviceStateError::AlreadyRevoked)
        );
        assert!(device.is_revoked());
    }

    #[test]
    fn duplicate_device_records_are_independent_values() {
        let first = record();
        let second = DeviceRecord::new(
            DeviceId::parse(DEVICE_TWO).unwrap(),
            AccountId::parse(ACCOUNT).unwrap(),
            identity(2),
            DeviceName::new("Laptop").unwrap(),
            Timestamp::from_secs(100),
        );
        assert_ne!(first.id(), second.id());
    }
}
