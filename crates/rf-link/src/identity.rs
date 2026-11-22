//! 设备身份与公钥指纹。

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::LinkError;

/// 证书中使用的固定名称（不用于信任判断，信任只看公钥指纹）。
pub(crate) const DEVICE_NAME: &str = "rustflows.device";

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

    /// 本机公钥指纹。
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    pub(crate) fn key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(self.key.clone_key())
    }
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
}
