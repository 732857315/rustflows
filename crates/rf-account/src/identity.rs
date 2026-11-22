use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

const MAX_KEY_MATERIAL: usize = 256;
const FINGERPRINT_BYTES: usize = 32;
const FINGERPRINT_HEX_LEN: usize = FINGERPRINT_BYTES * 2;
const HEX: &[u8; 16] = b"0123456789abcdef";

const SENSITIVE_MARKERS: &[&[u8]] = &[
    b"PRIVATE KEY",
    b"BEGIN RSA PRIVATE KEY",
    b"BEGIN EC PRIVATE KEY",
    b"BEGIN OPENSSH PRIVATE KEY",
    b"OPENSSH PRIVATE KEY",
    b"BEGIN PGP PRIVATE KEY",
    b"ghp_",
    b"gho_",
    b"ghu_",
    b"ghs_",
    b"github_pat_",
    b"glpat-",
    b"gitee_",
    b"access_token",
    b"client_secret",
    b"authorization:",
    b"bearer ",
];

pub(crate) fn contains_sensitive_marker(bytes: &[u8]) -> bool {
    SENSITIVE_MARKERS
        .iter()
        .any(|marker| contains_ascii_ignore_case(bytes, marker))
}

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeyAlgorithm {
    Ed25519,
    EcdsaP256,
    Sm2,
}

impl KeyAlgorithm {
    pub const ALL: [KeyAlgorithm; 3] = [
        KeyAlgorithm::Ed25519,
        KeyAlgorithm::EcdsaP256,
        KeyAlgorithm::Sm2,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            KeyAlgorithm::Ed25519 => "ed25519",
            KeyAlgorithm::EcdsaP256 => "p256",
            KeyAlgorithm::Sm2 => "sm2",
        }
    }

    pub const fn code(self) -> u8 {
        match self {
            KeyAlgorithm::Ed25519 => 1,
            KeyAlgorithm::EcdsaP256 => 2,
            KeyAlgorithm::Sm2 => 3,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "ed25519" => Some(KeyAlgorithm::Ed25519),
            "p256" => Some(KeyAlgorithm::EcdsaP256),
            "sm2" => Some(KeyAlgorithm::Sm2),
            _ => None,
        }
    }
}

impl fmt::Display for KeyAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidPublicIdentity {
    #[error("public key material must contain between 1 and {MAX_KEY_MATERIAL} bytes")]
    InvalidLength,
    #[error("public key material contains a sensitive credential marker")]
    SensitiveMaterial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint([u8; FINGERPRINT_BYTES]);

impl Fingerprint {
    pub const fn from_bytes(bytes: [u8; FINGERPRINT_BYTES]) -> Self {
        Fingerprint(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; FINGERPRINT_BYTES] {
        &self.0
    }

    pub fn parse(text: &str) -> Result<Self, InvalidFingerprint> {
        if text.len() != FINGERPRINT_HEX_LEN {
            return Err(InvalidFingerprint);
        }
        let bytes = text.as_bytes();
        let mut output = [0u8; FINGERPRINT_BYTES];
        for (index, pair) in bytes.chunks_exact(2).enumerate() {
            let high = hex_value(pair[0]).ok_or(InvalidFingerprint)?;
            let low = hex_value(pair[1]).ok_or(InvalidFingerprint)?;
            output[index] = (high << 4) | low;
        }
        Ok(Fingerprint(output))
    }

    pub fn to_hex(self) -> String {
        encode_hex(&self.0)
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Fingerprint {
    type Err = InvalidFingerprint;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid fingerprint")]
pub struct InvalidFingerprint;

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicIdentity {
    algorithm: KeyAlgorithm,
    key_material: Vec<u8>,
    fingerprint: Fingerprint,
}

impl PublicIdentity {
    pub fn new(
        algorithm: KeyAlgorithm,
        key_material: Vec<u8>,
    ) -> Result<Self, InvalidPublicIdentity> {
        if key_material.is_empty() || key_material.len() > MAX_KEY_MATERIAL {
            return Err(InvalidPublicIdentity::InvalidLength);
        }
        if contains_sensitive_marker(&key_material) {
            return Err(InvalidPublicIdentity::SensitiveMaterial);
        }
        let fingerprint = fingerprint(algorithm, &key_material);
        Ok(PublicIdentity {
            algorithm,
            key_material,
            fingerprint,
        })
    }

    pub fn from_slice(
        algorithm: KeyAlgorithm,
        key_material: &[u8],
    ) -> Result<Self, InvalidPublicIdentity> {
        Self::new(algorithm, key_material.to_vec())
    }

    pub const fn algorithm(&self) -> KeyAlgorithm {
        self.algorithm
    }

    pub fn key_material(&self) -> &[u8] {
        &self.key_material
    }

    pub const fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    pub fn matches(&self, other: &PublicIdentity) -> bool {
        self == other
    }
}

fn fingerprint(algorithm: KeyAlgorithm, key_material: &[u8]) -> Fingerprint {
    let mut hasher = Sha256::new();
    hasher.update(b"rustflows-public-identity-v1");
    hasher.update([algorithm.code()]);
    hasher.update((key_material.len() as u64).to_be_bytes());
    hasher.update(key_material);
    let digest = hasher.finalize();
    let mut bytes = [0u8; FINGERPRINT_BYTES];
    bytes.copy_from_slice(&digest);
    Fingerprint(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_deterministic_and_algorithm_bound() {
        let first = PublicIdentity::new(KeyAlgorithm::Ed25519, vec![1, 2, 3]).unwrap();
        let second = PublicIdentity::from_slice(KeyAlgorithm::Ed25519, &[1, 2, 3]).unwrap();
        let other = PublicIdentity::new(KeyAlgorithm::Sm2, vec![1, 2, 3]).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_ne!(first.fingerprint(), other.fingerprint());
        assert_eq!(first.fingerprint().to_hex().len(), 64);
        assert_eq!(
            Fingerprint::parse(&first.fingerprint().to_hex()).unwrap(),
            first.fingerprint()
        );
    }

    #[test]
    fn private_key_material_is_rejected() {
        assert_eq!(
            PublicIdentity::new(
                KeyAlgorithm::Ed25519,
                b"-----BEGIN PRIVATE KEY-----".to_vec()
            )
            .unwrap_err(),
            InvalidPublicIdentity::SensitiveMaterial
        );
        assert_eq!(
            PublicIdentity::new(KeyAlgorithm::Ed25519, Vec::new()).unwrap_err(),
            InvalidPublicIdentity::InvalidLength
        );
        assert_eq!(
            PublicIdentity::new(KeyAlgorithm::Ed25519, vec![0; MAX_KEY_MATERIAL + 1]).unwrap_err(),
            InvalidPublicIdentity::InvalidLength
        );
    }

    #[test]
    fn malformed_fingerprints_are_rejected() {
        assert!(Fingerprint::parse("ab").is_err());
        assert!(Fingerprint::parse(&"g".repeat(64)).is_err());
        assert!(Fingerprint::parse(&"A".repeat(64)).is_ok());
    }
}
