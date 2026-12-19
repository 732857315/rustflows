//! 密码套件策略、协商与抗降级抄本确认（封装 `rf-crypto-policy`）。

pub use rf_crypto_policy::{
    ConfirmedSession, CryptoPolicy, NegotiatedSession, Profile, ProfileId, ProfileKind,
    ProfileRegistry, ProfileVersion, TranscriptAuthenticator, TranscriptBinding, Transport,
};

use rf_crypto_policy::{
    EndpointPolicy, NegotiationRequest, Nonce, ProfileRule, TransportSet, negotiate,
};

/// 国际默认套件标识（TLS 1.3 + ECDSA P-256 + SHA-256，兼容 v0.4–v0.8）。
pub const PROFILE_INTL: ProfileId = ProfileId::new(ProfileKind::Intl, ProfileVersion::ONE);
/// 国密套件标识（SM2 / SM3 / SM4）。
pub const PROFILE_CN: ProfileId = ProfileId::new(ProfileKind::CnTls13, ProfileVersion::ONE);
/// 混合套件标识（TLS 1.3 + SM2 / SM3 / SM4）。
pub const PROFILE_HYBRID: ProfileId = ProfileId::new(ProfileKind::CnHybrid, ProfileVersion::ONE);

/// 国际默认套件可读名称。
pub const INTL_PROFILE_NAME: &str = "intl-tls13-v1";
/// 国密套件可读名称。
pub const CN_PROFILE_NAME: &str = "cn-sm2-sm3-sm4-v1";
/// 混合套件可读名称。
pub const HYBRID_PROFILE_NAME: &str = "hybrid-intl-cn-v1";

/// 返回内置三套密码 profile 的可读名称。
pub const fn profile_name(id: ProfileId) -> &'static str {
    match id.kind() {
        ProfileKind::Intl => INTL_PROFILE_NAME,
        ProfileKind::CnTls13 | ProfileKind::CnTlcp => CN_PROFILE_NAME,
        ProfileKind::CnHybrid | ProfileKind::IntlHybrid => HYBRID_PROFILE_NAME,
    }
}

/// 构造 RustFlows 默认密码套件注册表（INTL、CN、HYBRID 三套）。
pub fn default_profile_registry() -> ProfileRegistry {
    let intl = Profile::new(
        PROFILE_INTL,
        TransportSet::TLS_AND_QUIC,
        false,
        "TLS 1.3 ECDHE",
        "TLS 1.3 AEAD",
        "SHA-256",
        "ECDSA P-256",
    );
    let cn = Profile::new(
        PROFILE_CN,
        TransportSet::TLS13_TCP.with(Transport::TlcpTcp),
        false,
        "SM2-ECDH",
        "SM4-128-CTR + HMAC-SM3",
        "SM3",
        "SM2",
    );
    let hybrid = Profile::new(
        PROFILE_HYBRID,
        TransportSet::ALL,
        true,
        "TLS 1.3 ECDHE + SM2-ECDH",
        "TLS 1.3 AEAD + SM4-128-CTR + HMAC-SM3",
        "SHA-256 + SM3",
        "ECDSA P-256 + SM2",
    );

    if let (Ok(intl), Ok(cn), Ok(hybrid)) = (intl, cn, hybrid)
        && let Ok(registry) = ProfileRegistry::new([intl, cn, hybrid])
    {
        return registry;
    }
    ProfileRegistry::standard()
}

/// 国际默认策略：仅要求 `INTL`（保证与 v0.4–v0.8 100% 兼容）。
pub fn intl_default_policy() -> CryptoPolicy {
    CryptoPolicy::require(PROFILE_INTL)
}

/// 纯国密策略：仅要求 `CN`（SM2 / SM3 / SM4）。
pub fn cn_only_policy() -> CryptoPolicy {
    CryptoPolicy::require(PROFILE_CN)
}

/// 混合策略：优先 `HYBRID`，同时允许 `INTL` 与 `CN` 互通。
pub fn hybrid_policy() -> CryptoPolicy {
    CryptoPolicy::new([
        ProfileRule::prefer(PROFILE_HYBRID),
        ProfileRule::allow(PROFILE_INTL),
        ProfileRule::allow(PROFILE_CN),
    ])
    .unwrap_or_else(|_| CryptoPolicy::allow(PROFILE_HYBRID))
}

/// 在给定传输层上协商双方密码套件与抗降级抄本绑定。
pub fn negotiate_session(
    local: &CryptoPolicy,
    remote: &CryptoPolicy,
    transport: Transport,
    local_offers: &[ProfileId],
    remote_offers: &[ProfileId],
    local_nonce: [u8; 16],
    remote_nonce: [u8; 16],
) -> Result<NegotiatedSession, String> {
    let transports = TransportSet::EMPTY.with(transport);
    let client = EndpointPolicy::new(local.clone(), transports, local_offers.to_vec())
        .map_err(|e| e.to_string())?;
    let server = EndpointPolicy::new(remote.clone(), transports, remote_offers.to_vec())
        .map_err(|e| e.to_string())?;
    let client_nonce = Nonce::new(local_nonce.to_vec()).map_err(|e| e.to_string())?;
    let server_nonce = Nonce::new(remote_nonce.to_vec()).map_err(|e| e.to_string())?;
    let request = NegotiationRequest::new(client, server, client_nonce, server_nonce);
    let registry = default_profile_registry();
    negotiate(&request, &registry).map_err(|e| e.to_string())
}

/// 使用认证器校验协商抄本签名，完成抗降级确认。
pub fn confirm_session(
    session: NegotiatedSession,
    authenticator: &dyn TranscriptAuthenticator,
    proof: &[u8],
) -> Result<ConfirmedSession, String> {
    session
        .confirm(authenticator, proof)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sm::{
        Ed25519TranscriptAuthenticator, Sm2KeyPair, Sm2TranscriptAuthenticator,
        sign_ed25519_transcript,
    };

    #[test]
    fn registry_and_negotiation_matrix() {
        let registry = default_profile_registry();
        assert_eq!(registry.len(), 3);
        assert!(registry.contains(PROFILE_INTL));
        assert!(registry.contains(PROFILE_CN));
        assert!(registry.contains(PROFILE_HYBRID));
        assert_eq!(profile_name(PROFILE_INTL), "intl-tls13-v1");
        assert_eq!(profile_name(PROFILE_CN), "cn-sm2-sm3-sm4-v1");
        assert_eq!(profile_name(PROFILE_HYBRID), "hybrid-intl-cn-v1");

        let n1 = [1u8; 16];
        let n2 = [2u8; 16];

        // INTL-only <-> INTL-only -> INTL
        let intl_sess = negotiate_session(
            &intl_default_policy(),
            &intl_default_policy(),
            Transport::Tls13Tcp,
            &[PROFILE_INTL],
            &[PROFILE_INTL],
            n1,
            n2,
        )
        .unwrap();
        assert_eq!(intl_sess.profile(), PROFILE_INTL);

        // CN-only <-> CN-only -> CN
        let cn_sess = negotiate_session(
            &cn_only_policy(),
            &cn_only_policy(),
            Transport::Tls13Tcp,
            &[PROFILE_CN],
            &[PROFILE_CN],
            n1,
            n2,
        )
        .unwrap();
        assert_eq!(cn_sess.profile(), PROFILE_CN);

        // INTL-only <-> CN-only -> 失败
        assert!(
            negotiate_session(
                &intl_default_policy(),
                &cn_only_policy(),
                Transport::Tls13Tcp,
                &[PROFILE_INTL],
                &[PROFILE_CN],
                n1,
                n2,
            )
            .is_err()
        );

        // Hybrid <-> INTL -> INTL
        let hybrid_intl = negotiate_session(
            &hybrid_policy(),
            &intl_default_policy(),
            Transport::Quic,
            &[PROFILE_HYBRID, PROFILE_INTL, PROFILE_CN],
            &[PROFILE_INTL],
            n1,
            n2,
        )
        .unwrap();
        assert_eq!(hybrid_intl.profile(), PROFILE_INTL);
    }

    #[test]
    fn transcript_confirmation_ed25519_and_sm2_and_tamper() {
        let session = negotiate_session(
            &hybrid_policy(),
            &hybrid_policy(),
            Transport::Tls13Tcp,
            &[PROFILE_HYBRID, PROFILE_INTL, PROFILE_CN],
            &[PROFILE_HYBRID, PROFILE_INTL, PROFILE_CN],
            [0xAu8; 16],
            [0xBu8; 16],
        )
        .unwrap();
        assert_eq!(session.profile(), PROFILE_HYBRID);
        let canonical = session.transcript().canonical_bytes();

        // Ed25519 成功与篡改失败
        let seed = [0x77u8; 32];
        let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
        let ed_auth =
            Ed25519TranscriptAuthenticator::from_bytes(&sk.verifying_key().to_bytes()).unwrap();
        let ed_proof = sign_ed25519_transcript(&seed, &canonical);
        assert!(confirm_session(session.clone(), &ed_auth, &ed_proof).is_ok());

        let mut tampered_transcript = canonical.clone();
        tampered_transcript[0] ^= 0xFF;
        let bad_ed_proof = sign_ed25519_transcript(&seed, &tampered_transcript);
        assert!(confirm_session(session.clone(), &ed_auth, &bad_ed_proof).is_err());

        // SM2 成功与篡改失败
        let sm2_kp = Sm2KeyPair::generate();
        let sm2_auth =
            Sm2TranscriptAuthenticator::from_sec1_bytes(sm2_kp.public_key_bytes()).unwrap();
        let sm2_proof = sm2_kp.sign(&canonical);
        assert!(confirm_session(session.clone(), &sm2_auth, &sm2_proof).is_ok());
        let bad_sm2_proof = sm2_kp.sign(&tampered_transcript);
        assert!(confirm_session(session, &sm2_auth, &bad_sm2_proof).is_err());
    }
}
