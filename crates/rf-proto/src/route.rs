use prost::{Enumeration, Message};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum PathKind {
    Unspecified = 0,
    Lan = 1,
    P2p = 2,
    Relay = 3,
    TcpEnvelope = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum AddressPrivacy {
    Unspecified = 0,
    Public = 1,
    Private = 2,
    RelayOnly = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum SessionClass {
    Unspecified = 0,
    Desktop = 1,
    Kvm = 2,
    Terminal = 3,
    Transfer = 4,
    Audio = 5,
    Grid = 6,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PathCandidate {
    #[prost(uint64, tag = "1")]
    pub path_id: u64,
    #[prost(enumeration = "PathKind", tag = "2")]
    pub kind: i32,
    #[prost(string, tag = "3")]
    pub address: String,
    #[prost(string, tag = "4")]
    pub source: String,
    #[prost(string, tag = "5")]
    pub interface: String,
    #[prost(string, tag = "6")]
    pub relay_region: String,
    #[prost(enumeration = "AddressPrivacy", tag = "7")]
    pub privacy: i32,
    #[prost(uint64, tag = "8")]
    pub issued_at_ms: u64,
    #[prost(uint64, tag = "9")]
    pub expires_at_ms: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PathMetrics {
    #[prost(uint64, tag = "1")]
    pub path_id: u64,
    #[prost(uint64, tag = "2")]
    pub observed_at_ms: u64,
    #[prost(uint32, tag = "3")]
    pub rtt_us: u32,
    #[prost(uint32, tag = "4")]
    pub jitter_us: u32,
    #[prost(uint32, tag = "5")]
    pub loss_ppm: u32,
    #[prost(uint64, tag = "6")]
    pub bandwidth_bps: u64,
    #[prost(uint32, tag = "7")]
    pub relay_load_milli: u32,
    #[prost(uint32, tag = "8")]
    pub cost_milli: u32,
    #[prost(uint32, tag = "9")]
    pub energy_milli: u32,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RoutePolicy {
    #[prost(enumeration = "PathKind", repeated, tag = "1")]
    pub allowed_kinds: Vec<i32>,
    #[prost(bool, tag = "2")]
    pub direct_only: bool,
    #[prost(bool, tag = "3")]
    pub relay_only: bool,
    #[prost(string, repeated, tag = "4")]
    pub interfaces: Vec<String>,
    #[prost(string, repeated, tag = "5")]
    pub relay_regions: Vec<String>,
    #[prost(enumeration = "AddressPrivacy", tag = "6")]
    pub privacy: i32,
    #[prost(bool, tag = "7")]
    pub allow_metered: bool,
    #[prost(uint64, tag = "8")]
    pub hysteresis_ms: u64,
    #[prost(uint64, tag = "9")]
    pub minimum_dwell_ms: u64,
    #[prost(uint64, tag = "10")]
    pub failure_cooldown_ms: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PathSelect {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(uint64, tag = "2")]
    pub path_id: u64,
    #[prost(enumeration = "SessionClass", tag = "3")]
    pub session_class: i32,
    #[prost(string, tag = "4")]
    pub reason: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct PathMigration {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub device: Vec<u8>,
    #[prost(string, tag = "3")]
    pub crypto_profile: String,
    #[prost(uint64, tag = "4")]
    pub from_path: u64,
    #[prost(uint64, tag = "5")]
    pub to_path: u64,
    #[prost(uint64, tag = "6")]
    pub migration_id: u64,
    #[prost(bool, tag = "7")]
    pub commit: bool,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct SessionInvite {
    #[prost(bytes = "vec", tag = "1")]
    pub account: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub source_device: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub target_device: Vec<u8>,
    #[prost(uint64, tag = "4")]
    pub session_id: u64,
    #[prost(bytes = "vec", tag = "5")]
    pub nonce: Vec<u8>,
    #[prost(uint64, tag = "6")]
    pub expires_at_ms: u64,
    #[prost(uint64, tag = "7")]
    pub requested_capabilities: u64,
    #[prost(string, tag = "8")]
    pub crypto_profile: String,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RelayTicket {
    #[prost(uint64, tag = "1")]
    pub session_id: u64,
    #[prost(string, tag = "2")]
    pub endpoint: String,
    #[prost(bytes = "vec", tag = "3")]
    pub opaque_ticket: Vec<u8>,
    #[prost(uint64, tag = "4")]
    pub expires_at_ms: u64,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct RendezvousMessage {
    #[prost(oneof = "rendezvous_message::Body", tags = "1, 2, 3, 4, 5, 6")]
    pub body: Option<rendezvous_message::Body>,
}

pub mod rendezvous_message {
    use prost::Oneof;

    #[derive(Clone, PartialEq, Eq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "1")]
        Invite(super::SessionInvite),
        #[prost(message, tag = "2")]
        Candidate(super::PathCandidate),
        #[prost(message, tag = "3")]
        RelayTicket(super::RelayTicket),
        #[prost(message, tag = "4")]
        Metrics(super::PathMetrics),
        #[prost(message, tag = "5")]
        Select(super::PathSelect),
        #[prost(message, tag = "6")]
        Migration(super::PathMigration),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteValidationError {
    #[error("invalid or unknown path kind")]
    InvalidPathKind,
    #[error("candidate address, identity or expiry is invalid")]
    InvalidCandidate,
    #[error("route policy contains contradictory or unknown rules")]
    InvalidPolicy,
    #[error("path metrics are invalid")]
    InvalidMetrics,
    #[error("path migration changes identity/profile or selects the same path")]
    InvalidMigration,
    #[error("session invite has an invalid identity or nonce")]
    InvalidInvite,
}

impl PathCandidate {
    pub fn validate(&self, now_ms: u64) -> Result<(), RouteValidationError> {
        if self.path_id == 0
            || self.address.is_empty()
            || self.address.len() > 2048
            || self.source.len() > 64
            || self.interface.len() > 255
            || self.relay_region.len() > 255
            || self.expires_at_ms <= now_ms
            || self.expires_at_ms < self.issued_at_ms
        {
            return Err(RouteValidationError::InvalidCandidate);
        }
        if PathKind::try_from(self.kind).unwrap_or(PathKind::Unspecified) == PathKind::Unspecified {
            return Err(RouteValidationError::InvalidPathKind);
        }
        AddressPrivacy::try_from(self.privacy)
            .map_err(|_| RouteValidationError::InvalidCandidate)?;
        Ok(())
    }
}

impl RoutePolicy {
    pub fn validate(&self) -> Result<(), RouteValidationError> {
        if self.direct_only && self.relay_only {
            return Err(RouteValidationError::InvalidPolicy);
        }
        for kind in &self.allowed_kinds {
            if PathKind::try_from(*kind).unwrap_or(PathKind::Unspecified) == PathKind::Unspecified {
                return Err(RouteValidationError::InvalidPolicy);
            }
        }
        AddressPrivacy::try_from(self.privacy).map_err(|_| RouteValidationError::InvalidPolicy)?;
        Ok(())
    }
}

impl PathMetrics {
    pub fn validate(&self) -> Result<(), RouteValidationError> {
        if self.path_id == 0
            || self.loss_ppm > 1_000_000
            || self.relay_load_milli > 1000
            || self.cost_milli > 1000
            || self.energy_milli > 1000
        {
            return Err(RouteValidationError::InvalidMetrics);
        }
        Ok(())
    }
}

impl PathMigration {
    pub fn validate(&self) -> Result<(), RouteValidationError> {
        if self.device.len() != crate::identity::DeviceId::LEN
            || self.crypto_profile.is_empty()
            || self.crypto_profile.len() > 128
            || self.from_path == self.to_path
            || self.migration_id == 0
        {
            return Err(RouteValidationError::InvalidMigration);
        }
        Ok(())
    }
}

impl SessionInvite {
    pub fn validate(&self, now_ms: u64) -> Result<(), RouteValidationError> {
        if (!self.account.is_empty() && self.account.len() != crate::identity::AccountId::LEN)
            || self.source_device.len() != crate::identity::DeviceId::LEN
            || self.target_device.len() != crate::identity::DeviceId::LEN
            || self.source_device == self.target_device
            || self.nonce.len() != 32
            || self.expires_at_ms <= now_ms
            || self.crypto_profile.is_empty()
        {
            return Err(RouteValidationError::InvalidInvite);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_message_roundtrip() {
        let message = RendezvousMessage {
            body: Some(rendezvous_message::Body::Candidate(PathCandidate {
                path_id: 1,
                kind: PathKind::P2p as i32,
                address: "192.0.2.1:5000".into(),
                source: "stun".into(),
                interface: "en0".into(),
                relay_region: String::new(),
                privacy: AddressPrivacy::Public as i32,
                issued_at_ms: 10,
                expires_at_ms: 20_000,
            })),
        };
        let decoded = RendezvousMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn route_validation_fails_closed() {
        assert_eq!(
            RoutePolicy {
                direct_only: true,
                relay_only: true,
                privacy: AddressPrivacy::Public as i32,
                ..RoutePolicy::default()
            }
            .validate(),
            Err(RouteValidationError::InvalidPolicy)
        );
        assert!(matches!(
            PathMigration {
                session_id: 1,
                device: vec![1; 16],
                crypto_profile: "intl.v1".into(),
                from_path: 1,
                to_path: 1,
                migration_id: 1,
                commit: true,
            }
            .validate(),
            Err(RouteValidationError::InvalidMigration)
        ));
    }
}
