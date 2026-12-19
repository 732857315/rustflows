//! 纯 Rust 国密密码套件（SM2 / SM3 / SM4）与协商抄本认证器。
//!
//! - SM3 摘要与 HMAC-SM3（常量时间校验）；
//! - SM2 签名/验签（默认区分标识 `"1234567812345678"`）与 SM2-ECDH 密钥派生；
//! - 基于 SM4-128-CTR + HMAC-SM3 的 Encrypt-then-MAC 分帧加密流（[`SmStream`]）；
//! - 面向 `rf-crypto-policy` 的 Ed25519 与 SM2 抄本签名验证器。

use std::fmt;
use std::io::{self, Read, Write};

use ctr::cipher::{KeyIvInit, StreamCipher};
use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use rand_core::OsRng;
use rf_crypto_policy::TranscriptAuthenticator;
use sm2::dsa::signature::{Signer as _, Verifier as _};
use sm2::dsa::{Signature as Sm2Signature, SigningKey as Sm2SigningKey, VerifyingKey as Sm2VerifyingKey};
use sm2::elliptic_curve::point::AffineCoordinates;
use sm2::elliptic_curve::zeroize::Zeroize;
use sm2::{ProjectivePoint, PublicKey as Sm2PublicKey, SecretKey as Sm2SecretKey};
use sm3::{Digest, Sm3};
use sm4::Sm4;

use crate::LinkError;

/// 单条 SM4 加密记录的最大明文载荷（64 KiB）。
pub const MAX_RECORD_PAYLOAD: usize = 64 * 1024;

/// GM/T 0009-2012 约定的 SM2 默认用户区分标识。
const SM2_DEFAULT_DISTID: &str = "1234567812345678";
const SM2_ECDH_DOMAIN: &[u8] = b"rustflows-sm2-ecdh-v1";
const SM_KDF_DOMAIN: &[u8] = b"rustflows-sm4-kdf-v1";
const SM_RECORD_DOMAIN: &[u8] = b"rf-sm-rec-v1";
const SM3_LEN: usize = 32;
const SM4_KEY_LEN: usize = 16;
const SM4_IV_LEN: usize = 16;

type HmacSm3 = Hmac<Sm3>;
/// 高 64 位由 `base_iv[0..8] XOR seq_be` 固定，低 64 位作为块计数器递增，
/// 确保在最多 `2^64` 条记录、每条最多 4096 块范围内绝不发生计数器块碰撞。
type Sm4Ctr = ctr::Ctr64BE<Sm4>;

/// 计算 SM3 摘要（32 字节）。
pub fn sm3_digest(data: &[u8]) -> [u8; SM3_LEN] {
    Sm3::digest(data).into()
}

fn new_hmac_sm3(key: &[u8]) -> HmacSm3 {
    if let Ok(mac) = <HmacSm3 as Mac>::new_from_slice(key) {
        return mac;
    }
    // HMAC 接受任意长度密钥，实际上不会返回 Err；为避免 unwrap/expect/panic，
    // 按 RFC 2104 对密钥取 SM3 摘要并零填充至 64 字节分组后使用不可失败的 `new`。
    let mut block = [0u8; 64];
    let mut digest = sm3_digest(key);
    block[..SM3_LEN].copy_from_slice(&digest);
    digest.zeroize();
    let mac = <HmacSm3 as KeyInit>::new(&block.into());
    block.zeroize();
    mac
}

/// 计算 HMAC-SM3 认证标签（32 字节）。
pub fn hmac_sm3_tag(key: &[u8], data: &[u8]) -> [u8; SM3_LEN] {
    let mut mac = new_hmac_sm3(key);
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// 常量时间校验 HMAC-SM3 认证标签。
pub fn hmac_sm3_verify(key: &[u8], data: &[u8], tag: &[u8]) -> bool {
    let mut mac = new_hmac_sm3(key);
    mac.update(data);
    mac.verify_slice(tag).is_ok()
}

/// SM2 密钥对（用于签名/验签与 ECDH 密钥交换）。
pub struct Sm2KeyPair {
    secret: Sm2SecretKey,
    signing: Sm2SigningKey,
}

impl fmt::Debug for Sm2KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sm2KeyPair")
            .field("public_key_len", &self.signing.verifying_key().to_sec1_bytes().len())
            .finish_non_exhaustive()
    }
}

impl Sm2KeyPair {
    /// 使用操作系统安全随机源生成新的 SM2 密钥对。
    pub fn generate() -> Self {
        loop {
            let secret = Sm2SecretKey::random(&mut OsRng);
            if let Ok(signing) = Sm2SigningKey::new(SM2_DEFAULT_DISTID, &secret) {
                return Self { secret, signing };
            }
        }
    }

    /// 导出 SEC1 编码的 SM2 公钥字节。
    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.signing.verifying_key().to_sec1_bytes().into_vec()
    }

    /// 使用 SM2DSA 对消息签名（返回 64 字节 `r || s`）。
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        let sig: Sm2Signature = self.signing.sign(msg);
        sig.to_vec()
    }

    /// 使用 SEC1 编码公钥校验 SM2DSA 签名。
    pub fn verify(pub_bytes: &[u8], msg: &[u8], sig: &[u8]) -> bool {
        let Ok(verifying_key) = Sm2VerifyingKey::from_sec1_bytes(SM2_DEFAULT_DISTID, pub_bytes)
        else {
            return false;
        };
        let Ok(signature) = Sm2Signature::from_slice(sig) else {
            return false;
        };
        verifying_key.verify(msg, &signature).is_ok()
    }

    /// 与对端 SEC1 编码 SM2 公钥执行 ECDH，并用 SM3 + 域分离常量派生 32 字节共享密钥。
    pub fn ecdh(&self, peer_pub_bytes: &[u8]) -> Result<[u8; SM3_LEN], LinkError> {
        let peer = Sm2PublicKey::from_sec1_bytes(peer_pub_bytes)
            .map_err(|_| LinkError::Tls("SM2 对端公钥 SEC1 编码无效".to_owned()))?;
        let scalar = self.secret.to_nonzero_scalar();
        let peer_point = ProjectivePoint::from(*peer.as_affine());
        let shared_point = (peer_point * scalar.as_ref()).to_affine();
        if bool::from(shared_point.is_identity()) {
            return Err(LinkError::Tls("SM2 ECDH 共享点为无穷远点".to_owned()));
        }
        let mut x_bytes = shared_point.x();
        let mut hasher = Sm3::new();
        hasher.update(SM2_ECDH_DOMAIN);
        hasher.update(x_bytes.as_slice());
        x_bytes.zeroize();
        Ok(hasher.finalize().into())
    }
}

/// 国密会话角色（决定双向流量密钥分配）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SmRole {
    /// 发起方（客户端）。
    Client,
    /// 响应方（服务端）。
    Server,
}

struct DirectionKey {
    enc_key: [u8; SM4_KEY_LEN],
    base_iv: [u8; SM4_IV_LEN],
    mac_key: [u8; SM3_LEN],
}

impl Drop for DirectionKey {
    fn drop(&mut self) {
        self.enc_key.zeroize();
        self.base_iv.zeroize();
        self.mac_key.zeroize();
    }
}

/// SM4 加密流双向会话密钥。
pub struct SmSessionKeys {
    send: DirectionKey,
    recv: DirectionKey,
}

impl fmt::Debug for SmSessionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmSessionKeys").finish_non_exhaustive()
    }
}

fn kdf_block(shared: &[u8; 32], transcript_hash: &[u8; 32], label: &[u8], counter: u8) -> [u8; 32] {
    let mut hasher = Sm3::new();
    hasher.update(SM_KDF_DOMAIN);
    hasher.update(label);
    hasher.update([counter]);
    hasher.update(shared);
    hasher.update(transcript_hash);
    hasher.finalize().into()
}

fn derive_direction(shared: &[u8; 32], transcript_hash: &[u8; 32], label: &[u8]) -> DirectionKey {
    let mut b0 = kdf_block(shared, transcript_hash, label, 0);
    let b1 = kdf_block(shared, transcript_hash, label, 1);
    let mut enc_key = [0u8; SM4_KEY_LEN];
    let mut base_iv = [0u8; SM4_IV_LEN];
    enc_key.copy_from_slice(&b0[..SM4_KEY_LEN]);
    base_iv.copy_from_slice(&b0[SM4_KEY_LEN..]);
    b0.zeroize();
    DirectionKey {
        enc_key,
        base_iv,
        mac_key: b1,
    }
}

impl SmSessionKeys {
    /// 由 ECDH 共享密钥与协商抄本摘要派生独立的双向 SM4 密钥、基础 IV 与 HMAC-SM3 密钥。
    pub fn derive(shared: &[u8; 32], transcript_hash: &[u8; 32], role: SmRole) -> Self {
        let c2s = derive_direction(shared, transcript_hash, b"c2s");
        let s2c = derive_direction(shared, transcript_hash, b"s2c");
        match role {
            SmRole::Client => Self {
                send: c2s,
                recv: s2c,
            },
            SmRole::Server => Self {
                send: s2c,
                recv: c2s,
            },
        }
    }
}

fn record_iv(base_iv: &[u8; SM4_IV_LEN], seq: u64) -> [u8; SM4_IV_LEN] {
    let mut iv = *base_iv;
    let seq_bytes = seq.to_be_bytes();
    for (slot, byte) in iv[..8].iter_mut().zip(seq_bytes) {
        *slot ^= byte;
    }
    iv
}

fn record_mac(mac_key: &[u8; SM3_LEN], seq: u64, len: u32, ciphertext: &[u8]) -> HmacSm3 {
    let mut mac = new_hmac_sm3(mac_key);
    mac.update(SM_RECORD_DOMAIN);
    mac.update(&seq.to_be_bytes());
    mac.update(&len.to_be_bytes());
    mac.update(ciphertext);
    mac
}

fn read_header_or_eof<R: Read>(reader: &mut R) -> io::Result<Option<[u8; 4]>> {
    let mut hdr = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut hdr[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SM4 记录头截断",
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(hdr))
}

/// 基于 SM4-128-CTR + HMAC-SM3 的分帧 Encrypt-then-MAC 加密字节流。
///
/// 线格式：`[u32 be len][ciphertext][32-byte HMAC-SM3]`，单条记录明文上限 64 KiB。
/// 接收端先校验 HMAC-SM3 标签再解密，任何篡改、重放、乱序或超长均返回 `InvalidData`。
pub struct SmStream<S> {
    inner: S,
    keys: SmSessionKeys,
    send_seq: u64,
    recv_seq: u64,
    read_buf: Vec<u8>,
    read_pos: usize,
}

impl<S> fmt::Debug for SmStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmStream")
            .field("send_seq", &self.send_seq)
            .field("recv_seq", &self.recv_seq)
            .field("buffered", &self.read_buf.len().saturating_sub(self.read_pos))
            .finish_non_exhaustive()
    }
}

impl<S> SmStream<S> {
    /// 使用给定双向会话密钥包装底层流。
    pub fn new(inner: S, keys: SmSessionKeys) -> Self {
        Self {
            inner,
            keys,
            send_seq: 0,
            recv_seq: 0,
            read_buf: Vec::new(),
            read_pos: 0,
        }
    }

    /// 借用底层流。
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// 可变借用底层流。
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// 拆封并返回底层流。
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: Read + Write> Read for SmStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.read_pos < self.read_buf.len() {
            let avail = &self.read_buf[self.read_pos..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.read_pos += n;
            if self.read_pos == self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
            return Ok(n);
        }

        loop {
            let Some(hdr) = read_header_or_eof(&mut self.inner)? else {
                return Ok(0);
            };
            let len_u32 = u32::from_be_bytes(hdr);
            let len = len_u32 as usize;
            if len > MAX_RECORD_PAYLOAD {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SM4 记录长度超过上限",
                ));
            }
            let seq = self.recv_seq;
            let next_seq = seq.checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "SM4 接收序号溢出")
            })?;

            let mut payload = vec![0u8; len];
            self.inner.read_exact(&mut payload)?;
            let mut tag = [0u8; SM3_LEN];
            self.inner.read_exact(&mut tag)?;

            // Encrypt-then-MAC：必须先完成 MAC 校验，再解密。
            if record_mac(&self.keys.recv.mac_key, seq, len_u32, &payload)
                .verify_slice(&tag)
                .is_err()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SM4 记录 MAC 校验失败",
                ));
            }
            self.recv_seq = next_seq;

            let iv = record_iv(&self.keys.recv.base_iv, seq);
            let mut cipher = Sm4Ctr::new(&self.keys.recv.enc_key.into(), &iv.into());
            cipher.apply_keystream(&mut payload);

            if payload.is_empty() {
                continue;
            }
            let n = payload.len().min(buf.len());
            buf[..n].copy_from_slice(&payload[..n]);
            if n < payload.len() {
                self.read_buf = payload;
                self.read_pos = n;
            }
            return Ok(n);
        }
    }
}

impl<S: Read + Write> Write for SmStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        for chunk in buf.chunks(MAX_RECORD_PAYLOAD) {
            let seq = self.send_seq;
            let next_seq = seq
                .checked_add(1)
                .ok_or_else(|| io::Error::other("SM4 发送序号溢出"))?;
            // 提前递增序号，确保即使底层写出部分失败也绝不复用同一 IV。
            self.send_seq = next_seq;

            let len_u32 = chunk.len() as u32;
            let mut ciphertext = chunk.to_vec();
            let iv = record_iv(&self.keys.send.base_iv, seq);
            let mut cipher = Sm4Ctr::new(&self.keys.send.enc_key.into(), &iv.into());
            cipher.apply_keystream(&mut ciphertext);

            let tag: [u8; SM3_LEN] = record_mac(&self.keys.send.mac_key, seq, len_u32, &ciphertext)
                .finalize()
                .into_bytes()
                .into();

            self.inner.write_all(&len_u32.to_be_bytes())?;
            self.inner.write_all(&ciphertext)?;
            self.inner.write_all(&tag)?;
        }
        self.inner.flush()?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Ed25519 协商抄本签名验证器。
#[derive(Debug, Clone)]
pub struct Ed25519TranscriptAuthenticator {
    verifying_key: ed25519_dalek::VerifyingKey,
}

impl Ed25519TranscriptAuthenticator {
    /// 从 32 字节 Ed25519 公钥构造验证器。
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<Self, LinkError> {
        let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(bytes)
            .map_err(|e| LinkError::Identity(format!("Ed25519 公钥无效：{e}")))?;
        Ok(Self { verifying_key })
    }
}

impl TranscriptAuthenticator for Ed25519TranscriptAuthenticator {
    fn verify(&self, transcript: &[u8], proof: &[u8]) -> bool {
        let Ok(sig) = ed25519_dalek::Signature::from_slice(proof) else {
            return false;
        };
        self.verifying_key.verify_strict(transcript, &sig).is_ok()
    }
}

/// 使用 32 字节 Ed25519 私钥种子对协商抄本签名。
pub fn sign_ed25519_transcript(key_bytes: &[u8; 32], transcript: &[u8]) -> Vec<u8> {
    use ed25519_dalek::Signer;
    let signing_key = ed25519_dalek::SigningKey::from_bytes(key_bytes);
    signing_key.sign(transcript).to_bytes().to_vec()
}

/// SM2 协商抄本签名验证器。
#[derive(Debug, Clone)]
pub struct Sm2TranscriptAuthenticator {
    verifying_key: Vec<u8>,
}

impl Sm2TranscriptAuthenticator {
    /// 从 SEC1 编码 SM2 公钥构造验证器。
    pub fn from_sec1_bytes(verifying_key: Vec<u8>) -> Result<Self, LinkError> {
        Sm2VerifyingKey::from_sec1_bytes(SM2_DEFAULT_DISTID, &verifying_key)
            .map_err(|_| LinkError::Identity("SM2 验证公钥 SEC1 编码无效".to_owned()))?;
        Ok(Self { verifying_key })
    }
}

impl TranscriptAuthenticator for Sm2TranscriptAuthenticator {
    fn verify(&self, transcript: &[u8], proof: &[u8]) -> bool {
        Sm2KeyPair::verify(&self.verifying_key, transcript, proof)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn sm3_matches_standard_vector_and_hmac_verifies() {
        let expected = [
            0x66, 0xc7, 0xf0, 0xf4, 0x62, 0xee, 0xed, 0xd9, 0xd1, 0xf2, 0xd4, 0x6b, 0xdc, 0x10,
            0xe4, 0xe2, 0x41, 0x67, 0xc4, 0x87, 0x5c, 0xf2, 0xf7, 0xa2, 0x29, 0x7d, 0xa0, 0x2b,
            0x8f, 0x4b, 0xa8, 0xe0,
        ];
        assert_eq!(sm3_digest(b"abc"), expected);

        let key = b"super-secret-sm3-key";
        let tag = hmac_sm3_tag(key, b"payload");
        assert!(hmac_sm3_verify(key, b"payload", &tag));
        assert!(!hmac_sm3_verify(key, b"tampered", &tag));
        assert!(!hmac_sm3_verify(b"other-key", b"payload", &tag));
        assert!(!hmac_sm3_verify(key, b"payload", &tag[..16]));
    }

    #[test]
    fn sm2_sign_verify_and_ecdh() {
        let alice = Sm2KeyPair::generate();
        let bob = Sm2KeyPair::generate();
        let charlie = Sm2KeyPair::generate();

        let msg = b"rustflows-sm2-message";
        let sig = alice.sign(msg);
        assert!(Sm2KeyPair::verify(&alice.public_key_bytes(), msg, &sig));
        assert!(!Sm2KeyPair::verify(&alice.public_key_bytes(), b"wrong", &sig));
        assert!(!Sm2KeyPair::verify(&bob.public_key_bytes(), msg, &sig));
        assert!(!Sm2KeyPair::verify(b"bad-pub", msg, &sig));
        assert!(!Sm2KeyPair::verify(&alice.public_key_bytes(), msg, b"short"));

        let s_ab = alice.ecdh(&bob.public_key_bytes()).unwrap();
        let s_ba = bob.ecdh(&alice.public_key_bytes()).unwrap();
        let s_ac = alice.ecdh(&charlie.public_key_bytes()).unwrap();
        assert_eq!(s_ab, s_ba);
        assert_ne!(s_ab, s_ac);
        assert!(alice.ecdh(b"not-a-point").is_err());
    }

    #[test]
    fn debug_does_not_leak_secret_material() {
        let kp = Sm2KeyPair::generate();
        let secret_hex = crate::keychain::encode_hex_lower(&kp.secret.to_bytes());
        let kp_dbg = format!("{kp:?}");
        assert!(kp_dbg.contains("Sm2KeyPair"));
        assert!(!kp_dbg.contains(&secret_hex));

        let shared = [0x42u8; 32];
        let th = [0x99u8; 32];
        let keys = SmSessionKeys::derive(&shared, &th, SmRole::Client);
        let keys_dbg = format!("{keys:?}");
        assert!(keys_dbg.contains("SmSessionKeys"));
        assert!(!keys_dbg.contains(&crate::keychain::encode_hex_lower(&keys.send.enc_key)));
        assert!(!keys_dbg.contains(&crate::keychain::encode_hex_lower(&keys.send.mac_key)));
    }

    #[test]
    fn sm_stream_roundtrip_multi_record_and_partial_reads() {
        let shared = [0x11u8; 32];
        let th = [0x22u8; 32];
        let c_keys = SmSessionKeys::derive(&shared, &th, SmRole::Client);
        let s_keys = SmSessionKeys::derive(&shared, &th, SmRole::Server);

        let payload: Vec<u8> = (0..(MAX_RECORD_PAYLOAD * 2 + 137))
            .map(|i| (i % 251) as u8)
            .collect();

        let mut writer = SmStream::new(Cursor::new(Vec::new()), c_keys);
        writer.write_all(&payload).unwrap();
        let wire = writer.into_inner().into_inner();
        // 至少拆分成 3 条记录，且密文不等于明文。
        assert_eq!(wire.len(), payload.len() + 3 * (4 + SM3_LEN));
        assert_ne!(&wire[4..4 + 64], &payload[..64]);

        let mut reader = SmStream::new(Cursor::new(wire), s_keys);
        let mut recovered = Vec::new();
        let mut chunk = [0u8; 777];
        loop {
            let n = reader.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            recovered.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(recovered, payload);
    }

    #[test]
    fn sm_stream_rejects_tamper_reorder_and_oversize() {
        let shared = [0x33u8; 32];
        let th = [0x44u8; 32];
        let mut writer = SmStream::new(
            Cursor::new(Vec::new()),
            SmSessionKeys::derive(&shared, &th, SmRole::Client),
        );
        writer.write_all(b"first-frame").unwrap();
        let first_len = writer.get_ref().get_ref().len();
        writer.write_all(b"second-frame").unwrap();
        let wire = writer.into_inner().into_inner();

        // 篡改密文
        let mut bad_ct = wire.clone();
        bad_ct[5] ^= 0x01;
        let mut r = SmStream::new(
            Cursor::new(bad_ct),
            SmSessionKeys::derive(&shared, &th, SmRole::Server),
        );
        let mut out = [0u8; 64];
        assert_eq!(r.read(&mut out).unwrap_err().kind(), io::ErrorKind::InvalidData);

        // 篡改标签
        let mut bad_tag = wire.clone();
        bad_tag[first_len - 1] ^= 0x80;
        let mut r = SmStream::new(
            Cursor::new(bad_tag),
            SmSessionKeys::derive(&shared, &th, SmRole::Server),
        );
        assert_eq!(r.read(&mut out).unwrap_err().kind(), io::ErrorKind::InvalidData);

        // 交换两条记录顺序（序号不匹配）
        let mut reordered = Vec::new();
        reordered.extend_from_slice(&wire[first_len..]);
        reordered.extend_from_slice(&wire[..first_len]);
        let mut r = SmStream::new(
            Cursor::new(reordered),
            SmSessionKeys::derive(&shared, &th, SmRole::Server),
        );
        assert_eq!(r.read(&mut out).unwrap_err().kind(), io::ErrorKind::InvalidData);

        // 超长记录头
        let mut oversize = Vec::new();
        oversize.extend_from_slice(&((MAX_RECORD_PAYLOAD as u32) + 1).to_be_bytes());
        let mut r = SmStream::new(
            Cursor::new(oversize),
            SmSessionKeys::derive(&shared, &th, SmRole::Server),
        );
        assert_eq!(r.read(&mut out).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn ed25519_and_sm2_transcript_authenticators() {
        let seed = [0x55u8; 32];
        let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
        let vk_bytes = sk.verifying_key().to_bytes();
        let auth = Ed25519TranscriptAuthenticator::from_bytes(&vk_bytes).unwrap();
        let transcript = b"canonical-transcript";
        let proof = sign_ed25519_transcript(&seed, transcript);
        assert!(auth.verify(transcript, &proof));
        assert!(!auth.verify(b"tampered", &proof));

        let sm2_kp = Sm2KeyPair::generate();
        let sm2_auth = Sm2TranscriptAuthenticator::from_sec1_bytes(sm2_kp.public_key_bytes()).unwrap();
        let sm2_proof = sm2_kp.sign(transcript);
        assert!(sm2_auth.verify(transcript, &sm2_proof));
        assert!(!sm2_auth.verify(b"tampered", &sm2_proof));
        assert!(Sm2TranscriptAuthenticator::from_sec1_bytes(b"bad".to_vec()).is_err());
    }
}
