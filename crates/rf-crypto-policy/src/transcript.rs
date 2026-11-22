use std::fmt;

use crate::policy::CryptoPolicy;
use crate::profile::{ProfileId, Transport};

const MIN_NONCE_BYTES: usize = 8;
const MAX_NONCE_BYTES: usize = 128;
const MAX_OFFERS: usize = 64;
const TRANSCRIPT_DOMAIN: &[u8] = b"rustflows-negotiation-transcript-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptError {
    EmptyNonce,
    NonceTooShort { min: usize },
    NonceTooLong,
    EmptyOffer,
    TooManyOffers { max: usize },
    DuplicateOffer(ProfileId),
    SelectedNotOffered(ProfileId),
    SelectedNotPermitted(ProfileId),
}

impl fmt::Display for TranscriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TranscriptError::EmptyNonce => f.write_str("nonce must not be empty"),
            TranscriptError::NonceTooShort { min } => {
                write!(f, "nonce must contain at least {min} bytes")
            }
            TranscriptError::NonceTooLong => {
                write!(f, "nonce exceeds {MAX_NONCE_BYTES} bytes")
            }
            TranscriptError::EmptyOffer => f.write_str("profile offer must not be empty"),
            TranscriptError::TooManyOffers { max } => {
                write!(f, "profile offer exceeds {max} entries")
            }
            TranscriptError::DuplicateOffer(id) => write!(f, "profile offer repeats {id}"),
            TranscriptError::SelectedNotOffered(id) => {
                write!(f, "selected profile {id} was not offered by both peers")
            }
            TranscriptError::SelectedNotPermitted(id) => {
                write!(f, "selected profile {id} is not permitted by both policies")
            }
        }
    }
}

impl std::error::Error for TranscriptError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nonce(Vec<u8>);

impl Nonce {
    pub fn new(bytes: Vec<u8>) -> Result<Self, TranscriptError> {
        if bytes.is_empty() {
            return Err(TranscriptError::EmptyNonce);
        }
        if bytes.len() > MAX_NONCE_BYTES {
            return Err(TranscriptError::NonceTooLong);
        }
        if bytes.len() < MIN_NONCE_BYTES {
            return Err(TranscriptError::NonceTooShort {
                min: MIN_NONCE_BYTES,
            });
        }
        Ok(Nonce(bytes))
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self, TranscriptError> {
        Self::new(bytes.to_vec())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptParty {
    policy: CryptoPolicy,
    offers: Vec<ProfileId>,
    nonce: Nonce,
}

impl TranscriptParty {
    pub fn new(
        policy: CryptoPolicy,
        offers: Vec<ProfileId>,
        nonce: Nonce,
    ) -> Result<Self, TranscriptError> {
        validate_offers(&offers)?;
        Ok(TranscriptParty {
            policy,
            offers,
            nonce,
        })
    }

    pub fn policy(&self) -> &CryptoPolicy {
        &self.policy
    }

    pub fn offers(&self) -> &[ProfileId] {
        &self.offers
    }

    pub fn nonce(&self) -> &Nonce {
        &self.nonce
    }
}

fn validate_offers(offers: &[ProfileId]) -> Result<(), TranscriptError> {
    if offers.is_empty() {
        return Err(TranscriptError::EmptyOffer);
    }
    if offers.len() > MAX_OFFERS {
        return Err(TranscriptError::TooManyOffers { max: MAX_OFFERS });
    }
    let mut seen = std::collections::BTreeSet::new();
    for profile in offers {
        if !seen.insert(*profile) {
            return Err(TranscriptError::DuplicateOffer(*profile));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBinding {
    client: TranscriptParty,
    server: TranscriptParty,
    selected: ProfileId,
    transport: Transport,
}

impl TranscriptBinding {
    pub fn new(
        client: TranscriptParty,
        server: TranscriptParty,
        selected: ProfileId,
        transport: Transport,
    ) -> Result<Self, TranscriptError> {
        if !client.offers.contains(&selected) || !server.offers.contains(&selected) {
            return Err(TranscriptError::SelectedNotOffered(selected));
        }
        if !client.policy.permits(selected) || !server.policy.permits(selected) {
            return Err(TranscriptError::SelectedNotPermitted(selected));
        }
        Ok(TranscriptBinding {
            client,
            server,
            selected,
            transport,
        })
    }

    pub fn client(&self) -> &TranscriptParty {
        &self.client
    }

    pub fn server(&self) -> &TranscriptParty {
        &self.server
    }

    pub const fn selected(&self) -> ProfileId {
        self.selected
    }

    pub const fn transport(&self) -> Transport {
        self.transport
    }

    pub fn binds(&self, selected: ProfileId, transport: Transport) -> bool {
        self.selected == selected && self.transport == transport
    }

    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut output = Vec::new();
        output.extend_from_slice(TRANSCRIPT_DOMAIN);
        output.push(self.transport.code());
        output.push(self.selected.kind().code());
        output.extend_from_slice(&self.selected.version().get().to_be_bytes());
        encode_party(&mut output, &self.client);
        encode_party(&mut output, &self.server);
        output
    }
}

fn encode_party(output: &mut Vec<u8>, party: &TranscriptParty) {
    output.extend_from_slice(&(party.nonce.as_bytes().len() as u16).to_be_bytes());
    output.extend_from_slice(party.nonce.as_bytes());
    let policy = party.policy.canonical_bytes();
    output.extend_from_slice(&(policy.len() as u32).to_be_bytes());
    output.extend_from_slice(&policy);
    output.extend_from_slice(&(party.offers.len() as u16).to_be_bytes());
    for profile in &party.offers {
        output.push(profile.kind().code());
        output.extend_from_slice(&profile.version().get().to_be_bytes());
    }
}

pub trait TranscriptAuthenticator {
    fn verify(&self, transcript: &[u8], proof: &[u8]) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PolicyMode, ProfileRule};
    use crate::profile::Profile;

    fn nonce(byte: u8) -> Nonce {
        Nonce::new(vec![byte; 16]).unwrap()
    }

    fn party(profile: ProfileId, byte: u8) -> TranscriptParty {
        TranscriptParty::new(
            CryptoPolicy::new([ProfileRule::new(profile, PolicyMode::Allow)]).unwrap(),
            vec![profile],
            nonce(byte),
        )
        .unwrap()
    }

    #[test]
    fn canonical_transcript_is_stable_and_role_bound() {
        let profile = Profile::INTL.id();
        let binding = TranscriptBinding::new(
            party(profile, 1),
            party(profile, 2),
            profile,
            Transport::Quic,
        )
        .unwrap();
        let first = binding.canonical_bytes();
        let second = binding.canonical_bytes();
        assert_eq!(first, second);
        assert!(binding.binds(profile, Transport::Quic));
        assert!(!binding.binds(profile, Transport::Tls13Tcp));

        let swapped = TranscriptBinding::new(
            party(profile, 2),
            party(profile, 1),
            profile,
            Transport::Quic,
        )
        .unwrap();
        assert_ne!(first, swapped.canonical_bytes());
    }

    #[test]
    fn transcript_rejects_duplicate_and_empty_offers() {
        let profile = Profile::INTL.id();
        let policy = CryptoPolicy::allow(profile);
        assert!(matches!(
            TranscriptParty::new(policy.clone(), Vec::new(), nonce(1)),
            Err(TranscriptError::EmptyOffer)
        ));
        assert!(matches!(
            TranscriptParty::new(policy, vec![profile, profile], nonce(1)),
            Err(TranscriptError::DuplicateOffer(_))
        ));
        assert!(matches!(
            Nonce::new(vec![0; 4]),
            Err(TranscriptError::NonceTooShort { .. })
        ));
        assert!(matches!(
            Nonce::new(vec![0; MAX_NONCE_BYTES + 1]),
            Err(TranscriptError::NonceTooLong)
        ));
    }

    #[test]
    fn selected_profile_must_be_offered_and_permitted() {
        let profile = Profile::INTL.id();
        let other = Profile::CN_TLCP.id();
        let client = party(profile, 1);
        let server =
            TranscriptParty::new(CryptoPolicy::allow(other), vec![profile], nonce(2)).unwrap();
        assert_eq!(
            TranscriptBinding::new(client, server, profile, Transport::Quic).unwrap_err(),
            TranscriptError::SelectedNotPermitted(profile)
        );
    }
}
