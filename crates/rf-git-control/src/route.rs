use std::fmt;

use rf_account::DeviceId;

use crate::sensitive::contains_sensitive_marker;

const MAX_ROUTE_ID_LEN: usize = 64;
const MAX_REGION_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteIdErrorReason {
    Empty,
    TooLong,
    InvalidCharacter,
    Uppercase,
    Sensitive,
}

impl fmt::Display for RouteIdErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RouteIdErrorReason::Empty => f.write_str("must not be empty"),
            RouteIdErrorReason::TooLong => f.write_str("is too long"),
            RouteIdErrorReason::InvalidCharacter => f.write_str("contains a disallowed character"),
            RouteIdErrorReason::Uppercase => f.write_str("must use lowercase ASCII"),
            RouteIdErrorReason::Sensitive => f.write_str("contains a sensitive credential marker"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRouteId {
    #[error("invalid route id: {0}")]
    Route(RouteIdErrorReason),
    #[error("invalid region id: {0}")]
    Region(RouteIdErrorReason),
}

fn validate_identifier(text: &str, max_len: usize) -> Result<(), RouteIdErrorReason> {
    if text.is_empty() {
        return Err(RouteIdErrorReason::Empty);
    }
    if text.len() > max_len {
        return Err(RouteIdErrorReason::TooLong);
    }
    if contains_sensitive_marker(text) {
        return Err(RouteIdErrorReason::Sensitive);
    }
    if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(RouteIdErrorReason::Uppercase);
    }
    if !text.as_bytes()[0].is_ascii_alphanumeric()
        || !text.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
    {
        return Err(RouteIdErrorReason::InvalidCharacter);
    }
    Ok(())
}

macro_rules! route_identifier {
    ($name:ident, $error:ident, $max:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn parse(text: &str) -> Result<Self, InvalidRouteId> {
                validate_identifier(text, $max).map_err(InvalidRouteId::$error)?;
                Ok($name(text.to_owned()))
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

        impl std::str::FromStr for $name {
            type Err = InvalidRouteId;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::parse(text)
            }
        }
    };
}

route_identifier!(RouteId, Route, MAX_ROUTE_ID_LEN);
route_identifier!(RegionId, Region, MAX_REGION_LEN);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum RouteTransport {
    #[default]
    Auto,
    Quic,
    Tls13Tcp,
    TlcpTcp,
}

impl RouteTransport {
    pub const ALL: [RouteTransport; 4] = [
        RouteTransport::Auto,
        RouteTransport::Quic,
        RouteTransport::Tls13Tcp,
        RouteTransport::TlcpTcp,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            RouteTransport::Auto => "auto",
            RouteTransport::Quic => "quic",
            RouteTransport::Tls13Tcp => "tls13-tcp",
            RouteTransport::TlcpTcp => "tlcp-tcp",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|transport| transport.name() == text)
    }
}

impl fmt::Display for RouteTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PrivacyMode {
    #[default]
    Standard,
    RelayOnly,
    HideLocalAddresses,
}

impl PrivacyMode {
    pub const ALL: [PrivacyMode; 3] = [
        PrivacyMode::Standard,
        PrivacyMode::RelayOnly,
        PrivacyMode::HideLocalAddresses,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            PrivacyMode::Standard => "standard",
            PrivacyMode::RelayOnly => "relay-only",
            PrivacyMode::HideLocalAddresses => "hide-local",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|privacy| privacy.name() == text)
    }
}

impl fmt::Display for PrivacyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRecord {
    id: RouteId,
    device: DeviceId,
    transport: RouteTransport,
    relay_region: Option<RegionId>,
    privacy: PrivacyMode,
    enabled: bool,
}

impl RouteRecord {
    pub const fn new(
        id: RouteId,
        device: DeviceId,
        transport: RouteTransport,
        relay_region: Option<RegionId>,
        privacy: PrivacyMode,
        enabled: bool,
    ) -> Self {
        RouteRecord {
            id,
            device,
            transport,
            relay_region,
            privacy,
            enabled,
        }
    }

    pub fn id(&self) -> &RouteId {
        &self.id
    }

    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub const fn transport(&self) -> RouteTransport {
        self.transport
    }

    pub fn relay_region(&self) -> Option<&RegionId> {
        self.relay_region.as_ref()
    }

    pub const fn privacy(&self) -> PrivacyMode {
        self.privacy
    }

    pub const fn enabled(&self) -> bool {
        self.enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_identifiers_are_bounded_and_safe() {
        assert!(RouteId::parse("home-relay").is_ok());
        assert!(RegionId::parse("cn-east").is_ok());
        assert!(RouteId::parse("Home").is_err());
        assert!(RouteId::parse("-home").is_err());
        assert!(RouteId::parse("ghp_abcdef").is_err());
        assert!(RegionId::parse("region/one").is_err());
    }

    #[test]
    fn transport_and_privacy_names_roundtrip() {
        for transport in RouteTransport::ALL {
            assert_eq!(RouteTransport::parse(transport.name()), Some(transport));
        }
        for privacy in PrivacyMode::ALL {
            assert_eq!(PrivacyMode::parse(privacy.name()), Some(privacy));
        }
        assert_eq!(RouteTransport::parse("ftp"), None);
    }
}
