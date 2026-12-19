//! 设备身份与公钥指纹。

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::LinkError;
use crate::keychain::{KeyStorageKind, KeyStore, encode_hex_lower};

/// 证书中使用的固定名称（不用于信任判断，信任只看公钥指纹）。
pub(crate) const DEVICE_NAME: &str = "rustflows.device";

const CERT_FILE: &str = "device.cert.der";
const KEY_FILE: &str = "device.key.der";
const SEALED_KEY_FILE: &str = "device.key.sealed";

/// 公钥指纹：证书 SubjectPublicKeyInfo 的 SHA-256。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// 从原始字节构造。
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// 原始字节。
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 计算证书的公钥指纹。
    pub fn of_certificate(cert: &CertificateDer<'_>) -> Result<Self, LinkError> {
        let parsed = webpki::EndEntityCert::try_from(cert)
            .map_err(|e| LinkError::Identity(format!("证书无法解析：{e:?}")))?;
        let spki = parsed.subject_public_key_info();
        Ok(Self(Sha256::digest(spki.as_ref()).into()))
    }

    /// 解析用户输入：64 个十六进制字符，可含空格、短横线或冒号，不区分大小写。
    pub fn parse(text: &str) -> Result<Self, LinkError> {
        let hex: String = text
            .chars()
            .filter(|c| !matches!(c, ' ' | '-' | ':' | '\t' | '\n'))
            .collect();
        if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(LinkError::Identity(
                "指纹应为 64 个十六进制字符（可分组）".to_owned(),
            ));
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| LinkError::Identity("指纹格式不正确".to_owned()))?;
        }
        Ok(Self(out))
    }
}

/// 显示为 16 组、每组 4 个大写十六进制字符。
impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, pair) in self.0.chunks(2).enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write!(f, "{:02X}{:02X}", pair[0], pair[1])?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// 本机设备身份：自签名证书与私钥。
pub struct Identity {
    pub(crate) cert: CertificateDer<'static>,
    pub(crate) key: PrivatePkcs8KeyDer<'static>,
    fingerprint: Fingerprint,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// 生成新的 ECDSA P-256 身份（只在内存中）。
    pub fn generate() -> Result<Self, LinkError> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .map_err(|e| LinkError::Identity(format!("无法生成密钥：{e}")))?;
        let params = rcgen::CertificateParams::new(vec![DEVICE_NAME.to_owned()])
            .map_err(|e| LinkError::Identity(format!("证书参数错误：{e}")))?;
        let cert = params
            .self_signed(&key)
            .map_err(|e| LinkError::Identity(format!("无法生成证书：{e}")))?;
        Self::from_der(cert.der().to_vec(), key.serialize_der())
    }

    fn from_der(cert: Vec<u8>, key: Vec<u8>) -> Result<Self, LinkError> {
        let cert = CertificateDer::from(cert);
        let fingerprint = Fingerprint::of_certificate(&cert)?;
        Ok(Self {
            cert,
            key: PrivatePkcs8KeyDer::from(key),
            fingerprint,
        })
    }

    /// 从目录读取身份；不存在时生成并保存。私钥文件权限为仅本用户可读写。
    pub fn load_or_create(dir: &Path) -> Result<Self, LinkError> {
        let cert_path = dir.join("device.cert.der");
        let key_path = dir.join("device.key.der");
        if cert_path.is_file() && key_path.is_file() {
            let cert = fs::read(&cert_path)?;
            let key = fs::read(&key_path)?;
            return Self::from_der(cert, key);
        }
        let identity = Self::generate()?;
        fs::create_dir_all(dir)?;
        write_private(&key_path, identity.key.secret_pkcs8_der())?;
        fs::write(&cert_path, identity.cert.as_ref())?;
        Ok(identity)
    }

    /// 优先通过 [`KeyStore`]（如系统钥匙串）读取或保存私钥；若存在旧版明文私钥则尝试自动迁移并在回读校验后删除明文；
    /// 钥匙串不可用时回退到 `0o600` 明文 `device.key.der`。
    pub fn load_or_create_with_store(
        dir: &Path,
        account: &str,
        store: &dyn KeyStore,
    ) -> Result<(Self, KeyStorageKind), LinkError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        if cert_path.is_file() {
            if let Ok(Some(key)) = store.load(account) {
                let cert = fs::read(&cert_path)?;
                return Ok((Self::from_der(cert, key)?, KeyStorageKind::Keychain));
            }
            if key_path.is_file() {
                let cert = fs::read(&cert_path)?;
                let key = fs::read(&key_path)?;
                let identity = Self::from_der(cert, key.clone())?;
                if save_and_verify_store(store, account, &key) {
                    let _ = fs::remove_file(&key_path);
                    return Ok((identity, KeyStorageKind::Keychain));
                }
                return Ok((identity, KeyStorageKind::PlainFile));
            }
        }
        let identity = Self::generate()?;
        fs::create_dir_all(dir)?;
        let secret = identity.key.secret_pkcs8_der();
        if save_and_verify_store(store, account, secret) {
            fs::write(&cert_path, identity.cert.as_ref())?;
            let _ = fs::remove_file(&key_path);
            Ok((identity, KeyStorageKind::Keychain))
        } else {
            write_private(&key_path, secret)?;
            fs::write(&cert_path, identity.cert.as_ref())?;
            Ok((identity, KeyStorageKind::PlainFile))
        }
    }

    /// 优先通过调用方提供的封装/解封回调（如 Windows DPAPI）将私钥存于 `device.key.sealed`；
    /// 若存在旧版明文私钥且封装回读校验成功则自动迁移并删除明文；封装不可用时回退到 `0o600` `device.key.der`。
    pub fn load_or_create_with_seal(
        dir: &Path,
        seal: impl Fn(&[u8]) -> Option<Vec<u8>>,
        unseal: impl Fn(&[u8]) -> Option<Vec<u8>>,
    ) -> Result<(Self, KeyStorageKind), LinkError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        let sealed_path = dir.join(SEALED_KEY_FILE);
        if cert_path.is_file() {
            if sealed_path.is_file() {
                let sealed = fs::read(&sealed_path)?;
                if let Some(key) = unseal(&sealed) {
                    let cert = fs::read(&cert_path)?;
                    return Ok((Self::from_der(cert, key)?, KeyStorageKind::SealedFile));
                }
                if !key_path.is_file() {
                    return Err(LinkError::Identity("无法解封已保存的设备私钥".to_owned()));
                }
            }
            if key_path.is_file() {
                let cert = fs::read(&cert_path)?;
                let key = fs::read(&key_path)?;
                let identity = Self::from_der(cert, key.clone())?;
                if let Some(sealed) = seal(&key)
                    && unseal(&sealed).as_deref() == Some(key.as_slice())
                    && write_private(&sealed_path, &sealed).is_ok()
                {
                    let _ = fs::remove_file(&key_path);
                    return Ok((identity, KeyStorageKind::SealedFile));
                }
                return Ok((identity, KeyStorageKind::PlainFile));
            }
        }
        let identity = Self::generate()?;
        fs::create_dir_all(dir)?;
        let secret = identity.key.secret_pkcs8_der();
        if let Some(sealed) = seal(secret)
            && unseal(&sealed).as_deref() == Some(secret)
        {
            write_private(&sealed_path, &sealed)?;
            fs::write(&cert_path, identity.cert.as_ref())?;
            let _ = fs::remove_file(&key_path);
            Ok((identity, KeyStorageKind::SealedFile))
        } else {
            write_private(&key_path, secret)?;
            fs::write(&cert_path, identity.cert.as_ref())?;
            Ok((identity, KeyStorageKind::PlainFile))
        }
    }

    /// 轮换目录中的设备身份，返回新身份与旧公钥指纹（若此前存在证书）。
    pub fn rotate(dir: &Path) -> Result<(Self, Option<Fingerprint>), LinkError> {
        Self::rotate_with_store(dir, "", None)
    }

    /// 轮换设备身份并优先将新私钥写入 `store`；若未提供或写入失败则落盘到 `0o600` `device.key.der`，
    /// 同时清理被取代的旧私钥文件。
    pub fn rotate_with_store(
        dir: &Path,
        account: &str,
        store: Option<&dyn KeyStore>,
    ) -> Result<(Self, Option<Fingerprint>), LinkError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        let sealed_path = dir.join(SEALED_KEY_FILE);
        let old_fp = if cert_path.is_file() {
            fs::read(&cert_path)
                .ok()
                .and_then(|bytes| Fingerprint::of_certificate(&CertificateDer::from(bytes)).ok())
        } else {
            None
        };
        let identity = Self::generate()?;
        fs::create_dir_all(dir)?;
        let secret = identity.key.secret_pkcs8_der();
        let stored_in_keychain = store.is_some_and(|s| save_and_verify_store(s, account, secret));
        if stored_in_keychain {
            fs::write(&cert_path, identity.cert.as_ref())?;
            let _ = fs::remove_file(&key_path);
            let _ = fs::remove_file(&sealed_path);
        } else {
            write_private(&key_path, secret)?;
            fs::write(&cert_path, identity.cert.as_ref())?;
            let _ = fs::remove_file(&sealed_path);
        }
        Ok((identity, old_fp))
    }

    /// 本机公钥指纹。
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// 本机公钥指纹的 64 位小写十六进制字符串。
    pub fn fingerprint_hex(&self) -> String {
        encode_hex_lower(self.fingerprint.as_bytes())
    }

    pub(crate) fn key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }
}

fn save_and_verify_store(store: &dyn KeyStore, account: &str, secret: &[u8]) -> bool {
    if store.save(account, secret).is_err() {
        return false;
    }
    store.load(account).ok().flatten().as_deref() == Some(secret)
}

fn write_private(path: &PathBuf, data: &[u8]) -> Result<(), LinkError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_roundtrip_and_parse() {
        let id = Identity::generate().unwrap();
        let fp = id.fingerprint();
        let shown = fp.to_string();
        assert_eq!(shown.split(' ').count(), 16);
        assert_eq!(Fingerprint::parse(&shown).unwrap(), fp);
        assert_eq!(
            Fingerprint::parse(&shown.to_lowercase().replace(' ', ":")).unwrap(),
            fp
        );
        assert!(Fingerprint::parse("1234").is_err());
        assert!(Fingerprint::parse(&"Z".repeat(64)).is_err());
    }

    #[test]
    fn identity_persists() {
        let dir = std::env::temp_dir().join(format!("rf-link-id-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = Identity::load_or_create(&dir).unwrap();
        let b = Identity::load_or_create(&dir).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("device.key.der"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    struct FailingKeyStore;

    impl KeyStore for FailingKeyStore {
        fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, String> {
            Err("unavailable".to_owned())
        }

        fn save(&self, _account: &str, _secret: &[u8]) -> Result<(), String> {
            Err("unavailable".to_owned())
        }

        fn delete(&self, _account: &str) -> Result<(), String> {
            Err("unavailable".to_owned())
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rf-link-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn identity_store_create_reload_migrate_and_fallback() {
        use crate::keychain::MemoryKeyStore;

        // 1. 直接创建并从 MemoryKeyStore 重载（不落明文私钥文件）
        let dir = temp_dir("store-new");
        let store = MemoryKeyStore::new();
        let (a, kind_a) = Identity::load_or_create_with_store(&dir, "acct", &store).unwrap();
        assert_eq!(kind_a, KeyStorageKind::Keychain);
        assert!(!dir.join(KEY_FILE).exists());
        assert_eq!(a.fingerprint_hex().len(), 64);
        assert!(a.fingerprint_hex().bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));

        let (b, kind_b) = Identity::load_or_create_with_store(&dir, "acct", &store).unwrap();
        assert_eq!(kind_b, KeyStorageKind::Keychain);
        assert_eq!(a.fingerprint(), b.fingerprint());
        let _ = fs::remove_dir_all(&dir);

        // 2. 从明文迁移到 MemoryKeyStore 并删除明文文件
        let dir = temp_dir("store-migrate");
        let orig = Identity::load_or_create(&dir).unwrap();
        assert!(dir.join(KEY_FILE).is_file());
        let store = MemoryKeyStore::new();
        let (migrated, kind) = Identity::load_or_create_with_store(&dir, "acct", &store).unwrap();
        assert_eq!(kind, KeyStorageKind::Keychain);
        assert_eq!(migrated.fingerprint(), orig.fingerprint());
        assert!(!dir.join(KEY_FILE).exists());
        let _ = fs::remove_dir_all(&dir);

        // 3. 钥匙串不可用时回退明文文件
        let dir = temp_dir("store-fallback");
        let (fb, kind) =
            Identity::load_or_create_with_store(&dir, "acct", &FailingKeyStore).unwrap();
        assert_eq!(kind, KeyStorageKind::PlainFile);
        assert!(dir.join(KEY_FILE).is_file());
        let (fb2, kind2) =
            Identity::load_or_create_with_store(&dir, "acct", &FailingKeyStore).unwrap();
        assert_eq!(kind2, KeyStorageKind::PlainFile);
        assert_eq!(fb.fingerprint(), fb2.fingerprint());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_seal_and_rotate() {
        use crate::keychain::MemoryKeyStore;

        let xor_seal = |data: &[u8]| -> Option<Vec<u8>> {
            Some(data.iter().map(|b| b ^ 0xA5).collect())
        };
        let no_seal = |_: &[u8]| -> Option<Vec<u8>> { None };

        // 创建明文后迁移至 sealed
        let dir = temp_dir("seal-migrate");
        let orig = Identity::load_or_create(&dir).unwrap();
        let (sealed_id, kind) = Identity::load_or_create_with_seal(&dir, xor_seal, xor_seal).unwrap();
        assert_eq!(kind, KeyStorageKind::SealedFile);
        assert_eq!(sealed_id.fingerprint(), orig.fingerprint());
        assert!(dir.join(SEALED_KEY_FILE).is_file());
        assert!(!dir.join(KEY_FILE).exists());

        // 解封重载
        let (reloaded, kind2) =
            Identity::load_or_create_with_seal(&dir, xor_seal, xor_seal).unwrap();
        assert_eq!(kind2, KeyStorageKind::SealedFile);
        assert_eq!(reloaded.fingerprint(), orig.fingerprint());

        // 无法解封且无明文时报错，不静默覆盖
        assert!(Identity::load_or_create_with_seal(&dir, no_seal, no_seal).is_err());

        // 轮换身份（落盘明文并清理旧 sealed 文件）
        let (rotated, old_fp) = Identity::rotate(&dir).unwrap();
        assert_eq!(old_fp, Some(orig.fingerprint()));
        assert_ne!(rotated.fingerprint(), orig.fingerprint());
        assert!(dir.join(KEY_FILE).is_file());
        assert!(!dir.join(SEALED_KEY_FILE).exists());

        // 轮换身份至 store（清理旧明文文件）
        let store = MemoryKeyStore::new();
        let (rotated2, old_fp2) =
            Identity::rotate_with_store(&dir, "acct", Some(&store)).unwrap();
        assert_eq!(old_fp2, Some(rotated.fingerprint()));
        assert_ne!(rotated2.fingerprint(), rotated.fingerprint());
        assert!(!dir.join(KEY_FILE).exists());
        let (loaded2, kind3) = Identity::load_or_create_with_store(&dir, "acct", &store).unwrap();
        assert_eq!(kind3, KeyStorageKind::Keychain);
        assert_eq!(loaded2.fingerprint(), rotated2.fingerprint());
        let _ = fs::remove_dir_all(&dir);

        // 无 seal 能力时新建直接落盘明文
        let dir = temp_dir("seal-fallback");
        let (_, kind) = Identity::load_or_create_with_seal(&dir, no_seal, no_seal).unwrap();
        assert_eq!(kind, KeyStorageKind::PlainFile);
        assert!(dir.join(KEY_FILE).is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
