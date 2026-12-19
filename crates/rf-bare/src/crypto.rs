//! 无证书、无时钟、零堆分配的双向认证与 AEAD 会话加密（`#![no_std]`）。
//!
//! 密码原语全部来自经过审计的 RustCrypto / dalek `#![no_std]` 库：
//! - 静态与临时密钥交换：RFC 7748 **X25519**（`x25519-dalek`）
//! - 密钥派生与消息认证：**SHA-256**（`sha2`）+ 常量时间比对（`subtle`）
//! - 帧级加密认证：RFC 8439 **ChaCha20-Poly1305** 原地加密（`chacha20poly1305`，零堆分配）
//!
//! 与桌面端 TLS 1.3 一脉相承的零信任原则：
//! - 设备指纹 = `SHA-256(static_x25519_pubkey)`，32 字节（64 位十六进制）；
//! - 1-RTT 四重 DH（EE + ES + SE + SS）实现前向安全与双向静态身份绑定；
//! - 严格单调递增 64 位帧序号防重放，不依赖 RTC 或操作系统时钟。

use chacha20poly1305::aead::AeadInPlace;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

/// AEAD 认证标签长度（16 字节 Poly1305）。
pub const TAG_LEN: usize = 16;
/// 加密载荷开销：8 字节单调序号 + 16 字节认证标签。
pub const CRYPTO_OVERHEAD: usize = 8 + TAG_LEN;

/// 密码或认证错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// 握手消息长度不正确。
    BadLength,
    /// 对端公钥指纹与预期固定指纹不符（可能连错设备或中间人攻击）。
    FingerprintMismatch,
    /// 握手 MAC 认证失败。
    AuthenticationFailed,
    /// 收到过期或重复序号（重放保护）。
    ReplayDetected,
    /// AEAD 解密或认证标签校验失败。
    DecryptFailed,
    /// 目标缓冲空间不足。
    BufferTooSmall,
    /// 帧序号耗尽，必须重新握手。
    NonceExhausted,
}

/// 32 字节设备公钥指纹（`SHA-256(static_pubkey)`）。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct BareFingerprint(pub [u8; 32]);

impl BareFingerprint {
    /// 从 32 字节 X25519 静态公钥计算指纹。
    pub fn of_public_key(pub_bytes: &[u8; 32]) -> Self {
        let mut h = Sha256::new();
        h.update(b"rf-bare-fp-v1:");
        h.update(pub_bytes);
        let out = h.finalize();
        let mut fp = [0u8; 32];
        fp.copy_from_slice(&out);
        Self(fp)
    }

    /// 常量时间比对两个指纹是否相等。
    pub fn ct_eq(&self, other: &Self) -> bool {
        bool::from(self.0.ct_eq(&other.0))
    }

    /// 将 32 字节指纹格式化为 64 字节小写十六进制 ASCII 数组（零堆分配）。
    pub fn to_hex(&self) -> [u8; 64] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; 64];
        for (i, &b) in self.0.iter().enumerate() {
            out[i * 2] = HEX[usize::from(b >> 4)];
            out[i * 2 + 1] = HEX[usize::from(b & 0x0F)];
        }
        out
    }

    /// 从 64 位十六进制字符串解析指纹（支持忽略冒号与空格）。
    pub fn parse_hex(input: &str) -> Option<Self> {
        let mut out = [0u8; 32];
        let mut nibbles = 0usize;
        let mut current = 0u8;
        for b in input.bytes() {
            if b == b':' || b == b' ' || b == b'-' {
                continue;
            }
            let v = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return None,
            };
            if nibbles >= 64 {
                return None;
            }
            if nibbles.is_multiple_of(2) {
                current = v << 4;
            } else {
                out[nibbles / 2] = current | v;
            }
            nibbles += 1;
        }
        (nibbles == 64).then_some(Self(out))
    }
}

impl core::fmt::Debug for BareFingerprint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let hex = self.to_hex();
        let s = core::str::from_utf8(&hex[..16]).unwrap_or("invalid");
        write!(f, "BareFingerprint({s}...)")
    }
}

/// 设备静态 X25519 密钥对（零堆分配，丢弃时清零私钥字节）。
pub struct BareKeypair {
    secret: [u8; 32],
    public: [u8; 32],
}

impl core::fmt::Debug for BareKeypair {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BareKeypair")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl Drop for BareKeypair {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl BareKeypair {
    /// 从 32 字节随机数/硬件熵种子构造静态密钥对。
    pub fn from_secret_bytes(seed: [u8; 32]) -> Self {
        let static_sec = StaticSecret::from(seed);
        let pub_key = PublicKey::from(&static_sec);
        Self {
            secret: static_sec.to_bytes(),
            public: pub_key.to_bytes(),
        }
    }

    /// 导出 32 字节静态公钥。
    pub const fn public_bytes(&self) -> [u8; 32] {
        self.public
    }

    /// 导出 32 字节私钥（仅用于持久化到安全存储）。
    pub const fn secret_bytes(&self) -> [u8; 32] {
        self.secret
    }

    /// 计算本密钥对对应的 32 字节设备指纹。
    pub fn fingerprint(&self) -> BareFingerprint {
        BareFingerprint::of_public_key(&self.public)
    }

    fn dh(&self, peer_pub: &[u8; 32]) -> [u8; 32] {
        let sec = StaticSecret::from(self.secret);
        let peer = PublicKey::from(*peer_pub);
        sec.diffie_hellman(&peer).to_bytes()
    }
}

/// 握手角色（决定发送/接收密钥方向，避免双端 nonce 碰撞）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 控制端（发起握手）。
    Client,
    /// 裸机被控节点（响应握手）。
    Node,
}

/// 握手请求体（96 字节：client_static 32 + client_eph 32 + client_salt 16 + auth_mac 16）。
pub const HANDSHAKE_INIT_LEN: usize = 32 + 32 + 16 + 16;
/// 握手响应体（104 字节：node_static 32 + node_eph 32 + node_salt 16 + granted_caps 8 + auth_mac 16）。
pub const HANDSHAKE_RESP_LEN: usize = 32 + 32 + 16 + 8 + 16;

/// 发起方临时握手上下文（等待对端 `HandshakeResp` 后派生会话密钥）。
pub struct PendingHandshake {
    client_static_pub: [u8; 32],
    client_eph: BareKeypair,
    node_static_pub: [u8; 32],
    dh_cs_ns: [u8; 32],
    dh_ce_ns: [u8; 32],
    client_salt: [u8; 16],
}

impl core::fmt::Debug for PendingHandshake {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PendingHandshake")
            .field("node_fp", &BareFingerprint::of_public_key(&self.node_static_pub))
            .finish_non_exhaustive()
    }
}

impl Drop for PendingHandshake {
    fn drop(&mut self) {
        self.dh_cs_ns.zeroize();
        self.dh_ce_ns.zeroize();
    }
}

/// 已认证的双向加密会话（零堆分配，固定大小状态）。
pub struct BareCipher {
    tx_key: [u8; 32],
    rx_key: [u8; 32],
    tx_seq: u64,
    rx_next_seq: u64,
    role: Role,
    peer_fp: BareFingerprint,
    sas_code: u32,
}

impl core::fmt::Debug for BareCipher {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BareCipher")
            .field("role", &self.role)
            .field("peer_fp", &self.peer_fp)
            .field("tx_seq", &self.tx_seq)
            .field("rx_next_seq", &self.rx_next_seq)
            .finish_non_exhaustive()
    }
}

impl Drop for BareCipher {
    fn drop(&mut self) {
        self.tx_key.zeroize();
        self.rx_key.zeroize();
    }
}

fn compute_init_mac(
    dh_cs_ns: &[u8; 32],
    dh_ce_ns: &[u8; 32],
    c_stat: &[u8; 32],
    c_eph: &[u8; 32],
    n_stat: &[u8; 32],
    c_salt: &[u8; 16],
) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(b"rf-bare-init-mac-v1");
    h.update(dh_cs_ns);
    h.update(dh_ce_ns);
    h.update(c_stat);
    h.update(c_eph);
    h.update(n_stat);
    h.update(c_salt);
    let d = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

#[allow(clippy::too_many_arguments)]
fn derive_session_material(
    dh_ee: &[u8; 32],
    dh_es: &[u8; 32],
    dh_se: &[u8; 32],
    dh_ss: &[u8; 32],
    c_stat: &[u8; 32],
    c_eph: &[u8; 32],
    c_salt: &[u8; 16],
    n_stat: &[u8; 32],
    n_eph: &[u8; 32],
    n_salt: &[u8; 16],
    granted_caps: u64,
) -> ([u8; 32], [u8; 32], [u8; 16], u32) {
    let mut th = Sha256::new();
    th.update(b"rf-bare-transcript-v1");
    th.update(c_stat);
    th.update(c_eph);
    th.update(c_salt);
    th.update(n_stat);
    th.update(n_eph);
    th.update(n_salt);
    th.update(granted_caps.to_le_bytes());
    let transcript = th.finalize();

    let mut master_h = Sha256::new();
    master_h.update(b"rf-bare-master-v1");
    master_h.update(dh_ee);
    master_h.update(dh_es);
    master_h.update(dh_se);
    master_h.update(dh_ss);
    master_h.update(transcript);
    let master = master_h.finalize();

    let derive = |label: &[u8]| -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(label);
        h.update(master);
        h.update(transcript);
        let d = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&d);
        out
    };

    let c2n = derive(b"rf-bare-key-c2n-v1");
    let n2c = derive(b"rf-bare-key-n2c-v1");
    let resp_full = derive(b"rf-bare-resp-mac-v1");
    let mut resp_mac = [0u8; 16];
    resp_mac.copy_from_slice(&resp_full[..16]);

    let sas_full = derive(b"rf-bare-sas-v1");
    let sas_raw = u32::from_be_bytes([sas_full[0], sas_full[1], sas_full[2], sas_full[3]]);
    let sas = sas_raw % 1_000_000;
    (c2n, n2c, resp_mac, sas)
}

/// 控制端构建 96 字节 `HandshakeInit` 并返回待完成上下文。
pub fn client_initiate(
    client_id: &BareKeypair,
    node_static_pub: [u8; 32],
    eph_seed: [u8; 32],
    client_salt: [u8; 16],
) -> ([u8; HANDSHAKE_INIT_LEN], PendingHandshake) {
    let client_eph = BareKeypair::from_secret_bytes(eph_seed);
    let dh_cs_ns = client_id.dh(&node_static_pub);
    let dh_ce_ns = client_eph.dh(&node_static_pub);
    let mac = compute_init_mac(
        &dh_cs_ns,
        &dh_ce_ns,
        &client_id.public_bytes(),
        &client_eph.public_bytes(),
        &node_static_pub,
        &client_salt,
    );

    let mut msg = [0u8; HANDSHAKE_INIT_LEN];
    msg[0..32].copy_from_slice(&client_id.public_bytes());
    msg[32..64].copy_from_slice(&client_eph.public_bytes());
    msg[64..80].copy_from_slice(&client_salt);
    msg[80..96].copy_from_slice(&mac);

    let pending = PendingHandshake {
        client_static_pub: client_id.public_bytes(),
        client_eph,
        node_static_pub,
        dh_cs_ns,
        dh_ce_ns,
        client_salt,
    };
    (msg, pending)
}

/// 裸机节点校验 `HandshakeInit`、可选校验固定控制端指纹，生成 104 字节 `HandshakeResp` 与会话密钥。
pub fn node_respond(
    node_id: &BareKeypair,
    pinned_client: Option<BareFingerprint>,
    init_bytes: &[u8],
    eph_seed: [u8; 32],
    node_salt: [u8; 16],
    granted_caps: u64,
) -> Result<([u8; HANDSHAKE_RESP_LEN], BareCipher), CryptoError> {
    if init_bytes.len() != HANDSHAKE_INIT_LEN {
        return Err(CryptoError::BadLength);
    }
    let mut c_stat = [0u8; 32];
    let mut c_eph = [0u8; 32];
    let mut c_salt = [0u8; 16];
    let mut init_mac = [0u8; 16];
    c_stat.copy_from_slice(&init_bytes[0..32]);
    c_eph.copy_from_slice(&init_bytes[32..64]);
    c_salt.copy_from_slice(&init_bytes[64..80]);
    init_mac.copy_from_slice(&init_bytes[80..96]);

    let peer_fp = BareFingerprint::of_public_key(&c_stat);
    if let Some(expected) = pinned_client
        && !peer_fp.ct_eq(&expected)
    {
        return Err(CryptoError::FingerprintMismatch);
    }

    let dh_cs_ns = node_id.dh(&c_stat);
    let dh_ce_ns = node_id.dh(&c_eph);
    let expected_mac = compute_init_mac(
        &dh_cs_ns,
        &dh_ce_ns,
        &c_stat,
        &c_eph,
        &node_id.public_bytes(),
        &c_salt,
    );
    if !bool::from(init_mac.ct_eq(&expected_mac)) {
        return Err(CryptoError::AuthenticationFailed);
    }

    let node_eph = BareKeypair::from_secret_bytes(eph_seed);
    let dh_ee = node_eph.dh(&c_eph);
    let dh_cs_ne = node_eph.dh(&c_stat);
    let (c2n, n2c, resp_mac, sas_code) = derive_session_material(
        &dh_ee,
        &dh_ce_ns,
        &dh_cs_ne,
        &dh_cs_ns,
        &c_stat,
        &c_eph,
        &c_salt,
        &node_id.public_bytes(),
        &node_eph.public_bytes(),
        &node_salt,
        granted_caps,
    );

    let mut resp = [0u8; HANDSHAKE_RESP_LEN];
    resp[0..32].copy_from_slice(&node_id.public_bytes());
    resp[32..64].copy_from_slice(&node_eph.public_bytes());
    resp[64..80].copy_from_slice(&node_salt);
    resp[80..88].copy_from_slice(&granted_caps.to_le_bytes());
    resp[88..104].copy_from_slice(&resp_mac);

    let cipher = BareCipher {
        tx_key: n2c,
        rx_key: c2n,
        tx_seq: 1,
        rx_next_seq: 1,
        role: Role::Node,
        peer_fp,
        sas_code,
    };
    Ok((resp, cipher))
}

/// 控制端验证 `HandshakeResp` 并完成双向认证，返回 `(granted_caps, BareCipher)`。
pub fn client_finish(
    client_id: &BareKeypair,
    pending: PendingHandshake,
    expected_node_fp: Option<BareFingerprint>,
    resp_bytes: &[u8],
) -> Result<(u64, BareCipher), CryptoError> {
    if resp_bytes.len() != HANDSHAKE_RESP_LEN {
        return Err(CryptoError::BadLength);
    }
    let mut n_stat = [0u8; 32];
    let mut n_eph = [0u8; 32];
    let mut n_salt = [0u8; 16];
    let mut caps_raw = [0u8; 8];
    let mut resp_mac = [0u8; 16];
    n_stat.copy_from_slice(&resp_bytes[0..32]);
    n_eph.copy_from_slice(&resp_bytes[32..64]);
    n_salt.copy_from_slice(&resp_bytes[64..80]);
    caps_raw.copy_from_slice(&resp_bytes[80..88]);
    resp_mac.copy_from_slice(&resp_bytes[88..104]);

    if !bool::from(n_stat.ct_eq(&pending.node_static_pub)) {
        return Err(CryptoError::FingerprintMismatch);
    }
    let peer_fp = BareFingerprint::of_public_key(&n_stat);
    if let Some(expected) = expected_node_fp
        && !peer_fp.ct_eq(&expected)
    {
        return Err(CryptoError::FingerprintMismatch);
    }

    let granted_caps = u64::from_le_bytes(caps_raw);
    let dh_ee = pending.client_eph.dh(&n_eph);
    let dh_cs_ne = client_id.dh(&n_eph);
    let (c2n, n2c, expected_mac, sas_code) = derive_session_material(
        &dh_ee,
        &pending.dh_ce_ns,
        &dh_cs_ne,
        &pending.dh_cs_ns,
        &pending.client_static_pub,
        &pending.client_eph.public_bytes(),
        &pending.client_salt,
        &n_stat,
        &n_eph,
        &n_salt,
        granted_caps,
    );
    if !bool::from(resp_mac.ct_eq(&expected_mac)) {
        return Err(CryptoError::AuthenticationFailed);
    }

    let cipher = BareCipher {
        tx_key: c2n,
        rx_key: n2c,
        tx_seq: 1,
        rx_next_seq: 1,
        role: Role::Client,
        peer_fp,
        sas_code,
    };
    Ok((granted_caps, cipher))
}

fn make_nonce(role_dir: u8, seq: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[0] = role_dir;
    bytes[4..12].copy_from_slice(&seq.to_le_bytes());
    *Nonce::from_slice(&bytes)
}

impl BareCipher {
    /// 对端经过双向认证的设备公钥指纹。
    pub const fn peer_fingerprint(&self) -> BareFingerprint {
        self.peer_fp
    }

    /// 6 位首次配对短认证码（与对端一致，用于人工防中间人核对）。
    pub const fn sas_code(&self) -> u32 {
        self.sas_code
    }

    /// 加密明文到 `out`（格式：`seq_le8 || ciphertext || poly1305_tag16`），零堆分配。
    pub fn seal(&mut self, plaintext: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        let needed = plaintext.len() + CRYPTO_OVERHEAD;
        if out.len() < needed {
            return Err(CryptoError::BufferTooSmall);
        }
        if self.tx_seq == u64::MAX {
            return Err(CryptoError::NonceExhausted);
        }
        let seq = self.tx_seq;
        self.tx_seq += 1;

        let dir = match self.role {
            Role::Client => 0x01u8,
            Role::Node => 0x02u8,
        };
        let nonce = make_nonce(dir, seq);
        let mut aad = [0u8; 9];
        aad[0] = dir;
        aad[1..9].copy_from_slice(&seq.to_le_bytes());

        out[0..8].copy_from_slice(&seq.to_le_bytes());
        out[8..8 + plaintext.len()].copy_from_slice(plaintext);

        let aead = ChaCha20Poly1305::new((&self.tx_key).into());
        let tag = aead
            .encrypt_in_place_detached(&nonce, &aad, &mut out[8..8 + plaintext.len()])
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        out[8 + plaintext.len()..needed].copy_from_slice(&tag);
        Ok(needed)
    }

    /// 校验单调序号并原地解密 `sealed` 到 `out`，零堆分配。
    pub fn open(&mut self, sealed: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        if sealed.len() < CRYPTO_OVERHEAD {
            return Err(CryptoError::BadLength);
        }
        let pt_len = sealed.len() - CRYPTO_OVERHEAD;
        if out.len() < pt_len {
            return Err(CryptoError::BufferTooSmall);
        }
        let seq = u64::from_le_bytes([
            sealed[0], sealed[1], sealed[2], sealed[3], sealed[4], sealed[5], sealed[6], sealed[7],
        ]);
        if seq < self.rx_next_seq {
            return Err(CryptoError::ReplayDetected);
        }

        let dir = match self.role {
            Role::Client => 0x02u8,
            Role::Node => 0x01u8,
        };
        let nonce = make_nonce(dir, seq);
        let mut aad = [0u8; 9];
        aad[0] = dir;
        aad[1..9].copy_from_slice(&seq.to_le_bytes());

        out[..pt_len].copy_from_slice(&sealed[8..8 + pt_len]);
        let tag = Tag::from_slice(&sealed[8 + pt_len..]);
        let aead = ChaCha20Poly1305::new((&self.rx_key).into());
        aead.decrypt_in_place_detached(&nonce, &aad, &mut out[..pt_len], tag)
            .map_err(|_| CryptoError::DecryptFailed)?;
        self.rx_next_seq = seq.saturating_add(1);
        Ok(pt_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutual_handshake_sas_and_replay_protection() {
        let client_id = BareKeypair::from_secret_bytes([0x11; 32]);
        let node_id = BareKeypair::from_secret_bytes([0x22; 32]);

        let (init, pending) =
            client_initiate(&client_id, node_id.public_bytes(), [0x33; 32], [0x44; 16]);
        let (resp, mut node_cipher) = node_respond(
            &node_id,
            Some(client_id.fingerprint()),
            &init,
            [0x55; 32],
            [0x66; 16],
            0x0F,
        )
        .ok()
        .unwrap();
        let (caps, mut client_cipher) = client_finish(
            &client_id,
            pending,
            Some(node_id.fingerprint()),
            &resp,
        )
        .ok()
        .unwrap();

        assert_eq!(caps, 0x0F);
        assert_eq!(client_cipher.sas_code(), node_cipher.sas_code());
        assert_eq!(client_cipher.peer_fingerprint(), node_id.fingerprint());
        assert_eq!(node_cipher.peer_fingerprint(), client_id.fingerprint());

        let mut sealed = [0u8; 128];
        let mut plain = [0u8; 128];
        let n = client_cipher.seal(b"gpio set 4 1", &mut sealed).unwrap_or(0);
        let m = node_cipher.open(&sealed[..n], &mut plain).unwrap_or(0);
        assert_eq!(&plain[..m], b"gpio set 4 1");

        // 重放同一密文帧必须被拒绝。
        assert_eq!(
            node_cipher.open(&sealed[..n], &mut plain),
            Err(CryptoError::ReplayDetected)
        );
    }

    #[test]
    fn wrong_pinned_fingerprint_is_rejected() {
        let client_id = BareKeypair::from_secret_bytes([0x11; 32]);
        let node_id = BareKeypair::from_secret_bytes([0x22; 32]);
        let wrong_id = BareKeypair::from_secret_bytes([0x99; 32]);

        let (init, _) =
            client_initiate(&client_id, node_id.public_bytes(), [0x33; 32], [0x44; 16]);
        let err = node_respond(
            &node_id,
            Some(wrong_id.fingerprint()),
            &init,
            [0x55; 32],
            [0x66; 16],
            0x0F,
        )
        .err();
        assert_eq!(err, Some(CryptoError::FingerprintMismatch));
    }
}
