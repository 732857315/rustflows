//! `rf-link` 确定性畸形输入、篡改、重排与边界回归测试（零 panic、零 OOM）。

use std::io::{self, Cursor, Read, Write};

use rf_link::crypto::TranscriptAuthenticator;
use rf_link::{
    Ed25519TranscriptAuthenticator, Fingerprint, MAX_RECORD_PAYLOAD, Sm2KeyPair,
    Sm2TranscriptAuthenticator, SmRole, SmSessionKeys, SmStream, qr_matrix, render_qr_unicode,
};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&v[..n]);
        }
    }
}

#[test]
fn fuzz_fingerprint_sm2_and_authenticators_never_panic() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let sm2_kp = Sm2KeyPair::generate();
    let sm2_pub = sm2_kp.public_key_bytes();
    let sm2_auth = Sm2TranscriptAuthenticator::from_sec1_bytes(sm2_pub.clone()).unwrap();
    let ed_auth = Ed25519TranscriptAuthenticator::from_bytes(&[0x33u8; 32]);

    for i in 0..2_000usize {
        let len = (rng.next_u64() as usize) % 160;
        let mut raw = vec![0u8; len];
        rng.fill(&mut raw);
        let text = String::from_utf8_lossy(&raw);
        let _ = Fingerprint::parse(&text);

        if i < 200 {
            let mut msg = vec![0u8; (rng.next_u64() as usize) % 96];
            rng.fill(&mut msg);
            assert!(!Sm2KeyPair::verify(&raw, &msg, &raw));
            assert!(!Sm2KeyPair::verify(&sm2_pub, &msg, &raw));
            let _ = sm2_kp.ecdh(&raw);
            assert!(!sm2_auth.verify(&msg, &raw));
            if let Ok(ref auth) = ed_auth {
                assert!(!auth.verify(&msg, &raw));
            }
        }
    }
}

#[test]
fn sm_stream_rejects_bitflip_truncation_reorder_and_oversize() {
    let shared = [0x42u8; 32];
    let transcript = [0x84u8; 32];
    let c_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Client);
    let mut w = SmStream::new(Cursor::new(Vec::new()), c_keys);
    w.write_all(b"first-record-payload").unwrap();
    w.write_all(b"second-record-payload").unwrap();
    let wire = w.into_inner().into_inner();
    let rec1_len = 4 + u32::from_be_bytes([wire[0], wire[1], wire[2], wire[3]]) as usize + 32;
    assert!(rec1_len < wire.len());

    // 1. 翻转任意单个字节均必须被拒。
    for pos in 0..wire.len() {
        let mut tampered = wire.clone();
        tampered[pos] ^= 0x01;
        let s_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Server);
        let mut r = SmStream::new(Cursor::new(tampered), s_keys);
        let mut out = Vec::new();
        assert!(r.read_to_end(&mut out).is_err(), "bitflip at {pos} escaped");
    }

    // 2. 交换两条合法记录（重排）必须失败。
    let mut swapped = Vec::with_capacity(wire.len());
    swapped.extend_from_slice(&wire[rec1_len..]);
    swapped.extend_from_slice(&wire[..rec1_len]);
    let s_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Server);
    let mut r = SmStream::new(Cursor::new(swapped), s_keys);
    let mut out = Vec::new();
    let err = r.read_to_end(&mut out).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // 3. 截断必须失败。
    let s_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Server);
    let mut r = SmStream::new(Cursor::new(wire[..wire.len() - 5].to_vec()), s_keys);
    let mut out = Vec::new();
    assert!(r.read_to_end(&mut out).is_err());

    // 4. 宣称超出 MAX_RECORD_PAYLOAD 必须立即返回 InvalidData 而非分配大内存。
    let huge = ((MAX_RECORD_PAYLOAD as u32) + 1).to_be_bytes().to_vec();
    let s_keys = SmSessionKeys::derive(&shared, &transcript, SmRole::Server);
    let mut r = SmStream::new(Cursor::new(huge), s_keys);
    let mut out = [0u8; 16];
    let err = r.read(&mut out).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn qr_handles_empty_typical_and_oversized_inputs() {
    let (w, mods) = qr_matrix("").unwrap();
    assert!(w >= 21 && mods.len() == w * w);
    let uri = format!(
        "rustflows://pair?fp={}&addr=192.168.31.60:47802",
        "a".repeat(64)
    );
    let rendered = render_qr_unicode(&uri).unwrap();
    assert!(!rendered.is_empty());
    let huge = "x".repeat(10_000);
    assert!(render_qr_unicode(&huge).is_err());
    assert!(qr_matrix(&huge).is_err());
}
