use std::collections::BTreeMap;
use std::fmt;

const MAX_PROFILES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProfileKind {
    Intl,
    IntlHybrid,
    CnTls13,
    CnTlcp,
    CnHybrid,
}

impl ProfileKind {
    pub const ALL: [ProfileKind; 5] = [
        ProfileKind::Intl,
        ProfileKind::IntlHybrid,
        ProfileKind::CnTls13,
        ProfileKind::CnTlcp,
        ProfileKind::CnHybrid,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            ProfileKind::Intl => "intl",
            ProfileKind::IntlHybrid => "intl-hybrid",
            ProfileKind::CnTls13 => "cn-tls13",
            ProfileKind::CnTlcp => "cn-tlcp",
            ProfileKind::CnHybrid => "cn-hybrid",
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            ProfileKind::Intl => 1,
            ProfileKind::IntlHybrid => 2,
            ProfileKind::CnTls13 => 3,
            ProfileKind::CnTlcp => 4,
            ProfileKind::CnHybrid => 5,
        }
    }
}

impl fmt::Display for ProfileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProfileVersion(u16);

impl ProfileVersion {
    pub const ONE: ProfileVersion = ProfileVersion(1);

    pub const fn new(value: u16) -> Option<Self> {
        if value == 0 {
            None
        } else {
            Some(ProfileVersion(value))
        }
    }

    pub const fn get(self) -> u16 {
        self.0
    }
}

impl fmt::Display for ProfileVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProfileId {
    kind: ProfileKind,
    version: ProfileVersion,
}

impl ProfileId {
    pub const fn new(kind: ProfileKind, version: ProfileVersion) -> Self {
        ProfileId { kind, version }
    }

    pub const fn kind(self) -> ProfileKind {
        self.kind
    }

    pub const fn version(self) -> ProfileVersion {
        self.version
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-v{}", self.kind, self.version)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    Quic,
    Tls13Tcp,
    TlcpTcp,
}

impl Transport {
    pub const ALL: [Transport; 3] = [Transport::Quic, Transport::Tls13Tcp, Transport::TlcpTcp];

    pub const fn name(self) -> &'static str {
        match self {
            Transport::Quic => "quic",
            Transport::Tls13Tcp => "tls13-tcp",
            Transport::TlcpTcp => "tlcp-tcp",
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            Transport::Quic => 1,
            Transport::Tls13Tcp => 2,
            Transport::TlcpTcp => 3,
        }
    }

    const fn bit(self) -> u8 {
        1u8 << (self.code() - 1)
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TransportSet(u8);

impl TransportSet {
    pub const EMPTY: TransportSet = TransportSet(0);
    pub const QUIC: TransportSet = TransportSet(1);
    pub const TLS13_TCP: TransportSet = TransportSet(2);
    pub const TLCP_TCP: TransportSet = TransportSet(4);
    pub const ALL: TransportSet = TransportSet(7);
    pub const TLS_AND_QUIC: TransportSet = TransportSet(3);

    pub const fn from_bits(bits: u8) -> Option<Self> {
        if bits & !TransportSet::ALL.0 == 0 {
            Some(TransportSet(bits))
        } else {
            None
        }
    }

    pub const fn to_bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, transport: Transport) -> bool {
        self.0 & transport.bit() != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn with(self, transport: Transport) -> Self {
        TransportSet(self.0 | transport.bit())
    }

    #[must_use]
    pub const fn union(self, other: TransportSet) -> Self {
        TransportSet(self.0 | other.0)
    }

    #[must_use]
    pub const fn intersection(self, other: TransportSet) -> Self {
        TransportSet(self.0 & other.0)
    }

    pub fn iter(self) -> impl Iterator<Item = Transport> {
        Transport::ALL
            .into_iter()
            .filter(move |transport| self.contains(*transport))
    }
}

impl FromIterator<Transport> for TransportSet {
    fn from_iter<I: IntoIterator<Item = Transport>>(iter: I) -> Self {
        iter.into_iter()
            .fold(TransportSet::EMPTY, TransportSet::with)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileError {
    EmptyRegistry,
    TooManyProfiles { max: usize },
    DuplicateProfile(ProfileId),
    EmptyTransportSupport,
    EmptyComponent,
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProfileError::EmptyRegistry => f.write_str("profile registry is empty"),
            ProfileError::TooManyProfiles { max } => {
                write!(f, "profile registry exceeds {max} entries")
            }
            ProfileError::DuplicateProfile(id) => write!(f, "profile {id} is registered twice"),
            ProfileError::EmptyTransportSupport => {
                f.write_str("profile must support at least one transport")
            }
            ProfileError::EmptyComponent => {
                f.write_str("profile suite component names must not be empty")
            }
        }
    }
}

impl std::error::Error for ProfileError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    id: ProfileId,
    transports: TransportSet,
    hybrid: bool,
    key_exchange: &'static str,
    aead: &'static str,
    hash: &'static str,
    signature: &'static str,
}

impl Profile {
    pub fn new(
        id: ProfileId,
        transports: TransportSet,
        hybrid: bool,
        key_exchange: &'static str,
        aead: &'static str,
        hash: &'static str,
        signature: &'static str,
    ) -> Result<Self, ProfileError> {
        if transports.is_empty() {
            return Err(ProfileError::EmptyTransportSupport);
        }
        if [key_exchange, aead, hash, signature]
            .into_iter()
            .any(str::is_empty)
        {
            return Err(ProfileError::EmptyComponent);
        }
        Ok(Profile {
            id,
            transports,
            hybrid,
            key_exchange,
            aead,
            hash,
            signature,
        })
    }

    pub const INTL: Profile = Profile {
        id: ProfileId::new(ProfileKind::Intl, ProfileVersion::ONE),
        transports: TransportSet::TLS_AND_QUIC,
        hybrid: false,
        key_exchange: "standardized TLS 1.3 key exchange",
        aead: "standardized AEAD",
        hash: "standardized hash",
        signature: "standardized signature",
    };

    pub const INTL_HYBRID: Profile = Profile {
        id: ProfileId::new(ProfileKind::IntlHybrid, ProfileVersion::ONE),
        transports: TransportSet::TLS_AND_QUIC,
        hybrid: true,
        key_exchange: "standardized hybrid key exchange",
        aead: "standardized AEAD",
        hash: "standardized hash",
        signature: "standardized signature",
    };

    pub const CN_TLS13: Profile = Profile {
        id: ProfileId::new(ProfileKind::CnTls13, ProfileVersion::ONE),
        transports: TransportSet::TLS13_TCP,
        hybrid: false,
        key_exchange: "TLS 1.3 SM2 key exchange (RFC 8998)",
        aead: "SM4 AEAD (RFC 8998)",
        hash: "SM3 (RFC 8998)",
        signature: "SM2 (RFC 8998)",
    };

    pub const CN_TLCP: Profile = Profile {
        id: ProfileId::new(ProfileKind::CnTlcp, ProfileVersion::ONE),
        transports: TransportSet::TLCP_TCP,
        hybrid: false,
        key_exchange: "TLCP SM2 key exchange",
        aead: "SM4",
        hash: "SM3",
        signature: "SM2",
    };

    pub const CN_HYBRID: Profile = Profile {
        id: ProfileId::new(ProfileKind::CnHybrid, ProfileVersion::ONE),
        transports: TransportSet::TLCP_TCP,
        hybrid: true,
        key_exchange: "standardized hybrid composition",
        aead: "standardized composition",
        hash: "standardized composition",
        signature: "standardized composition",
    };

    pub const STANDARD: [Profile; 5] = [
        Profile::INTL,
        Profile::INTL_HYBRID,
        Profile::CN_TLS13,
        Profile::CN_TLCP,
        Profile::CN_HYBRID,
    ];

    pub const fn id(self) -> ProfileId {
        self.id
    }

    pub const fn transports(self) -> TransportSet {
        self.transports
    }

    pub const fn supports(self, transport: Transport) -> bool {
        self.transports.contains(transport)
    }

    pub const fn is_hybrid(self) -> bool {
        self.hybrid
    }

    pub const fn key_exchange(self) -> &'static str {
        self.key_exchange
    }

    pub const fn aead(self) -> &'static str {
        self.aead
    }

    pub const fn hash(self) -> &'static str {
        self.hash
    }

    pub const fn signature(self) -> &'static str {
        self.signature
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRegistry {
    profiles: BTreeMap<ProfileId, Profile>,
}

impl ProfileRegistry {
    pub fn standard() -> Self {
        ProfileRegistry {
            profiles: Profile::STANDARD
                .into_iter()
                .map(|profile| (profile.id(), profile))
                .collect(),
        }
    }

    pub fn new<I>(profiles: I) -> Result<Self, ProfileError>
    where
        I: IntoIterator<Item = Profile>,
    {
        let mut map = BTreeMap::new();
        for profile in profiles {
            if map.len() >= MAX_PROFILES {
                return Err(ProfileError::TooManyProfiles { max: MAX_PROFILES });
            }
            if map.insert(profile.id(), profile).is_some() {
                return Err(ProfileError::DuplicateProfile(profile.id()));
            }
        }
        if map.is_empty() {
            return Err(ProfileError::EmptyRegistry);
        }
        Ok(ProfileRegistry { profiles: map })
    }

    pub fn get(&self, id: ProfileId) -> Option<&Profile> {
        self.profiles.get(&id)
    }

    pub fn contains(&self, id: ProfileId) -> bool {
        self.profiles.contains_key(&id)
    }

    pub fn profiles(&self) -> impl Iterator<Item = &Profile> {
        self.profiles.values()
    }

    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_profiles_cover_all_kinds() {
        let registry = ProfileRegistry::standard();
        assert_eq!(registry.len(), ProfileKind::ALL.len());
        for kind in ProfileKind::ALL {
            assert!(registry.contains(ProfileId::new(kind, ProfileVersion::ONE)));
        }
        assert_eq!(
            ProfileId::new(ProfileKind::Intl, ProfileVersion::ONE).to_string(),
            "intl-v1"
        );
    }

    #[test]
    fn tlcp_profiles_are_not_quic_compatible() {
        assert!(!Profile::CN_TLCP.supports(Transport::Quic));
        assert!(!Profile::CN_HYBRID.supports(Transport::Quic));
        assert!(Profile::CN_TLCP.supports(Transport::TlcpTcp));
        assert!(Profile::INTL.supports(Transport::Quic));
        assert!(Profile::CN_TLS13.supports(Transport::Tls13Tcp));
    }

    #[test]
    fn registry_rejects_duplicates_and_unknown_transport_bits() {
        assert_eq!(
            ProfileRegistry::new([Profile::INTL, Profile::INTL]).unwrap_err(),
            ProfileError::DuplicateProfile(Profile::INTL.id())
        );
        assert!(TransportSet::from_bits(8).is_none());
        assert_eq!(
            Profile::new(
                Profile::INTL.id(),
                TransportSet::EMPTY,
                false,
                "kx",
                "aead",
                "hash",
                "sig"
            )
            .unwrap_err(),
            ProfileError::EmptyTransportSupport
        );
    }

    #[test]
    fn versioned_profiles_are_distinct() {
        let second = Profile::new(
            ProfileId::new(ProfileKind::Intl, ProfileVersion::new(2).unwrap()),
            TransportSet::TLS_AND_QUIC,
            false,
            "kx",
            "aead",
            "hash",
            "sig",
        )
        .unwrap();
        let registry = ProfileRegistry::new([Profile::INTL, second]).unwrap();
        assert_eq!(registry.len(), 2);
        assert!(registry.contains(second.id()));
    }
}
