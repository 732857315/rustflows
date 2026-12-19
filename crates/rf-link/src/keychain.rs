//! 系统钥匙串抽象、SAS 短认证码、配对 URI 与二维码渲染。

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::Mutex;

use qrcode::render::unicode::Dense1x2;
use qrcode::{Color, QrCode};
use sha2::{Digest, Sha256};

use crate::LinkError;
use crate::identity::Fingerprint;

const DEFAULT_SERVICE: &str = "dev.rustflows.identity";
const SAS_DOMAIN: &[u8] = b"rustflows-sas-v1";

/// 设备私钥实际落盘/存放方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStorageKind {
    /// 存放在操作系统钥匙串（macOS Keychain / Linux Secret Service）。
    Keychain,
    /// 经平台密钥封装后存放在本地文件（如 Windows DPAPI）。
    SealedFile,
    /// 以 `0o600` 权限存放在本地明文 DER 文件。
    PlainFile,
}

/// 私钥存储后端接口。
pub trait KeyStore: Send + Sync {
    /// 按账号读取私钥字节；不存在时返回 `Ok(None)`。
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, String>;
    /// 按账号写入或覆盖私钥字节。
    fn save(&self, account: &str, secret: &[u8]) -> Result<(), String>;
    /// 删除指定账号的私钥记录。
    fn delete(&self, account: &str) -> Result<(), String>;
}

/// 进程内内存密钥存储（供单元测试使用，不触发任何系统弹窗）。
#[derive(Debug, Default)]
pub struct MemoryKeyStore {
    inner: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemoryKeyStore {
    /// 创建空的内存密钥存储。
    pub fn new() -> Self {
        Self::default()
    }
}

impl KeyStore for MemoryKeyStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
        let guard = self.inner.lock().map_err(|_| "内部锁失效".to_owned())?;
        Ok(guard.get(account).cloned())
    }

    fn save(&self, account: &str, secret: &[u8]) -> Result<(), String> {
        let mut guard = self.inner.lock().map_err(|_| "内部锁失效".to_owned())?;
        guard.insert(account.to_owned(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        let mut guard = self.inner.lock().map_err(|_| "内部锁失效".to_owned())?;
        guard.remove(account);
        Ok(())
    }
}

/// 基于操作系统 CLI 的钥匙串存储（macOS `security` / Linux `secret-tool`）。
#[derive(Debug, Clone)]
pub struct OsKeyStore {
    service: String,
}

impl Default for OsKeyStore {
    fn default() -> Self {
        Self {
            service: DEFAULT_SERVICE.to_owned(),
        }
    }
}

impl OsKeyStore {
    /// 使用自定义服务名构造钥匙串存储。
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    /// 返回当前使用的服务名。
    pub fn service(&self) -> &str {
        &self.service
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keychain_disabled() -> bool {
    std::env::var_os("RUSTFLOWS_NO_KEYCHAIN").is_some_and(|v| !v.is_empty() && v != "0")
}

pub(crate) fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    let s = text.trim();
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("钥匙串中的密钥不是合法十六进制编码".to_owned());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let byte = u8::from_str_radix(&s[i..i + 2], 16)
            .map_err(|_| "钥匙串中的十六进制密钥解析失败".to_owned())?;
        out.push(byte);
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
impl KeyStore for OsKeyStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
        use std::process::{Command, Stdio};

        if keychain_disabled() {
            return Err("disabled".to_owned());
        }
        let output = Command::new("security")
            .args([
                "find-generic-password",
                "-s",
                &self.service,
                "-a",
                account,
                "-w",
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法调用 macOS security：{e}"))?;
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return decode_hex(&stdout).map(Some);
        }
        // errSecItemNotFound = 44
        if output.status.code() == Some(44) {
            return Ok(None);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("读取 macOS 钥匙串失败：{}", stderr.trim()))
    }

    fn save(&self, account: &str, secret: &[u8]) -> Result<(), String> {
        use std::process::{Command, Stdio};

        if keychain_disabled() {
            return Err("disabled".to_owned());
        }
        let hex = encode_hex_lower(secret);
        let output = Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                &self.service,
                "-a",
                account,
                "-w",
                &hex,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法调用 macOS security：{e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("写入 macOS 钥匙串失败：{}", stderr.trim()))
        }
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        use std::process::{Command, Stdio};

        if keychain_disabled() {
            return Err("disabled".to_owned());
        }
        let output = Command::new("security")
            .args(["delete-generic-password", "-s", &self.service, "-a", account])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法调用 macOS security：{e}"))?;
        if output.status.success() || output.status.code() == Some(44) {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("删除 macOS 钥匙串记录失败：{}", stderr.trim()))
        }
    }
}

#[cfg(target_os = "linux")]
impl KeyStore for OsKeyStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
        use std::process::{Command, Stdio};

        if keychain_disabled() {
            return Err("disabled".to_owned());
        }
        let output = Command::new("secret-tool")
            .args(["lookup", "service", &self.service, "account", account])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法调用 secret-tool：{e}"))?;
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.trim().is_empty() {
                return Ok(None);
            }
            return decode_hex(&stdout).map(Some);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(1) && stderr.trim().is_empty() {
            return Ok(None);
        }
        Err(format!("读取 Linux 钥匙串失败：{}", stderr.trim()))
    }

    fn save(&self, account: &str, secret: &[u8]) -> Result<(), String> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        if keychain_disabled() {
            return Err("disabled".to_owned());
        }
        let hex = encode_hex_lower(secret);
        let mut child = Command::new("secret-tool")
            .args([
                "store",
                "--label=RustFlows Identity",
                "service",
                &self.service,
                "account",
                account,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("无法启动 secret-tool：{e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(hex.as_bytes())
                .map_err(|e| format!("向 secret-tool 写入密钥失败：{e}"))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("等待 secret-tool 失败：{e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("写入 Linux 钥匙串失败：{}", stderr.trim()))
        }
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        use std::process::{Command, Stdio};

        if keychain_disabled() {
            return Err("disabled".to_owned());
        }
        let output = Command::new("secret-tool")
            .args(["clear", "service", &self.service, "account", account])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法调用 secret-tool：{e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("删除 Linux 钥匙串记录失败：{}", stderr.trim()))
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl KeyStore for OsKeyStore {
    fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, String> {
        Err("当前平台不支持 CLI 钥匙串".to_owned())
    }

    fn save(&self, _account: &str, _secret: &[u8]) -> Result<(), String> {
        Err("当前平台不支持 CLI 钥匙串".to_owned())
    }

    fn delete(&self, _account: &str) -> Result<(), String> {
        Err("当前平台不支持 CLI 钥匙串".to_owned())
    }
}

/// 256 个互不重复的简短 ASCII 词表，用于 SAS 短认证码。
const SAS_WORDS: [&str; 256] = [
    "acorn", "amber", "apple", "aspen", "atlas", "aurora", "autumn", "badge", "bamboo", "basalt",
    "beacon", "berry", "birch", "bloom", "breeze", "brook", "cactus", "canyon", "cedar", "chalk",
    "cinder", "citrus", "cliff", "cloud", "clover", "cobalt", "comet", "coral", "cosmic", "cotton",
    "crater", "creek", "crest", "crisp", "crown", "crystal", "cypress", "daisy", "dawn", "delta",
    "desert", "dingo", "drift", "dune", "dusk", "eagle", "earth", "echo", "elder", "elk", "ember",
    "falcon", "fern", "fjord", "flame", "flint", "flora", "foam", "forest", "fossil", "fox",
    "frost", "galaxy", "garden", "garnet", "glacier", "glade", "gleam", "globe", "granite",
    "grove", "harbor", "harvest", "hawk", "hazel", "heath", "heron", "honey", "horizon", "indigo",
    "iris", "island", "ivory", "jade", "jasper", "juniper", "kayak", "kelp", "kestrel", "kettle",
    "kinetic", "lagoon", "lantern", "larch", "laurel", "lava", "lemon", "lichen", "lilac", "lime",
    "linden", "lotus", "lunar", "lynx", "magma", "magnet", "mango", "maple", "marble", "marsh",
    "meadow", "melon", "mercury", "mesa", "meteor", "mica", "mint", "mist", "moon", "moss",
    "nectar", "nebula", "needle", "nettle", "nickel", "nimble", "north", "nutmeg", "oak", "oasis",
    "obsidian", "ocean", "ochre", "olive", "onyx", "opal", "orbit", "orchid", "oriole", "osprey",
    "otter", "owl", "palm", "panda", "papaya", "pebble", "pecan", "pelican", "pepper", "petal",
    "phoenix", "pine", "pixel", "planet", "plum", "polar", "pollen", "pond", "poplar", "prairie",
    "prism", "puffin", "pulse", "quartz", "quill", "radish", "rain", "rapid", "raven", "reef",
    "ridge", "ripple", "river", "robin", "rocket", "rose", "ruby", "saffron", "sage", "salmon",
    "sand", "sapphire", "saturn", "scarlet", "sequoia", "shadow", "shell", "sierra", "silk",
    "silver", "sky", "slate", "snow", "solar", "sorrel", "south", "spark", "sparrow", "spice",
    "spruce", "star", "steam", "steel", "stellar", "stone", "storm", "stream", "summit", "sun",
    "swift", "sycamore", "talon", "tempo", "thistle", "thunder", "thyme", "tidal", "tiger",
    "timber", "topaz", "torch", "trail", "tulip", "tundra", "turtle", "twilight", "umber",
    "urchin", "valley", "velvet", "zenith", "zephyr", "violet", "walnut", "wave", "west", "willow",
    "wind", "winter", "wisp", "wolf", "wren", "yarrow", "yellow", "yew", "yucca", "zebra", "zinc",
    "zinnia", "zircon", "anchor", "anvil", "arch", "arrow", "alcove", "alpine",
];

/// 短认证码（6 位十进制数字 + 4 个词表单词），用于首次配对人工核对。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SasCode {
    /// 形如 `"123 456"` 的 6 位分组数字。
    pub digits: String,
    /// 4 个简短英文单词。
    pub words: [&'static str; 4],
}

impl fmt::Display for SasCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} · {} {} {} {}",
            self.digits, self.words[0], self.words[1], self.words[2], self.words[3]
        )
    }
}

/// 由双方公钥指纹计算对称 SAS 短认证码（`sas_code(a, b) == sas_code(b, a)`）。
pub fn sas_code(a: Fingerprint, b: Fingerprint) -> SasCode {
    let (first, second) = if a.as_bytes() <= b.as_bytes() {
        (a.as_bytes(), b.as_bytes())
    } else {
        (b.as_bytes(), a.as_bytes())
    };
    let mut hasher = Sha256::new();
    hasher.update(SAS_DOMAIN);
    hasher.update(first);
    hasher.update(second);
    let digest: [u8; 32] = hasher.finalize().into();

    let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    let digits = format!("{:03} {:03}", num / 1000, num % 1000);
    let words = [
        SAS_WORDS[usize::from(digest[4])],
        SAS_WORDS[usize::from(digest[5])],
        SAS_WORDS[usize::from(digest[6])],
        SAS_WORDS[usize::from(digest[7])],
    ];
    SasCode { digits, words }
}

/// 将文本渲染为适合终端显示的 Unicode 紧凑二维码（带静区）。
pub fn render_qr_unicode(text: &str) -> Result<String, LinkError> {
    let code = QrCode::new(text.as_bytes())
        .map_err(|e| LinkError::Identity(format!("无法生成二维码：{e}")))?;
    Ok(code.render::<Dense1x2>().quiet_zone(true).build())
}

/// 返回二维码边长与按行优先排列的深色模块布尔矩阵。
pub fn qr_matrix(text: &str) -> Result<(usize, Vec<bool>), LinkError> {
    let code = QrCode::new(text.as_bytes())
        .map_err(|e| LinkError::Identity(format!("无法生成二维码：{e}")))?;
    let width = code.width();
    let modules = code
        .into_colors()
        .into_iter()
        .map(|c| c == Color::Dark)
        .collect();
    Ok((width, modules))
}

/// 构造设备配对 URI（`rustflows://pair?fp=<64hex>`，可选附带 `&addr=<a1>,<a2>`）。
pub fn pairing_uri(fp: Fingerprint, addrs: &[String]) -> String {
    let hex = encode_hex_lower(fp.as_bytes());
    let non_empty: Vec<&str> = addrs
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.is_empty() {
        format!("rustflows://pair?fp={hex}")
    } else {
        format!("rustflows://pair?fp={hex}&addr={}", non_empty.join(","))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn memory_key_store_crud() {
        let store = MemoryKeyStore::new();
        assert_eq!(store.load("dev").unwrap(), None);
        store.save("dev", b"secret-1").unwrap();
        assert_eq!(store.load("dev").unwrap(), Some(b"secret-1".to_vec()));
        store.save("dev", b"secret-2").unwrap();
        assert_eq!(store.load("dev").unwrap(), Some(b"secret-2".to_vec()));
        store.delete("dev").unwrap();
        assert_eq!(store.load("dev").unwrap(), None);
    }

    #[test]
    fn hex_roundtrip() {
        let raw = [0x00u8, 0x0f, 0xab, 0xff, 0x12];
        let hex = encode_hex_lower(&raw);
        assert_eq!(hex, "000fabff12");
        assert_eq!(decode_hex(&hex).unwrap(), raw);
        assert!(decode_hex("abc").is_err());
        assert!(decode_hex("zzzz").is_err());
    }

    #[test]
    fn sas_wordlist_is_256_unique_short_ascii() {
        assert_eq!(SAS_WORDS.len(), 256);
        let mut seen = HashSet::new();
        for word in SAS_WORDS {
            assert!(!word.is_empty() && word.len() <= 8, "word length: {word}");
            assert!(
                word.bytes().all(|b| b.is_ascii_lowercase()),
                "non-lowercase ascii: {word}"
            );
            assert!(seen.insert(word), "duplicate SAS word: {word}");
        }
    }

    #[test]
    fn sas_code_is_symmetric_and_formatted() {
        let a = Fingerprint::from_bytes([0x11u8; 32]);
        let b = Fingerprint::from_bytes([0x22u8; 32]);
        let c = Fingerprint::from_bytes([0x33u8; 32]);
        let ab = sas_code(a, b);
        let ba = sas_code(b, a);
        let ac = sas_code(a, c);
        assert_eq!(ab, ba);
        assert_ne!(ab, ac);
        assert_eq!(ab.digits.len(), 7);
        assert_eq!(&ab.digits[3..4], " ");
        let shown = ab.to_string();
        assert!(shown.starts_with(&ab.digits));
        assert!(shown.contains(" · "));
    }

    #[test]
    fn qr_and_pairing_uri() {
        let fp = Fingerprint::from_bytes([0xABu8; 32]);
        let uri_bare = pairing_uri(fp, &[]);
        assert_eq!(uri_bare, format!("rustflows://pair?fp={}", "ab".repeat(32)));

        let uri = pairing_uri(
            fp,
            &[
                "192.168.1.10:19450".to_owned(),
                " ".to_owned(),
                "[::1]:19450".to_owned(),
            ],
        );
        assert!(uri.starts_with(&uri_bare));
        assert!(uri.ends_with("&addr=192.168.1.10:19450,[::1]:19450"));

        let (width, matrix) = qr_matrix(&uri).unwrap();
        assert!(width >= 21);
        assert_eq!(matrix.len(), width * width);
        assert!(matrix.iter().any(|&m| m));

        let rendered = render_qr_unicode(&uri).unwrap();
        assert!(!rendered.is_empty());
        assert!(rendered.lines().count() >= 10);
    }

    #[test]
    fn os_key_store_default_service() {
        let store = OsKeyStore::default();
        assert_eq!(store.service(), "dev.rustflows.identity");
        let custom = OsKeyStore::new("dev.rustflows.test");
        assert_eq!(custom.service(), "dev.rustflows.test");
    }
}
