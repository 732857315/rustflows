//! GitHub Releases 版本检查与安全下载更新（零新增依赖，复用 rustls + ureq + sha2）。
//!
//! - 默认检查 `732857315/rustflows` 的最新 Release（可通过 `RUSTFLOWS_UPDATE_REPO` 覆盖为 Fork 仓库）；
//! - 严格校验下载域名白名单（仅限 GitHub 官方发布域名）与 256 MiB 大小上限；
//! - 若 Release 附带 `SHA256SUMS` / `checksums.txt`，下载完成后自动校验 SHA-256，校验失败立即删除文件。

use std::cmp::Ordering;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rf_platform::PlatformBackend;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// 默认 GitHub 仓库（`owner/repo`）。
pub(crate) const DEFAULT_REPO: &str = "732857315/rustflows";

/// 单文件下载体积上限（256 MiB），防止恶意响应写满磁盘。
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

/// 当前编译的语义化版本。
pub(crate) const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 解析出的语义化版本号（支持 `v0.1.0`、`0.2.0-beta.1`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SemVer {
    pub(crate) major: u64,
    pub(crate) minor: u64,
    pub(crate) patch: u64,
    /// 预发布标识为空表示正式版，按 SemVer 规则正式版大于同编号预发布版。
    pub(crate) pre: Option<String>,
}

impl SemVer {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim().strip_prefix('v').or_else(|| raw.trim().strip_prefix('V')).unwrap_or(raw.trim());
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p.split('+').next().unwrap_or(p).to_owned())),
            None => (s.split('+').next().unwrap_or(s), None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        Some(Self {
            major,
            minor,
            patch,
            pre: pre.filter(|p| !p.is_empty()),
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.pre {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

/// Release 中匹配当前平台的下载资产。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseAsset {
    pub(crate) name: String,
    pub(crate) download_url: String,
    pub(crate) size: u64,
}

/// GitHub Release 信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseInfo {
    pub(crate) tag: String,
    pub(crate) version: SemVer,
    pub(crate) title: String,
    pub(crate) notes: String,
    pub(crate) html_url: String,
    pub(crate) published_at: String,
    pub(crate) asset: Option<ReleaseAsset>,
    /// 由 GitHub 官方接口（资产 `digest` 字段）或官方 `SHA256SUMS` 给出的可信 SHA-256，
    /// 有它时才允许经镜像加速下载（下载后强制比对，镜像无法篡改内容）。
    pub(crate) asset_sha256: Option<String>,
    pub(crate) checksums_url: Option<String>,
}

/// 检查更新结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CheckOutcome {
    /// 当前版本与最新正式版完全一致。
    UpToDate { current: String, latest: String },
    /// 当前版本高于最新正式版（本地开发构建或预发布超前版本）。
    Ahead { current: String, latest: String },
    /// 发现更新版本。
    Available(Box<ReleaseInfo>),
    /// 仓库尚未发布任何 Release（404），视为当前开发版正常状态。
    NoReleaseYet { current: String, repo: String },
}

/// 下载并校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DownloadResult {
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
    pub(crate) verified_against_checksums: bool,
}

/// 读取当前配置的 GitHub 仓库（校验格式为 `owner/repo`）。
pub(crate) fn configured_repo() -> String {
    if let Ok(raw) = std::env::var("RUSTFLOWS_UPDATE_REPO") {
        let trimmed = raw.trim();
        if is_valid_repo(trimmed) {
            return trimmed.to_owned();
        }
    }
    DEFAULT_REPO.to_owned()
}

fn is_valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && !name.contains('/')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_allowed_github_url(url: &str) -> bool {
    url.starts_with("https://github.com/")
        || url.starts_with("https://api.github.com/")
        || url.starts_with("https://objects.githubusercontent.com/")
        || url.starts_with("https://release-assets.githubusercontent.com/")
}

fn http_agent_with_redirects(timeout_secs: u64, max_redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .proxy(ureq::Proxy::try_from_env())
        .http_status_as_error(false)
        .max_redirects(max_redirects)
        .user_agent(format!("RustFlows/{CURRENT_VERSION}"))
        .build()
        .into()
}

/// 带短暂重试的 GET 请求，缓解本地代理/网络偶发 EOF 或 TLS 握手中断。
fn http_get_with_retry(
    url: &str,
    timeout_secs: u64,
    github_api: bool,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    http_get_with_retry_redirects(url, timeout_secs, github_api, 10)
}

fn http_get_with_retry_redirects(
    url: &str,
    timeout_secs: u64,
    github_api: bool,
    max_redirects: u32,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut last_err = String::new();
    let token = if github_api {
        std::env::var("GH_TOKEN")
            .ok()
            .or_else(|| std::env::var("GITHUB_TOKEN").ok())
            .filter(|t| !t.trim().is_empty())
    } else {
        None
    };
    for attempt in 0..3u8 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(600 * u64::from(attempt)));
        }
        let agent = http_agent_with_redirects(timeout_secs, max_redirects);
        let mut req = agent.get(url);
        if github_api {
            req = req
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(tok) = &token {
                req = req.header("Authorization", &format!("Bearer {}", tok.trim()));
            }
        }
        match req.call() {
            Ok(resp) => return Ok(resp),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

/// 免 GitHub API 限流兜底：直接通过 `github.com/{repo}/releases/latest` 的 302 跳转解析最新标签，
/// 并从该版本的 `SHA256SUMS` 还原完整资产列表（共享代理出口 IP 匿名限流时同样 100% 可用）。
fn check_latest_via_web_redirect(repo: &str, current: &str) -> Result<CheckOutcome, String> {
    let latest_url = format!("https://github.com/{repo}/releases/latest");
    let resp = http_get_with_retry_redirects(&latest_url, 15, false, 0)
        .map_err(|e| format!("无法连接 GitHub：{e}"))?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Ok(CheckOutcome::NoReleaseYet {
            current: current.to_owned(),
            repo: repo.to_owned(),
        });
    }
    let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
        return Err(format!("GitHub 最新版本页未返回跳转（HTTP {status}）"));
    };
    let Some((_, raw_tag)) = loc.rsplit_once("/releases/tag/") else {
        return Ok(CheckOutcome::NoReleaseYet {
            current: current.to_owned(),
            repo: repo.to_owned(),
        });
    };
    let tag = raw_tag
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_tag)
        .trim()
        .to_owned();
    let latest_ver = SemVer::parse(&tag).ok_or_else(|| format!("无法解析版本号：{tag}"))?;
    let cur_ver = SemVer::parse(current).unwrap_or(SemVer {
        major: 0,
        minor: 0,
        patch: 0,
        pre: None,
    });
    match cur_ver.cmp(&latest_ver) {
        Ordering::Equal => {
            return Ok(CheckOutcome::UpToDate {
                current: current.to_owned(),
                latest: tag,
            });
        }
        Ordering::Greater => {
            return Ok(CheckOutcome::Ahead {
                current: current.to_owned(),
                latest: tag,
            });
        }
        Ordering::Less => {}
    }

    let sums_url = format!("https://github.com/{repo}/releases/download/{tag}/SHA256SUMS");
    let mut raw_assets = Vec::new();
    let mut checksums_url = None;
    let mut sums_text = String::new();
    if let Ok(mut r) = http_get_with_retry(&sums_url, 20, false)
        && r.status().as_u16() == 200
        && let Ok(text) = r.body_mut().read_to_string()
    {
        checksums_url = Some(sums_url);
        raw_assets = assets_from_sha256sums(&text, repo, &tag);
        sums_text = text;
    }
    let is_headset = rf_platform::device_profile().form == rf_platform::FormFactor::Headset;
    let asset = pick_platform_asset_for(
        &raw_assets,
        std::env::consts::OS,
        std::env::consts::ARCH,
        is_headset,
    );
    let asset_sha256 = asset
        .as_ref()
        .and_then(|a| find_expected_sha256(&sums_text, &a.name));
    Ok(CheckOutcome::Available(Box::new(ReleaseInfo {
        title: format!("RustFlows {tag}"),
        notes: String::new(),
        html_url: format!("https://github.com/{repo}/releases/tag/{tag}"),
        published_at: String::new(),
        tag,
        version: latest_ver,
        asset,
        asset_sha256,
        checksums_url,
    })))
}

fn assets_from_sha256sums(sums_text: &str, repo: &str, tag: &str) -> Vec<ReleaseAsset> {
    let mut out = Vec::new();
    for line in sums_text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let clean = raw_name.trim_start_matches('*').trim_start_matches("./");
        let Some(name) = sanitize_filename(clean) else {
            continue;
        };
        out.push(ReleaseAsset {
            download_url: format!("https://github.com/{repo}/releases/download/{tag}/{name}"),
            name,
            size: 0,
        });
    }
    out
}

/// 查询 GitHub Latest Release 并与当前版本比较（API 限流时自动无缝切换至免限流跳转兜底）。
pub(crate) fn check_latest(repo: &str, current: &str) -> Result<CheckOutcome, String> {
    if !is_valid_repo(repo) {
        return Err(format!("无效的 GitHub 仓库名：{repo}"));
    }
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    match http_get_with_retry(&url, 15, true) {
        Ok(mut resp) => {
            let status = resp.status().as_u16();
            let body = resp
                .body_mut()
                .read_to_string()
                .map_err(|e| format!("读取 GitHub 响应失败：{e}"))?;
            match status {
                404 => Ok(CheckOutcome::NoReleaseYet {
                    current: current.to_owned(),
                    repo: repo.to_owned(),
                }),
                403 | 429 => check_latest_via_web_redirect(repo, current),
                200 => parse_release_response(&body, repo, current),
                _ => check_latest_via_web_redirect(repo, current)
                    .map_err(|_| format!("GitHub 返回状态码 HTTP {status}")),
            }
        }
        Err(api_err) => check_latest_via_web_redirect(repo, current)
            .map_err(|_| format!("无法连接 GitHub：{api_err}")),
    }
}

pub(crate) fn parse_release_response(
    body: &str,
    repo: &str,
    current: &str,
) -> Result<CheckOutcome, String> {
    let val: Value = serde_json::from_str(body).map_err(|e| format!("解析发布信息失败：{e}"))?;
    let tag = val
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "发布信息缺少 tag_name".to_owned())?
        .to_owned();
    let latest_ver = SemVer::parse(&tag).ok_or_else(|| format!("无法解析版本号：{tag}"))?;
    let cur_ver = SemVer::parse(current).unwrap_or(SemVer {
        major: 0,
        minor: 0,
        patch: 0,
        pre: None,
    });
    match cur_ver.cmp(&latest_ver) {
        Ordering::Equal => {
            return Ok(CheckOutcome::UpToDate {
                current: current.to_owned(),
                latest: tag,
            });
        }
        Ordering::Greater => {
            return Ok(CheckOutcome::Ahead {
                current: current.to_owned(),
                latest: tag,
            });
        }
        Ordering::Less => {}
    }
    let title = val
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&tag)
        .to_owned();
    let notes: String = val
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(500)
        .collect();
    let html_url = val
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|u| is_allowed_github_url(u))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("https://github.com/{repo}/releases/tag/{tag}"));
    let published_at = val
        .get("published_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split('T')
        .next()
        .unwrap_or("")
        .to_owned();

    let mut raw_assets = Vec::new();
    let mut digests = std::collections::HashMap::new();
    let mut checksums_url = None;
    if let Some(arr) = val.get("assets").and_then(Value::as_array) {
        for item in arr {
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(dl) = item.get("browser_download_url").and_then(Value::as_str) else {
                continue;
            };
            if !is_allowed_github_url(dl) {
                continue;
            }
            let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
            let lower = name.to_ascii_lowercase();
            if lower.contains("sha256") || lower.contains("checksum") {
                checksums_url = Some(dl.to_owned());
                continue;
            }
            if let Some(hex) = item
                .get("digest")
                .and_then(Value::as_str)
                .and_then(parse_sha256_digest)
            {
                digests.insert(name.to_owned(), hex);
            }
            raw_assets.push(ReleaseAsset {
                name: name.to_owned(),
                download_url: dl.to_owned(),
                size,
            });
        }
    }

    let is_headset = rf_platform::device_profile().form == rf_platform::FormFactor::Headset;
    let asset = pick_platform_asset_for(
        &raw_assets,
        std::env::consts::OS,
        std::env::consts::ARCH,
        is_headset,
    );
    let asset_sha256 = asset.as_ref().and_then(|a| digests.get(&a.name).cloned());
    Ok(CheckOutcome::Available(Box::new(ReleaseInfo {
        tag,
        version: latest_ver,
        title,
        notes,
        html_url,
        published_at,
        asset,
        asset_sha256,
        checksums_url,
    })))
}

/// 解析 GitHub 资产 `digest` 字段（形如 `sha256:<64 位十六进制>`）。
fn parse_sha256_digest(raw: &str) -> Option<String> {
    let hex = raw.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// 按当前操作系统、CPU 架构与设备外形（手机 vs Meta Quest / XR 头显）挑选最匹配的 Release 安装包。
pub(crate) fn pick_platform_asset_for(
    assets: &[ReleaseAsset],
    os: &str,
    arch: &str,
    is_headset: bool,
) -> Option<ReleaseAsset> {
    let os_tokens: &[&str] = match os {
        "macos" => &["macos", "darwin", "apple", "osx"],
        "windows" => &["windows", "win64", "win32", "msvc", "pc-windows"],
        "linux" => &["linux", "unknown-linux"],
        "android" => &["android", "quest", ".apk"],
        "ios" => &["ios", ".ipa", "xcframework"],
        _ => &[os],
    };
    let arch_tokens: &[&str] = match arch {
        "aarch64" => &["aarch64", "arm64", "universal"],
        "x86_64" => &["x86_64", "amd64", "x64", "universal"],
        _ => &[arch],
    };
    assets
        .iter()
        .filter(|a| {
            let n = a.name.to_ascii_lowercase();
            !n.ends_with(".sig") && !n.ends_with(".asc") && os_tokens.iter().any(|t| n.contains(t))
        })
        .max_by_key(|a| {
            let n = a.name.to_ascii_lowercase();
            let mut score = 0i32;
            if arch_tokens.iter().any(|t| n.contains(t)) {
                score += 10;
            }
            if n.contains("universal") {
                score += 2;
            }
            // 桌面端内置自动更新优先选用可直接原子替换的压缩包（.tar.gz / .zip），
            // 安装向导（.dmg / -setup.exe / .msi / .deb）作为无压缩包时的兜底展示项。
            if os == "macos" {
                if n.ends_with(".tar.gz") || n.ends_with(".zip") {
                    score += 12;
                } else if n.ends_with(".dmg") {
                    score += 2;
                }
            }
            if os == "windows" {
                if n.ends_with(".zip") {
                    score += 12;
                } else if n.ends_with(".msi") || n.ends_with(".exe") {
                    score += 2;
                }
            }
            if os == "linux" && !n.contains("headless") {
                if n.ends_with(".tar.gz") {
                    score += 12;
                } else if n.ends_with(".deb") || n.ends_with(".appimage") {
                    score += 2;
                } else {
                    score += 1;
                }
            }
            if os == "android" && n.ends_with(".apk") {
                score += 4;
                if is_headset {
                    if n.contains("quest") {
                        score += 8;
                    }
                } else if n.contains("android") && !n.contains("quest") {
                    score += 8;
                }
            }
            if os == "ios" && n.ends_with(".ipa") {
                score += 6;
            }
            score
        })
        .cloned()
}

/// 按当前操作系统与 CPU 架构挑选最匹配的 Release 安装包/压缩包（非头显默认）。
#[cfg(test)]
pub(crate) fn pick_platform_asset(
    assets: &[ReleaseAsset],
    os: &str,
    arch: &str,
) -> Option<ReleaseAsset> {
    pick_platform_asset_for(assets, os, arch, false)
}

/// 从 `SHA256SUMS` 文本中解析目标文件的期望 SHA-256（64 位十六进制）。
pub(crate) fn find_expected_sha256(sums_text: &str, filename: &str) -> Option<String> {
    for line in sums_text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        let clean = raw_name.trim_start_matches('*').trim_start_matches("./");
        let base = Path::new(clean)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(clean);
        if base == filename
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn sanitize_filename(name: &str) -> Option<String> {
    let base = Path::new(name).file_name()?.to_str()?;
    let clean: String = base
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0') && !c.is_control())
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        None
    } else {
        Some(clean)
    }
}

/// 官方下载地址不可达时依次尝试的 GitHub 发布资产加速镜像（前缀 + 官方完整 URL）。
/// 镜像只负责搬运字节，内容必须与官方接口给出的 SHA-256 完全一致才会被采用。
const DOWNLOAD_MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghfast.top/",
    "https://ghproxy.net/",
];

/// 下载专用连接：连接与首包超时短（快速识别被阻断的 CDN 并切换镜像），整体时长宽松（容忍慢速网络）。
fn download_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_recv_response(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(25)))
        .timeout_global(Some(Duration::from_secs(600)))
        .proxy(ureq::Proxy::try_from_env())
        .http_status_as_error(false)
        .max_redirects(10)
        .user_agent(format!("RustFlows/{CURRENT_VERSION}"))
        .build()
        .into()
}

/// 把一个下载源的内容流式写入 `part_path`，返回实际 SHA-256（十六进制）。
fn fetch_to_file(url: &str, part_path: &Path) -> Result<String, String> {
    let resp = download_agent()
        .get(url)
        .call()
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let mut file =
        std::fs::File::create(part_path).map_err(|e| format!("无法创建临时文件：{e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("读取下载流失败：{e}"))?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > MAX_DOWNLOAD_BYTES {
            return Err("下载体积超过 256 MiB 安全限制，已中止".to_owned());
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("写入文件失败：{e}"))?;
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 下载匹配当前平台的更新资产，并强制校验 SHA-256。
///
/// 可信哈希优先取自 GitHub 官方接口（资产 `digest`），其次取自官方 `SHA256SUMS`；
/// 先试官方地址，官方 CDN 被阻断或超时且已有可信哈希时，再依次尝试加速镜像。
pub(crate) fn download_release(info: &ReleaseInfo, dest_dir: &Path) -> Result<DownloadResult, String> {
    let asset = info
        .asset
        .as_ref()
        .ok_or_else(|| "该 Release 未提供当前平台的安装包，请直接打开 GitHub 发布页查看".to_owned())?;
    if !is_allowed_github_url(&asset.download_url) {
        return Err("拒绝下载非 GitHub 官方域名的链接".to_owned());
    }
    if asset.size > MAX_DOWNLOAD_BYTES {
        return Err("更新包超过 256 MiB 安全限制".to_owned());
    }
    let filename =
        sanitize_filename(&asset.name).ok_or_else(|| "更新包文件名非法".to_owned())?;
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建下载目录：{e}"))?;

    let expected_hash = info.asset_sha256.clone().or_else(|| {
        let sums_url = info.checksums_url.as_deref()?;
        if !is_allowed_github_url(sums_url) {
            return None;
        }
        let mut r = http_get_with_retry(sums_url, 15, false).ok()?;
        if r.status().as_u16() != 200 {
            return None;
        }
        let text = r.body_mut().read_to_string().ok()?;
        find_expected_sha256(&text, &filename)
    });

    let mut sources = vec![asset.download_url.clone()];
    if expected_hash.is_some() {
        sources.extend(
            DOWNLOAD_MIRRORS
                .iter()
                .map(|m| format!("{m}{}", asset.download_url)),
        );
    }

    let part_path = dest_dir.join(format!("{filename}.part"));
    let final_path = dest_dir.join(&filename);
    let mut errors = Vec::new();
    for (idx, url) in sources.iter().enumerate() {
        let label = if idx == 0 { "GitHub" } else { "镜像" };
        let actual_hex = match fetch_to_file(url, &part_path) {
            Ok(hex) => hex,
            Err(e) => {
                let _ = std::fs::remove_file(&part_path);
                errors.push(format!("{label}：{e}"));
                continue;
            }
        };
        let verified = match &expected_hash {
            Some(exp) if *exp != actual_hex => {
                let _ = std::fs::remove_file(&part_path);
                errors.push(format!("{label}：SHA-256 不一致，已丢弃"));
                continue;
            }
            Some(_) => true,
            None => false,
        };
        std::fs::rename(&part_path, &final_path).map_err(|e| {
            let _ = std::fs::remove_file(&part_path);
            format!("保存更新包失败：{e}")
        })?;
        return Ok(DownloadResult {
            path: final_path,
            sha256: actual_hex,
            verified_against_checksums: verified,
        });
    }
    Err(format!("下载更新包失败（{}）", errors.join("；")))
}

/// 当前平台是否支持应用内自动原地替换与重启（桌面平台支持，移动平台由系统商店/侧载管理）。
pub(crate) fn can_self_update() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux"
    )) && std::env::var_os("RUSTFLOWS_DISABLE_AUTO_UPDATE").is_none()
}

/// 启动时清理上一次原地自动更新遗留的 `.old` / `.new` 临时文件。
pub(crate) fn cleanup_previous_update() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let _ = std::fs::remove_file(dir.join(format!("{name}.old")));
    let _ = std::fs::remove_file(dir.join(format!("{name}.new")));
}

fn hidden_command(program: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn extract_archive(archive: &Path, staging: &Path) -> Result<(), String> {
    if staging.exists() {
        let _ = std::fs::remove_dir_all(staging);
    }
    std::fs::create_dir_all(staging).map_err(|e| format!("无法创建解压临时目录：{e}"))?;

    let lower = archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if lower.ends_with(".zip") {
        #[cfg(target_os = "windows")]
        {
            // Windows 10/11 内置 bsdtar（tar.exe）支持直接无窗口解压 zip；失败时回退 PowerShell Expand-Archive。
            let tar_ok = hidden_command("tar.exe")
                .arg("-xf")
                .arg(archive)
                .arg("-C")
                .arg(staging)
                .status()
                .is_ok_and(|s| s.success());
            if !tar_ok {
                let ps_ok = hidden_command("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "Expand-Archive -LiteralPath $env:RF_UPDATE_ZIP -DestinationPath $env:RF_UPDATE_DEST -Force",
                    ])
                    .env("RF_UPDATE_ZIP", archive)
                    .env("RF_UPDATE_DEST", staging)
                    .status()
                    .map_err(|e| format!("无法调用系统解压工具：{e}"))?;
                if !ps_ok.success() {
                    return Err("解压 Windows 更新压缩包失败".to_owned());
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let status = hidden_command("unzip")
                .args(["-qo"])
                .arg(archive)
                .arg("-d")
                .arg(staging)
                .status()
                .map_err(|e| format!("无法调用 unzip 解压更新包：{e}"))?;
            if !status.success() {
                return Err("解压 zip 更新包失败".to_owned());
            }
        }
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let status = hidden_command("tar")
            .args(["-xzf"])
            .arg(archive)
            .arg("-C")
            .arg(staging)
            .status()
            .map_err(|e| format!("无法调用 tar 解压更新包：{e}"))?;
        if !status.success() {
            return Err("解压 tar.gz 更新包失败".to_owned());
        }
    } else {
        return Err(format!("不支持自动解压的更新包格式：{lower}"));
    }
    Ok(())
}

fn find_extracted_binary(dir: &Path, expected_name: &str, depth: usize) -> Option<PathBuf> {
    if depth > 4 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            let matches = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(expected_name));
            if matches && meta.len() >= 256 * 1024 {
                return Some(path);
            }
        } else if meta.is_dir()
            && let Some(found) = find_extracted_binary(&path, expected_name, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

/// 将已通过 `SHA256SUMS` 校验的更新包原子替换当前可执行文件，返回新可执行文件路径（不立即拉起进程）。
///
/// 由主循环优雅停机（保存活动会话、释放 47801/47802 监听端口）后再调用 [`spawn_restarted_self`]，
/// 确保自动更新重启后不丢状态、不抢占端口。
pub(crate) fn stage_binary_replacement(
    archive: &Path,
    verified_against_checksums: bool,
    tag: &str,
) -> Result<PathBuf, String> {
    if !verified_against_checksums {
        return Err("安全拦截：该更新包未通过 SHA256SUMS 校验，拒绝自动安装".to_owned());
    }
    let current_exe =
        std::env::current_exe().map_err(|e| format!("无法定位当前程序路径：{e}"))?;
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| "无法确定当前程序所在目录".to_owned())?;
    let exe_name = current_exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "当前程序文件名非法".to_owned())?;

    let safe_tag: String = tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let staging = archive
        .parent()
        .unwrap_or(exe_dir)
        .join(format!(".staging-{}", if safe_tag.is_empty() { "update" } else { &safe_tag }));
    extract_archive(archive, &staging)?;

    let expected_bin = if cfg!(target_os = "windows") {
        "rustflows.exe"
    } else {
        "rustflows"
    };
    let extracted = match find_extracted_binary(&staging, expected_bin, 0) {
        Some(p) => p,
        None => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("更新包内未找到有效的 {expected_bin} 可执行文件"));
        }
    };

    let staged_bin = exe_dir.join(format!("{exe_name}.new"));
    let backup_bin = exe_dir.join(format!("{exe_name}.old"));
    if let Err(e) = std::fs::copy(&extracted, &staged_bin) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("无法写入程序目录（可能需要写入权限）：{e}"));
    }
    let _ = std::fs::remove_dir_all(&staging);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755));
    }

    let _ = std::fs::remove_file(&backup_bin);
    if let Err(e) = std::fs::rename(&current_exe, &backup_bin) {
        let _ = std::fs::remove_file(&staged_bin);
        return Err(format!("无法备份当前程序以执行替换：{e}"));
    }
    if let Err(e) = std::fs::rename(&staged_bin, &current_exe) {
        let _ = std::fs::rename(&backup_bin, &current_exe);
        let _ = std::fs::remove_file(&staged_bin);
        return Err(format!("替换新版本失败，已恢复旧版本：{e}"));
    }
    #[cfg(target_os = "macos")]
    refresh_macos_app_bundle(&current_exe, tag);
    Ok(current_exe)
}

/// 若 macOS 当前运行在 `RustFlows.app/Contents/MacOS/rustflows` 内，原地更新后同步刷新
/// `Info.plist` 版本号与 ad-hoc 签名，确保 Apple Silicon 下重启与系统权限正常延续。
#[cfg(target_os = "macos")]
fn refresh_macos_app_bundle(current_exe: &Path, tag: &str) {
    let Some(macos_dir) = current_exe.parent() else {
        return;
    };
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return;
    }
    let Some(contents_dir) = macos_dir.parent() else {
        return;
    };
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return;
    }
    let Some(app_bundle) = contents_dir.parent() else {
        return;
    };
    if app_bundle.extension().and_then(|e| e.to_str()) != Some("app") {
        return;
    }
    let ver = tag.trim().trim_start_matches(['v', 'V']);
    let plist = contents_dir.join("Info.plist");
    if !ver.is_empty() && plist.is_file() {
        let _ = hidden_command("/usr/libexec/PlistBuddy")
            .args([
                "-c",
                &format!("Set :CFBundleShortVersionString {ver}"),
                "-c",
                &format!("Set :CFBundleVersion {ver}"),
            ])
            .arg(&plist)
            .status();
    }
    // 固定以 Bundle Identifier 作为 Designated Requirement，确保自动更新替换二进制后
    // macOS TCC（录屏与辅助功能权限）持续有效，不再因 cdhash 变化导致权限失效或开关点不开。
    let _ = hidden_command("/usr/bin/codesign")
        .args([
            "--force",
            "--deep",
            "--sign",
            "-",
            "--identifier",
            "dev.rustflows.app",
            "-r=designated => identifier \"dev.rustflows.app\"",
        ])
        .arg(app_bundle)
        .status();
}

/// 在旧进程已释放所有监听端口并完成状态落盘后，拉起替换好的新版本进程；失败时自动回滚 `.old`。
pub(crate) fn spawn_restarted_self(current_exe: &Path) -> Result<(), String> {
    let mut cmd = std::process::Command::new(current_exe);
    cmd.args(std::env::args_os().skip(1))
        .env(rf_session::restore::UPDATE_RESTART_ENV, "1");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    if let Err(e) = cmd.spawn() {
        if let (Some(dir), Some(name)) = (
            current_exe.parent(),
            current_exe.file_name().and_then(|n| n.to_str()),
        ) {
            let backup_bin = dir.join(format!("{name}.old"));
            if backup_bin.exists() {
                let _ = std::fs::remove_file(current_exe);
                let _ = std::fs::rename(&backup_bin, current_exe);
            }
        }
        return Err(format!("启动新版本失败，已回滚到旧版本：{e}"));
    }
    Ok(())
}

/// 将已通过 `SHA256SUMS` 校验的更新包原子替换当前可执行文件，并可选立即重启到新版本。
pub(crate) fn install_and_restart(
    archive: &Path,
    verified_against_checksums: bool,
    tag: &str,
    restart: bool,
) -> Result<(), String> {
    let current_exe = stage_binary_replacement(archive, verified_against_checksums, tag)?;
    if restart {
        spawn_restarted_self(&current_exe)?;
    }
    Ok(())
}

/// 持久化更新偏好（默认自动检查并在校验通过后自动强制更新重启）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdatePrefs {
    pub(crate) auto_check: bool,
    pub(crate) auto_install: bool,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_install: true,
        }
    }
}

impl UpdatePrefs {
    pub(crate) fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("system").join("update-prefs.txt")
    }

    pub(crate) fn load(data_dir: &Path) -> Self {
        let mut prefs = Self::default();
        if let Ok(text) = std::fs::read_to_string(Self::path(data_dir)) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let val = v.trim() != "false" && v.trim() != "0";
                    match k.trim() {
                        "auto_check" => prefs.auto_check = val,
                        "auto_install" => prefs.auto_install = val,
                        _ => {}
                    }
                }
            }
        }
        prefs
    }

    pub(crate) fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        let path = Self::path(data_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            path,
            format!(
                "auto_check={}\nauto_install={}\n",
                self.auto_check, self.auto_install
            ),
        )
    }
}

/// 更新包下载目录：`下载/RustFlows/updates`（无系统下载目录时回退到 `data_dir/updates`）。
pub(crate) fn updates_dir(data_dir: &Path) -> PathBuf {
    // Windows 上部分软件（如 EDA/MSYS2）会设置非用户主目录的 `HOME`，优先使用 `USERPROFILE`。
    #[cfg(target_os = "windows")]
    let home_vars: &[&str] = &["USERPROFILE", "HOME"];
    #[cfg(not(target_os = "windows"))]
    let home_vars: &[&str] = &["HOME", "USERPROFILE"];

    for var in home_vars {
        if let Some(home) = std::env::var_os(var).map(PathBuf::from) {
            let dl = home.join("Downloads");
            if dl.is_dir() {
                return dl.join("RustFlows").join("updates");
            }
        }
    }
    data_dir.join("updates")
}

/// 在系统浏览器或文件管理器中打开合法的 GitHub URL 或本地目录（不经过 shell）。
///
/// 移动端（Android / Meta Quest / iOS）通过平台后端 `open_url` 拉起系统浏览器 / 下载安装器。
pub(crate) fn open_target(target: &str) -> Result<(), String> {
    if (target.starts_with("https://") || target.starts_with("http://"))
        && rf_platform::platform_backend().open_url(target).is_ok()
    {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("/usr/bin/open").arg(target).status();
    #[cfg(target_os = "linux")]
    let status = std::process::Command::new("xdg-open").arg(target).status();
    #[cfg(target_os = "windows")]
    let status = std::process::Command::new("explorer").arg(target).status();
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let status: std::io::Result<std::process::ExitStatus> = {
        let _ = target;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "当前系统不支持打开本地目录，请使用系统浏览器或复制链接打开",
        ))
    };
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err("未能打开目标位置".to_owned()),
        Err(e) => Err(format!("无法启动系统打开命令：{e}")),
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_ordering() {
        let v010 = SemVer::parse("0.1.0").unwrap();
        let v010_tag = SemVer::parse("v0.1.0").unwrap();
        let v010_beta = SemVer::parse("v0.1.0-beta.1").unwrap();
        let v020 = SemVer::parse("v0.2.0").unwrap();
        assert_eq!(v010, v010_tag);
        assert!(v010 > v010_beta);
        assert!(v020 > v010);
        assert!(v010 < v020);
        assert_eq!(SemVer::parse("not-a-ver"), None);
    }

    #[test]
    fn picks_matching_platform_asset() {
        let assets = vec![
            ReleaseAsset {
                name: "rustflows-v0.2.0-macos-arm64.tar.gz".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/1".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-macos-arm64.dmg".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/1d".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-macos-x86_64.tar.gz".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/2".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-macos-x86_64.dmg".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/2d".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-windows-x86_64.zip".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/3".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-windows-x86_64-setup.exe".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/3s".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-linux-x86_64.tar.gz".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/3l".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-linux-x86_64.deb".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/3d".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-android.apk".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/4".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-quest.apk".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/5".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-ios-xcframework.tar.gz".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/6".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-ios-unsigned.ipa".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/7".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-macos.dmg".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/8".into(),
                size: 100,
            },
            ReleaseAsset {
                name: "rustflows-v0.2.0-macos-universal.dmg".into(),
                download_url: "https://github.com/a/b/releases/download/v0.2.0/9".into(),
                size: 100,
            },
        ];
        assert_eq!(
            pick_platform_asset(&assets, "macos", "aarch64")
                .unwrap()
                .name,
            "rustflows-v0.2.0-macos-arm64.tar.gz"
        );
        assert_eq!(
            pick_platform_asset(&assets, "macos", "x86_64")
                .unwrap()
                .name,
            "rustflows-v0.2.0-macos-x86_64.tar.gz"
        );
        assert_eq!(
            pick_platform_asset(&assets, "windows", "x86_64")
                .unwrap()
                .name,
            "rustflows-v0.2.0-windows-x86_64.zip"
        );
        assert_eq!(
            pick_platform_asset(&assets, "linux", "x86_64")
                .unwrap()
                .name,
            "rustflows-v0.2.0-linux-x86_64.tar.gz"
        );
        assert_eq!(
            pick_platform_asset(&assets, "android", "aarch64")
                .unwrap()
                .name,
            "rustflows-v0.2.0-android.apk"
        );
        assert_eq!(
            pick_platform_asset_for(&assets, "android", "aarch64", true)
                .unwrap()
                .name,
            "rustflows-v0.2.0-quest.apk"
        );
        assert_eq!(
            pick_platform_asset(&assets, "ios", "aarch64")
                .unwrap()
                .name,
            "rustflows-v0.2.0-ios-unsigned.ipa"
        );
        assert!(UpdatePrefs::default().auto_install);
    }

    #[test]
    fn parses_sha256sums_lines() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let text = format!("{hash}  *dist/rustflows-v0.2.0-macos-arm64.tar.gz\n");
        assert_eq!(
            find_expected_sha256(&text, "rustflows-v0.2.0-macos-arm64.tar.gz").as_deref(),
            Some(hash)
        );
        assert_eq!(find_expected_sha256(&text, "other.zip"), None);
    }

    #[test]
    fn parses_github_release_json() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "name": "RustFlows 0.2.0",
            "body": "新增开机自启与自动更新",
            "html_url": "https://github.com/732857315/rustflows/releases/tag/v0.2.0",
            "published_at": "2026-12-13T12:00:00Z",
            "assets": [
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": "https://github.com/732857315/rustflows/releases/download/v0.2.0/SHA256SUMS",
                    "size": 128
                }
            ]
        }"#;
        let out = parse_release_response(json, DEFAULT_REPO, "0.1.0").unwrap();
        let CheckOutcome::Available(info) = out else {
            unreachable!("expected Available");
        };
        assert_eq!(info.tag, "v0.2.0");
        assert_eq!(info.published_at, "2026-12-13");
        assert!(info.checksums_url.is_some());
        let same = parse_release_response(json, DEFAULT_REPO, "0.2.0").unwrap();
        assert!(matches!(same, CheckOutcome::UpToDate { .. }));
        let ahead = parse_release_response(json, DEFAULT_REPO, "0.3.4").unwrap();
        assert_eq!(
            ahead,
            CheckOutcome::Ahead {
                current: "0.3.4".to_owned(),
                latest: "v0.2.0".to_owned(),
            }
        );
    }

    #[test]
    fn captures_trusted_asset_digest_for_mirror_verification() {
        let hash = "39b4f61fef0ca8a0aee2181cc118ec4902c6ac0ff7c615ad348cdde32e8a5a3d";
        let mut assets = Vec::new();
        for suffix in [
            "macos-x86_64.tar.gz",
            "macos-arm64.tar.gz",
            "windows-x86_64.zip",
            "linux-x86_64.tar.gz",
        ] {
            assets.push(format!(
                r#"{{"name":"rustflows-v9.9.9-{suffix}","size":10,"digest":"sha256:{hash}","browser_download_url":"https://github.com/a/b/releases/download/v9.9.9/rustflows-v9.9.9-{suffix}"}}"#
            ));
        }
        let json = format!(r#"{{"tag_name":"v9.9.9","assets":[{}]}}"#, assets.join(","));
        let CheckOutcome::Available(info) = parse_release_response(&json, "a/b", "0.1.0").unwrap()
        else {
            unreachable!("expected Available");
        };
        assert!(info.asset.is_some());
        assert_eq!(info.asset_sha256.as_deref(), Some(hash));
        assert_eq!(
            parse_sha256_digest(&format!("sha256:{}", hash.to_ascii_uppercase())).as_deref(),
            Some(hash)
        );
        assert_eq!(parse_sha256_digest("sha1:abc"), None);
        assert_eq!(parse_sha256_digest("sha256:zz"), None);
    }
}
