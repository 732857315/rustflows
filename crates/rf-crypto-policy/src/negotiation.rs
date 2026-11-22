use crate::policy::{CryptoPolicy, PolicyMode};
use crate::profile::{ProfileId, ProfileRegistry, Transport, TransportSet};
use crate::transcript::{
    Nonce, TranscriptAuthenticator, TranscriptBinding, TranscriptError, TranscriptParty,
};
use std::cmp::Reverse;
use std::collections::BTreeSet;

const MAX_OFFERS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NegotiationError {
    #[error("profile offer must not be empty")]
    EmptyOffer,
    #[error("profile offer exceeds {max} entries")]
    TooManyOffers { max: usize },
    #[error("profile offer repeats {0}")]
    DuplicateOffer(ProfileId),
    #[error("endpoint must support at least one transport")]
    EmptyTransports,
    #[error("profile {0} is not present in the registry")]
    UnknownProfile(ProfileId),
    #[error("no common encrypted profile is available")]
    NoCommonEncryptedProfile,
    #[error("required profile {0} is unavailable")]
    RequiredProfileUnavailable(ProfileId),
    #[error("required profile {0} is not offered by its own endpoint")]
    RequiredProfileNotOffered(ProfileId),
    #[error("client requires {client} but server requires {server}")]
    ConflictingRequirements {
        client: ProfileId,
        server: ProfileId,
    },
    #[error("automatic cross-transport fallback from {preferred} to {selected} is not permitted")]
    CrossTransportDowngrade {
        preferred: ProfileId,
        selected: ProfileId,
    },
    #[error(
        "selected {actual} over {actual_transport} does not match negotiated {expected} over {expected_transport}"
    )]
    SelectionMismatch {
        expected: ProfileId,
        actual: ProfileId,
        expected_transport: Transport,
        actual_transport: Transport,
    },
    #[error(transparent)]
    Transcript(#[from] TranscriptError),
    #[error("authenticated transcript verification failed")]
    AuthenticationFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointPolicy {
    policy: CryptoPolicy,
    transports: TransportSet,
    profiles: Vec<ProfileId>,
}

impl EndpointPolicy {
    pub fn new(
        policy: CryptoPolicy,
        transports: TransportSet,
        profiles: Vec<ProfileId>,
    ) -> Result<Self, NegotiationError> {
        if profiles.is_empty() {
            return Err(NegotiationError::EmptyOffer);
        }
        if profiles.len() > MAX_OFFERS {
            return Err(NegotiationError::TooManyOffers { max: MAX_OFFERS });
        }
        let mut seen = BTreeSet::new();
        for profile in &profiles {
            if !seen.insert(*profile) {
                return Err(NegotiationError::DuplicateOffer(*profile));
            }
        }
        if transports.is_empty() {
            return Err(NegotiationError::EmptyTransports);
        }
        Ok(EndpointPolicy {
            policy,
            transports,
            profiles,
        })
    }

    pub fn policy(&self) -> &CryptoPolicy {
        &self.policy
    }

    pub const fn transports(&self) -> TransportSet {
        self.transports
    }

    pub fn profiles(&self) -> &[ProfileId] {
        &self.profiles
    }

    pub fn offers(&self, profile: ProfileId) -> bool {
        self.profiles.contains(&profile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NegotiationOptions {
    allow_cross_transport_fallback: bool,
}

impl NegotiationOptions {
    pub const fn with_cross_transport_fallback(mut self, allowed: bool) -> Self {
        self.allow_cross_transport_fallback = allowed;
        self
    }

    pub const fn allows_cross_transport_fallback(self) -> bool {
        self.allow_cross_transport_fallback
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiationRequest {
    client: EndpointPolicy,
    server: EndpointPolicy,
    client_nonce: Nonce,
    server_nonce: Nonce,
    options: NegotiationOptions,
}

impl NegotiationRequest {
    pub fn new(
        client: EndpointPolicy,
        server: EndpointPolicy,
        client_nonce: Nonce,
        server_nonce: Nonce,
    ) -> Self {
        NegotiationRequest {
            client,
            server,
            client_nonce,
            server_nonce,
            options: NegotiationOptions::default(),
        }
    }

    pub const fn with_options(mut self, options: NegotiationOptions) -> Self {
        self.options = options;
        self
    }

    pub fn client(&self) -> &EndpointPolicy {
        &self.client
    }

    pub fn server(&self) -> &EndpointPolicy {
        &self.server
    }

    pub fn options(&self) -> NegotiationOptions {
        self.options
    }

    pub fn validate_selection(
        &self,
        registry: &ProfileRegistry,
        profile: ProfileId,
        transport: Transport,
    ) -> Result<(), NegotiationError> {
        let negotiated = negotiate(self, registry)?;
        if negotiated.profile != profile || negotiated.transport != transport {
            return Err(NegotiationError::SelectionMismatch {
                expected: negotiated.profile,
                actual: profile,
                expected_transport: negotiated.transport,
                actual_transport: transport,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedSession {
    profile: ProfileId,
    transport: Transport,
    fallback_from: Option<ProfileId>,
    transcript: TranscriptBinding,
}

impl NegotiatedSession {
    pub const fn profile(&self) -> ProfileId {
        self.profile
    }

    pub const fn transport(&self) -> Transport {
        self.transport
    }

    pub const fn fallback_from(&self) -> Option<ProfileId> {
        self.fallback_from
    }

    pub const fn is_fallback(&self) -> bool {
        self.fallback_from.is_some()
    }

    pub fn transcript(&self) -> &TranscriptBinding {
        &self.transcript
    }

    pub fn confirm(
        self,
        authenticator: &dyn TranscriptAuthenticator,
        proof: &[u8],
    ) -> Result<ConfirmedSession, NegotiationError> {
        if authenticator.verify(&self.transcript.canonical_bytes(), proof) {
            Ok(ConfirmedSession {
                profile: self.profile,
                transport: self.transport,
                fallback_from: self.fallback_from,
                transcript: self.transcript,
            })
        } else {
            Err(NegotiationError::AuthenticationFailed)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedSession {
    profile: ProfileId,
    transport: Transport,
    fallback_from: Option<ProfileId>,
    transcript: TranscriptBinding,
}

impl ConfirmedSession {
    pub const fn profile(&self) -> ProfileId {
        self.profile
    }

    pub const fn transport(&self) -> Transport {
        self.transport
    }

    pub const fn fallback_from(&self) -> Option<ProfileId> {
        self.fallback_from
    }

    pub fn transcript(&self) -> &TranscriptBinding {
        &self.transcript
    }
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    id: ProfileId,
    transport: Transport,
    client_mode: PolicyMode,
    client_index: usize,
    server_mode: PolicyMode,
    server_index: usize,
}

fn select_transport(
    profile: &crate::profile::Profile,
    client: TransportSet,
    server: TransportSet,
) -> Option<Transport> {
    let common = client.intersection(server);
    Transport::ALL
        .into_iter()
        .find(|transport| common.contains(*transport) && profile.supports(*transport))
}

pub fn negotiate(
    request: &NegotiationRequest,
    registry: &ProfileRegistry,
) -> Result<NegotiatedSession, NegotiationError> {
    for endpoint in [&request.client, &request.server] {
        for profile in endpoint.profiles() {
            if !registry.contains(*profile) {
                return Err(NegotiationError::UnknownProfile(*profile));
            }
        }
        for rule in endpoint.policy().rules() {
            if !registry.contains(rule.profile()) {
                return Err(NegotiationError::UnknownProfile(rule.profile()));
            }
        }
    }

    let client_required = request.client.policy().required_profile();
    let server_required = request.server.policy().required_profile();
    if let (Some(client), Some(server)) = (client_required, server_required)
        && client != server
    {
        return Err(NegotiationError::ConflictingRequirements { client, server });
    }
    for (required, owner, peer) in [
        (client_required, &request.client, &request.server),
        (server_required, &request.server, &request.client),
    ] {
        let Some(required) = required else {
            continue;
        };
        if !owner.offers(required) {
            return Err(NegotiationError::RequiredProfileNotOffered(required));
        }
        if !peer.offers(required) || !peer.policy().permits(required) {
            return Err(NegotiationError::RequiredProfileUnavailable(required));
        }
        let profile = registry
            .get(required)
            .ok_or(NegotiationError::UnknownProfile(required))?;
        if select_transport(profile, owner.transports(), peer.transports()).is_none() {
            return Err(NegotiationError::RequiredProfileUnavailable(required));
        }
    }

    let offered_by_both: BTreeSet<ProfileId> = request
        .client
        .profiles()
        .iter()
        .copied()
        .filter(|profile| request.server.offers(*profile))
        .collect();

    let mut candidates = Vec::new();
    for id in &offered_by_both {
        let Some((client_mode, client_index)) = request.client.policy().preference(*id) else {
            continue;
        };
        let Some((server_mode, server_index)) = request.server.policy().preference(*id) else {
            continue;
        };
        let profile = registry
            .get(*id)
            .ok_or(NegotiationError::UnknownProfile(*id))?;
        let Some(transport) = select_transport(
            profile,
            request.client.transports(),
            request.server.transports(),
        ) else {
            continue;
        };
        candidates.push(Candidate {
            id: *id,
            transport,
            client_mode,
            client_index,
            server_mode,
            server_index,
        });
    }

    if candidates.is_empty() {
        return Err(NegotiationError::NoCommonEncryptedProfile);
    }

    let selected = candidates
        .iter()
        .min_by_key(|candidate| {
            (
                Reverse(
                    candidate
                        .client_mode
                        .rank()
                        .max(candidate.server_mode.rank()),
                ),
                Reverse(candidate.server_mode.rank()),
                candidate.server_index,
                Reverse(candidate.client_mode.rank()),
                candidate.client_index,
                candidate.id.kind().code(),
                Reverse(candidate.id.version().get()),
            )
        })
        .copied()
        .ok_or(NegotiationError::NoCommonEncryptedProfile)?;

    let client_top = candidates
        .iter()
        .min_by_key(|candidate| {
            (
                Reverse(candidate.client_mode.rank()),
                candidate.client_index,
                Reverse(candidate.server_mode.rank()),
                candidate.server_index,
                candidate.id.kind().code(),
                Reverse(candidate.id.version().get()),
            )
        })
        .copied()
        .ok_or(NegotiationError::NoCommonEncryptedProfile)?;

    let mut fallback_from = None;
    if selected.id != client_top.id && client_top.client_mode == PolicyMode::Prefer {
        fallback_from = Some(client_top.id);
    }

    let preferred = request
        .client
        .policy()
        .rules()
        .iter()
        .filter(|rule| rule.mode() == PolicyMode::Prefer)
        .map(|rule| rule.profile())
        .find(|profile| offered_by_both.contains(profile));
    if let Some(preferred) = preferred
        && selected.id != preferred
    {
        fallback_from.get_or_insert(preferred);
        let preferred_profile = registry
            .get(preferred)
            .ok_or(NegotiationError::UnknownProfile(preferred))?;
        if !preferred_profile.supports(selected.transport)
            && !request.options.allows_cross_transport_fallback()
        {
            return Err(NegotiationError::CrossTransportDowngrade {
                preferred,
                selected: selected.id,
            });
        }
    }

    let client = TranscriptParty::new(
        request.client.policy().clone(),
        request.client.profiles().to_vec(),
        request.client_nonce.clone(),
    )?;
    let server = TranscriptParty::new(
        request.server.policy().clone(),
        request.server.profiles().to_vec(),
        request.server_nonce.clone(),
    )?;
    let transcript = TranscriptBinding::new(client, server, selected.id, selected.transport)?;

    Ok(NegotiatedSession {
        profile: selected.id,
        transport: selected.transport,
        fallback_from,
        transcript,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ProfileRule;
    use crate::profile::{Profile, ProfileVersion};

    fn nonce(byte: u8) -> Nonce {
        Nonce::new(vec![byte; 16]).unwrap()
    }

    fn endpoint(
        policy: CryptoPolicy,
        profiles: &[ProfileId],
        transports: TransportSet,
    ) -> EndpointPolicy {
        EndpointPolicy::new(policy, transports, profiles.to_vec()).unwrap()
    }

    fn request(client: EndpointPolicy, server: EndpointPolicy) -> NegotiationRequest {
        NegotiationRequest::new(client, server, nonce(1), nonce(2))
    }

    fn profiles() -> (ProfileId, ProfileId, ProfileId) {
        (
            Profile::INTL.id(),
            Profile::INTL_HYBRID.id(),
            Profile::CN_TLCP.id(),
        )
    }

    #[test]
    fn selects_preferred_profile_on_common_transport() {
        let (intl, hybrid, _) = profiles();
        let client = endpoint(
            CryptoPolicy::new([ProfileRule::prefer(hybrid), ProfileRule::allow(intl)]).unwrap(),
            &[intl, hybrid],
            TransportSet::TLS_AND_QUIC,
        );
        let server = endpoint(
            CryptoPolicy::new([ProfileRule::allow(intl), ProfileRule::allow(hybrid)]).unwrap(),
            &[intl, hybrid],
            TransportSet::TLS_AND_QUIC,
        );
        let negotiated = negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap();
        assert_eq!(negotiated.profile(), hybrid);
        assert_eq!(negotiated.transport(), Transport::Quic);
        assert_eq!(negotiated.fallback_from(), None);
        assert!(negotiated.transcript().binds(hybrid, Transport::Quic));
    }

    #[test]
    fn same_transport_fallback_is_explicit() {
        let (intl, hybrid, _) = profiles();
        let client = endpoint(
            CryptoPolicy::new([ProfileRule::prefer(hybrid), ProfileRule::allow(intl)]).unwrap(),
            &[intl, hybrid],
            TransportSet::TLS_AND_QUIC,
        );
        let server = endpoint(
            CryptoPolicy::allow(intl),
            &[intl, hybrid],
            TransportSet::TLS_AND_QUIC,
        );
        let negotiated = negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap();
        assert_eq!(negotiated.profile(), intl);
        assert_eq!(negotiated.fallback_from(), Some(hybrid));
    }

    #[test]
    fn cross_transport_fallback_requires_opt_in() {
        let (intl, _, tlcp) = profiles();
        let client = endpoint(
            CryptoPolicy::new([ProfileRule::prefer(intl), ProfileRule::allow(tlcp)]).unwrap(),
            &[intl, tlcp],
            TransportSet::ALL,
        );
        let server = endpoint(
            CryptoPolicy::allow(tlcp),
            &[intl, tlcp],
            TransportSet::TLCP_TCP,
        );
        let request = request(client, server);
        assert_eq!(
            negotiate(&request, &ProfileRegistry::standard()).unwrap_err(),
            NegotiationError::CrossTransportDowngrade {
                preferred: intl,
                selected: tlcp
            }
        );
        let relaxed =
            request.with_options(NegotiationOptions::default().with_cross_transport_fallback(true));
        let negotiated = negotiate(&relaxed, &ProfileRegistry::standard()).unwrap();
        assert_eq!(negotiated.profile(), tlcp);
        assert_eq!(negotiated.transport(), Transport::TlcpTcp);
        assert_eq!(negotiated.fallback_from(), Some(intl));
    }

    #[test]
    fn require_removes_plaintext_and_fallback_paths() {
        let (intl, _, tlcp) = profiles();
        let client = endpoint(
            CryptoPolicy::require(intl),
            &[intl, tlcp],
            TransportSet::ALL,
        );
        let server = endpoint(
            CryptoPolicy::new([ProfileRule::prefer(tlcp), ProfileRule::allow(intl)]).unwrap(),
            &[intl, tlcp],
            TransportSet::ALL,
        );
        let negotiated = negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap();
        assert_eq!(negotiated.profile(), intl);
        assert_eq!(negotiated.fallback_from(), None);

        let client = endpoint(CryptoPolicy::require(tlcp), &[tlcp], TransportSet::TLCP_TCP);
        let server = endpoint(CryptoPolicy::allow(intl), &[intl], TransportSet::ALL);
        assert_eq!(
            negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap_err(),
            NegotiationError::RequiredProfileUnavailable(tlcp)
        );
    }

    #[test]
    fn conflicting_requirements_are_rejected() {
        let (intl, _, tlcp) = profiles();
        let client = endpoint(
            CryptoPolicy::require(intl),
            &[intl, tlcp],
            TransportSet::ALL,
        );
        let server = endpoint(
            CryptoPolicy::require(tlcp),
            &[intl, tlcp],
            TransportSet::ALL,
        );
        assert_eq!(
            negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap_err(),
            NegotiationError::ConflictingRequirements {
                client: intl,
                server: tlcp
            }
        );
    }

    #[test]
    fn unknown_and_incompatible_profiles_fail_closed() {
        let (intl, _, tlcp) = profiles();
        let unknown = ProfileId::new(
            crate::profile::ProfileKind::Intl,
            ProfileVersion::new(9).unwrap(),
        );
        let client = endpoint(CryptoPolicy::allow(unknown), &[unknown], TransportSet::ALL);
        let server = endpoint(CryptoPolicy::allow(unknown), &[unknown], TransportSet::ALL);
        assert_eq!(
            negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap_err(),
            NegotiationError::UnknownProfile(unknown)
        );

        let client = endpoint(CryptoPolicy::allow(tlcp), &[tlcp], TransportSet::QUIC);
        let server = endpoint(CryptoPolicy::allow(tlcp), &[tlcp], TransportSet::QUIC);
        assert_eq!(
            negotiate(&request(client, server), &ProfileRegistry::standard()).unwrap_err(),
            NegotiationError::NoCommonEncryptedProfile
        );

        let client = endpoint(
            CryptoPolicy::allow(intl),
            &[intl],
            TransportSet::TLS_AND_QUIC,
        );
        let server = endpoint(
            CryptoPolicy::allow(intl),
            &[intl],
            TransportSet::TLS_AND_QUIC,
        );
        assert!(negotiate(&request(client, server), &ProfileRegistry::standard()).is_ok());
    }

    #[test]
    fn validation_and_transcript_confirmation_are_bound() {
        let (intl, hybrid, _) = profiles();
        let client = endpoint(
            CryptoPolicy::new([ProfileRule::prefer(hybrid), ProfileRule::allow(intl)]).unwrap(),
            &[intl, hybrid],
            TransportSet::TLS_AND_QUIC,
        );
        let server = endpoint(
            CryptoPolicy::new([ProfileRule::allow(intl), ProfileRule::allow(hybrid)]).unwrap(),
            &[intl, hybrid],
            TransportSet::TLS_AND_QUIC,
        );
        let request = request(client, server);
        request
            .validate_selection(&ProfileRegistry::standard(), hybrid, Transport::Quic)
            .unwrap();
        assert!(matches!(
            request.validate_selection(&ProfileRegistry::standard(), intl, Transport::Quic),
            Err(NegotiationError::SelectionMismatch { .. })
        ));

        struct Proof;
        impl TranscriptAuthenticator for Proof {
            fn verify(&self, transcript: &[u8], proof: &[u8]) -> bool {
                !transcript.is_empty() && proof == b"ok"
            }
        }

        let negotiated = negotiate(&request, &ProfileRegistry::standard()).unwrap();
        assert_eq!(
            negotiated.clone().confirm(&Proof, b"bad").unwrap_err(),
            NegotiationError::AuthenticationFailed
        );
        let confirmed = negotiated.confirm(&Proof, b"ok").unwrap();
        assert_eq!(confirmed.profile(), hybrid);
        assert!(confirmed.transcript().binds(hybrid, Transport::Quic));
    }
}
