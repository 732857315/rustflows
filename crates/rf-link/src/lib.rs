//! 设备间加密连接（README §9.1、§11.1）。
//!
//! - TLS 1.3 over TCP，ring 密码库；禁用 0-RTT 与会话恢复；
//! - 每台设备一张自签名 ECDSA P-256 证书，信任只来自完整公钥指纹（SPKI SHA-256）固定，
//!   不使用 CA、主机名或有效期；校验器同时验证握手签名；
//! - 控制端必须提供被控端的预期指纹，不匹配即失败，没有“忽略并继续”；
//! - 被控端要求对方出示证书，对方指纹交给上层的同意流程，不静默信任；
//! - 连接内按逻辑通道分帧，控制与输入优先于视频；大流量队列很短以便发送方在编码前跳帧。
//!
//! 后续：QUIC 传输、Relay 与打洞、系统钥匙串存放私钥、SAS 配对。

pub mod crypto;
pub mod dock;
mod identity;
pub mod keychain;
mod link;
pub mod p2p;
pub mod quic;
mod relay;
pub mod sm;
pub mod stun;
mod verify;

pub use crypto::{
    CN_PROFILE_NAME, HYBRID_PROFILE_NAME, INTL_PROFILE_NAME, PROFILE_CN, PROFILE_HYBRID,
    PROFILE_INTL, cn_only_policy, confirm_session, default_profile_registry, hybrid_policy,
    intl_default_policy, negotiate_session, profile_name,
};
pub use identity::{Fingerprint, Identity};
pub use keychain::{
    KeyStorageKind, KeyStore, MemoryKeyStore, OsKeyStore, SasCode, pairing_uri, qr_matrix,
    render_qr_unicode, sas_code,
};
pub use link::{
    ByteStream, Link, LinkEvent, Listener, PathKind, SplitStream, StreamControl, Waker,
    accept_on_stream, connect, connect_on_stream, connect_with_timeout, probe_peer,
    probe_peer_fingerprint, random_id, server_config,
};
pub use p2p::{PunchResult, PunchRole, UdpStream, punch_udp};
pub use quic::{MAX_QUIC_FRAME_LEN, QUIC_ALPN, QuicConnection, QuicListener, quic_connect};
pub use relay::{
    DEFAULT_RELAY_PORT, RelayConfig, RelayServer, RelayService, RelayStandby, RelayStats,
    connect_via_relay,
};
pub use rf_proto::ChannelKind;
pub use sm::{
    Ed25519TranscriptAuthenticator, MAX_RECORD_PAYLOAD, Sm2KeyPair, Sm2TranscriptAuthenticator,
    SmRole, SmSessionKeys, SmStream, hmac_sm3_tag, hmac_sm3_verify, sign_ed25519_transcript,
    sm3_digest,
};
pub use stun::{DEFAULT_STUN_SERVERS, discover_reflexive, discover_reflexive_with_servers};

/// 连接错误。
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// 网络错误。
    #[error("网络错误：{0}")]
    Io(#[from] std::io::Error),
    /// TLS 握手或协议错误。
    #[error("TLS 错误：{0}")]
    Tls(String),
    /// 对方公钥指纹与预期不符：可能连错了设备，也可能存在中间人。
    #[error("对方公钥指纹与预期不符，已拒绝连接（可能连错了设备或存在中间人）")]
    FingerprintMismatch,
    /// 身份生成或读取失败。
    #[error("身份错误：{0}")]
    Identity(String),
    /// 单帧超过通道上限。
    #[error("{kind:?} 帧长度 {len} 超过上限")]
    TooLarge {
        /// 通道。
        kind: ChannelKind,
        /// 长度。
        len: usize,
    },
    /// 发送队列已满。
    #[error("发送队列已满")]
    Busy,
    /// 中继错误。
    #[error("中继错误：{0}")]
    Relay(String),
    /// 连接已关闭。
    #[error("连接已关闭")]
    Closed,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn pair() -> (Link, Link, Identity, Identity) {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = listener.local_addr().unwrap();
        let expected = server_id.fingerprint();
        let handle = std::thread::spawn(move || listener.accept(None).unwrap());
        let client = connect(&addr.to_string(), &client_id, Some(expected), None).unwrap();
        let server = handle.join().unwrap();
        (client, server, client_id, server_id)
    }

    fn recv(link: &Link) -> LinkEvent {
        link.recv_timeout(Duration::from_secs(5)).expect("超时")
    }

    #[test]
    fn mutual_fingerprints_and_frames_both_ways() {
        let (client, server, client_id, server_id) = pair();
        assert_eq!(client.peer_fingerprint(), server_id.fingerprint());
        assert_eq!(server.peer_fingerprint(), client_id.fingerprint());

        client
            .send(ChannelKind::Control, b"hello".to_vec())
            .unwrap();
        let big = vec![7u8; 3 * 1024 * 1024];
        server.send(ChannelKind::Video, big.clone()).unwrap();
        server.send(ChannelKind::Input, b"i".to_vec()).unwrap();
        let first = recv(&server);
        assert!(
            matches!(&first, LinkEvent::Frame { kind: ChannelKind::Control, payload } if payload == b"hello"),
            "{first:?}"
        );
        let mut got = Vec::new();
        for _ in 0..2 {
            if let LinkEvent::Frame { kind, payload } = recv(&client) {
                got.push((kind, payload.len()));
            }
        }
        assert!(got.contains(&(ChannelKind::Video, big.len())));
        assert!(got.contains(&(ChannelKind::Input, 1)));
    }

    #[test]
    fn first_contact_codes_match_and_first_frame_arrives() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || listener.accept(None).unwrap());
        // 不知道对方指纹（只输入了地址）：连接成功，双方得到相同的验证码。
        let client = connect(&addr.to_string(), &client_id, None, None).unwrap();
        client
            .send(ChannelKind::Control, b"first".to_vec())
            .unwrap();
        let server = handle.join().unwrap();
        assert_eq!(client.peer_fingerprint(), server_id.fingerprint());
        assert_eq!(client.verification_code(), server.verification_code());
        assert_eq!(client.verification_code().len(), 7);
        let first = recv(&server);
        assert!(
            matches!(&first, LinkEvent::Frame { kind: ChannelKind::Control, payload } if payload == b"first"),
            "{first:?}"
        );
    }

    /// 中间人分别与两端建立连接并转发：两端的验证码不同，用户比对即可发现。
    #[test]
    fn man_in_the_middle_shows_different_codes() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let mitm_id = Identity::generate().unwrap();
        let real = Listener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let real_addr = real.local_addr().unwrap();
        let fake = Listener::bind("127.0.0.1:0".parse().unwrap(), &mitm_id).unwrap();
        let fake_addr = fake.local_addr().unwrap();
        let real_side = std::thread::spawn(move || real.accept(None).unwrap());
        let mitm = std::thread::spawn(move || {
            let towards_client = fake.accept(None).unwrap();
            let towards_server = connect(&real_addr.to_string(), &mitm_id, None, None).unwrap();
            (towards_client, towards_server)
        });
        let client = connect(&fake_addr.to_string(), &client_id, None, None).unwrap();
        let (_m1, _m2) = mitm.join().unwrap();
        let server = real_side.join().unwrap();
        assert_ne!(client.verification_code(), server.verification_code());
        assert_ne!(server.peer_fingerprint(), client_id.fingerprint());
    }

    #[test]
    fn wrong_fingerprint_is_rejected() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let impostor = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || listener.accept(None));
        let err = connect(
            &addr.to_string(),
            &client_id,
            Some(impostor.fingerprint()),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, LinkError::FingerprintMismatch), "{err}");
        assert!(handle.join().unwrap().is_err(), "被控端不应建立连接");
    }

    #[test]
    fn oversize_frames_and_close() {
        let (client, server, _, _) = pair();
        let err = client
            .send(ChannelKind::Input, vec![0; 64 * 1024])
            .unwrap_err();
        assert!(matches!(err, LinkError::TooLarge { .. }));
        client.close();
        assert!(matches!(recv(&server), LinkEvent::Closed(_)));
        assert!(matches!(
            server.send(ChannelKind::Control, b"x".to_vec()),
            Err(LinkError::Closed)
        ));
    }
}
