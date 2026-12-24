//! 个人模式：同一 GitHub/Gitee 账号下的设备自动互相识别，不需要任何配对。
//!
//! - 本机已经登录 GitHub/Gitee（`gh` 或 git 凭据管理器）时直接使用，不需要在 RustFlows 里
//!   再登录；没有 git 的设备（手机、头显）可以用浏览器授权或令牌登录；
//! - 每台设备把自己的公钥指纹、名称、局域网地址和服务端口写入账号私有仓库
//!   `rustflows-account` 的 `devices/<指纹>.json`（README §8.2 的 `devices/` 目录），
//!   每台设备只写自己的文件；
//! - 连接时 rf-link 已经验证对方持有该公钥对应的私钥，再与设备目录比对即可确认是本人的设备；
//! - 是否允许本账号的设备直接控制本机由每台设备自己决定（默认允许，可关闭）；
//! - 网络请求在后台线程中进行，界面只读缓存；没有网络时沿用上次同步的目录。
//!
//! 本 crate 不保存从 git 取得的令牌；手动粘贴的令牌保存在 `data_dir/personal/`（Unix 上 0600）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rf_git_provider::{HttpRepo, Provider, ProviderError, RepoApi};
use rf_link::{Fingerprint, Identity, Link, LinkError};
use serde::{Deserialize, Serialize};

pub use control::{
    Ed25519AdminVerifier, InvitationStore, PolicyDocument, PolicyEnforcer, PolicySignatureJson,
    PolicySummary, sign_ed25519, validate_shared_repo_spec,
};
pub use rf_git_provider::{
    DeviceCode, DevicePoll, Provider as AccountProvider, detect_provider_from_token,
    github_client_id, github_device_poll, github_device_start, open_browser,
};
pub use tunnel::{RepoEndpoint, TunnelTiming, connect_via_git_issue};

/// 账号中的私有仓库名。
pub const REPO: &str = "rustflows-account";
/// 设备目录。
pub const DEVICES_DIR: &str = "devices";
const REPO_DESCRIPTION: &str = "RustFlows 设备目录（由 RustFlows 自动维护）";
/// 定期同步间隔。
const PERIOD: Duration = Duration::from_secs(5 * 60);
/// 单个账号 / 仓库最多读取的设备数（支持几十到数百台设备同时在线）。
const MAX_DEVICES: usize = 256;

/// 有新状态时调用（例如让界面重绘）。
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// 单台设备的记录（`devices/<指纹>.json` 的内容）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// 设备公钥指纹（64 个小写十六进制字符）。
    pub fingerprint: String,
    /// 写入该记录的 Git 账号登录名（可选，用于区分协作共享仓库中的不同账号）。
    #[serde(default)]
    pub owner: Option<String>,
    /// 设备名称。
    pub name: String,
    /// 操作系统。
    pub os: String,
    /// 局域网地址。
    #[serde(default)]
    pub addrs: Vec<String>,
    /// 正在提供的服务及端口，例如 `"kvm": 47801`。
    #[serde(default)]
    pub services: BTreeMap<String, u16>,
    /// 本机登记的密文中继地址（如 `relay.example.com:47800`）；不含访问口令。
    #[serde(default)]
    pub relay: Option<String>,
    /// 最后更新时间（Unix 秒）。
    #[serde(default)]
    pub updated: u64,
}

impl DeviceRecord {
    fn same_content(&self, other: &DeviceRecord) -> bool {
        DeviceRecord {
            updated: other.updated,
            ..self.clone()
        } == *other
    }
}

/// 合并来自多个 Git 账号 / 平台副本的同一设备记录：
/// 保留 `updated` 更新的元数据，同时合并去重后的全部候选地址（上限 8 个）。
fn merge_device_record(existing: &mut DeviceRecord, incoming: &DeviceRecord) {
    if incoming.updated > existing.updated {
        let mut merged_addrs = incoming.addrs.clone();
        for addr in &existing.addrs {
            if !merged_addrs.contains(addr) && merged_addrs.len() < 8 {
                merged_addrs.push(addr.clone());
            }
        }
        let mut next = incoming.clone();
        next.addrs = merged_addrs;
        if next.services.is_empty() && !existing.services.is_empty() {
            next.services = existing.services.clone();
        }
        if next.relay.is_none() && existing.relay.is_some() {
            next.relay = existing.relay.clone();
        }
        *existing = next;
    } else {
        for addr in &incoming.addrs {
            if !existing.addrs.contains(addr) && existing.addrs.len() < 8 {
                existing.addrs.push(addr.clone());
            }
        }
        if existing.services.is_empty() && !incoming.services.is_empty() {
            existing.services = incoming.services.clone();
        }
        if existing.relay.is_none() && incoming.relay.is_some() {
            existing.relay = incoming.relay.clone();
        }
    }
}

/// 指纹的小写十六进制形式。
pub fn fingerprint_hex(fp: Fingerprint) -> String {
    fp.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_hex(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_virtual_iface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "wsl",
        "vethernet",
        "hyper-v",
        "docker",
        "podman",
        "veth",
        "br-",
        "virbr",
        "vmnet",
        "vmware",
        "vbox",
        "virtualbox",
        "utun",
        "tun",
        "tap",
        "wg",
        "tailscale",
        "zerotier",
        "mihomo",
        "clash",
        "flclash",
        "sing-box",
        "loopback",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn is_proxy_tun_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] & 0xFE) == 18
}

/// 查询操作系统默认路由出口的本机 IPv4（不发出任何真实网络包）。
fn default_route_ipv4() -> Option<Ipv4Addr> {
    for probe in ["223.5.5.5:80", "8.8.8.8:80", "1.1.1.1:80"] {
        let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            return None;
        };
        if sock.connect(probe).is_ok()
            && let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr()
        {
            let ip = *v4.ip();
            if !(ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || is_proxy_tun_v4(ip))
            {
                return Some(ip);
            }
        }
    }
    None
}

fn ipv4_priority(ip: Ipv4Addr, iface_name: &str, default_ip: Option<Ipv4Addr>) -> u8 {
    let virt = is_virtual_iface_name(iface_name);
    if default_ip == Some(ip) && !virt {
        return 0;
    }
    let o = ip.octets();
    if !virt {
        if o[0] == 192 && o[1] == 168 {
            return 1;
        }
        if o[0] == 10 {
            return 2;
        }
        if ip.is_private() {
            return 3;
        }
        return 4;
    }
    if default_ip == Some(ip) {
        return 5;
    }
    6
}

/// 本机局域网 / VPN IPv4 地址：
/// 优先把默认路由真实物理网卡（Wi-Fi / 以太网）排在最前，将 WSL / Hyper-V / Docker / 代理虚拟网卡后置，
/// 并排除回环、链路本地与代理软件 198.18.0.0/15 假网卡。结果缓存 3 秒，避免界面每帧反复枚举网卡。
pub fn lan_ipv4_addresses() -> Vec<Ipv4Addr> {
    static CACHE: Mutex<Option<(Instant, Vec<Ipv4Addr>)>> = Mutex::new(None);
    {
        let guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, list)) = guard.as_ref()
            && at.elapsed() < Duration::from_secs(3)
        {
            return list.clone();
        }
    }
    let default_ip = default_route_ipv4();
    let mut ranked: Vec<(u8, Ipv4Addr)> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip)
                if !(ip.is_loopback()
                    || ip.is_link_local()
                    || ip.is_unspecified()
                    || is_proxy_tun_v4(ip)) =>
            {
                Some((ipv4_priority(ip, &i.name, default_ip), ip))
            }
            _ => None,
        })
        .collect();
    if let Some(ip) = default_ip
        && !ranked.iter().any(|(_, existing)| *existing == ip)
    {
        ranked.push((0, ip));
    }
    ranked.sort_by_key(|(prio, ip)| (*prio, *ip));
    let mut out = Vec::new();
    for (_, ip) in ranked {
        if !out.contains(&ip) {
            out.push(ip);
            if out.len() >= 4 {
                break;
            }
        }
    }
    *CACHE.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), out.clone()));
    out
}

/// 按本机局域网子网亲和度排序对端地址列表（纯逻辑，便于单测）：
/// 同 `/24` 局域网 IP > 同 `/16` IP > `192.168.x.x` / `10.x.x.x` > 其他 IPv4 > 全局单播 IPv6 > 其他地址。
pub fn sort_peer_addrs_with_local(addrs: &[String], local_v4: &[Ipv4Addr]) -> Vec<String> {
    let score = |raw: &str| -> (u8, usize) {
        if let Ok(ip) = raw.trim().parse::<IpAddr>() {
            match ip {
                IpAddr::V4(v4) => {
                    let o = v4.octets();
                    if local_v4.iter().any(|l| l.octets()[..3] == o[..3]) {
                        return (0, 0);
                    }
                    if local_v4.iter().any(|l| l.octets()[..2] == o[..2]) {
                        return (1, 0);
                    }
                    if o[0] == 192 && o[1] == 168 {
                        return (2, 0);
                    }
                    if o[0] == 10 {
                        return (3, 0);
                    }
                    if is_proxy_tun_v4(v4) {
                        return (7, 0);
                    }
                    if v4.is_private() {
                        return (4, 0);
                    }
                    (5, 0)
                }
                IpAddr::V6(v6) => {
                    if is_global_unicast_v6(v6) {
                        (5, 1)
                    } else {
                        (6, 0)
                    }
                }
            }
        } else {
            (8, 0)
        }
    };
    let mut indexed: Vec<(usize, String)> = addrs
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .enumerate()
        .collect();
    indexed.sort_by_key(|(idx, addr)| (score(addr), *idx));
    let mut out = Vec::with_capacity(indexed.len());
    for (_, addr) in indexed {
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    out
}

/// 按当前本机网卡子网排序对端候选地址（同网段局域网 IP 排在虚拟网卡前）。
pub fn sort_peer_addrs(addrs: &[String]) -> Vec<String> {
    sort_peer_addrs_with_local(addrs, &lan_ipv4_addresses())
}

/// 挑选最适合界面展示与 SSH 直连的对端首选地址。
pub fn preferred_peer_addr(addrs: &[String]) -> Option<String> {
    sort_peer_addrs(addrs).into_iter().next()
}

fn is_routable_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unicast_link_local()
        || ip.to_ipv4_mapped().is_some()
    {
        return false;
    }
    let seg0 = ip.segments()[0];
    // 排除文档地址 2001:db8::/32。
    !(seg0 == 0x2001 && ip.segments()[1] == 0x0db8)
}

fn is_global_unicast_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xE000) == 0x2000
}

/// 本机可供其他设备直连的地址：
/// 局域网私有 IPv4 优先，其次 VPN / 其他可路由 IPv4，最后附带全局单播或内网 IPv6（用于跨公网直连）。
/// 结果缓存 3 秒，减少桌面与移动端高频重绘时的系统网卡枚举开销。
pub fn lan_addresses() -> Vec<String> {
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    {
        let guard = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, list)) = guard.as_ref()
            && at.elapsed() < Duration::from_secs(3)
        {
            return list.clone();
        }
    }
    let mut out: Vec<String> = lan_ipv4_addresses()
        .into_iter()
        .map(|ip| ip.to_string())
        .collect();
    let mut v6: Vec<Ipv6Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V6(ip) if is_routable_v6(ip) => Some(ip),
            _ => None,
        })
        .collect();
    // 全局公网单播 IPv6（2000::/3）优先于 ULA（fc00::/7）。
    v6.sort_by_key(|ip| (!is_global_unicast_v6(*ip), *ip));
    v6.dedup();
    for ip in v6.into_iter().take(2) {
        out.push(ip.to_string());
    }
    *CACHE.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), out.clone()));
    out
}

/// 设备名称：macOS 上使用“电脑名称”（例如“张三的 MacBook Pro”），其他系统使用主机名。
pub fn device_name() -> String {
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        && out.status.success()
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !name.is_empty() {
            return name.chars().take(64).collect();
        }
    }
    gethostname::gethostname()
        .to_string_lossy()
        .trim_end_matches(".local")
        .chars()
        .take(64)
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 自建 Git 实例（Gitea / Forgejo / 自建 GitLab）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CustomGit {
    provider: String,
    base_url: String,
}

/// 额外的 Git 备份账号槽位：支持同一平台绑定多个备份账号，或多个平台/自建实例并行热备。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSlot {
    /// 槽位唯一标识（如 `"slot-1"`），对应本地令牌文件 `token-slot-1` 与缓存键。
    pub id: String,
    /// 平台类型键（`"github"` / `"gitee"` / `"gitlab"` / `"gitea"`）。
    pub provider: String,
    /// 可选的自建实例地址（为空表示该平台默认公共站点，如 github.com / codeberg.org）。
    #[serde(default)]
    pub base_url: Option<String>,
    /// 可选备注（如 `"备用GitHub"`、`"公司内网Gitea"`）。
    #[serde(default)]
    pub label: Option<String>,
}

/// 跨账号共享仓库（通过 Git 协作者权限管理不同账号间的互联）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedRepo {
    /// 所在托管平台键（空串表示使用首个已登录账号；或 `"github"` / `"gitee"` / `"gitlab"` / `"custom"`）。
    #[serde(default)]
    pub account_key: String,
    /// 仓库拥有者（对方账号或组织名）。
    pub owner: String,
    /// 仓库名（默认 `rustflows-account`）。
    pub repo: String,
}

impl SharedRepo {
    fn cache_key(&self) -> String {
        format!("shared:{}:{}/{}", self.account_key, self.owner, self.repo)
    }

    /// 规范化解析用户输入：支持 `owner`、`owner/repo` 或 `gitee:owner/repo`。
    pub fn parse(input: &str) -> Option<Self> {
        let validated = validate_shared_repo_spec(input).ok()?;
        let trimmed = validated.trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let (account_key, rest) = if let Some((prefix, after)) = trimmed.split_once(':') {
            let p = prefix.trim().to_ascii_lowercase();
            let key = match p.as_str() {
                "github" | "gitee" | "gitlab" | "custom" => p,
                "gitea" | "forgejo" | "codeberg" => "gitea".to_owned(),
                s if s.starts_with("slot-")
                    && s.len() > 5
                    && s[5..].bytes().all(|b| b.is_ascii_digit()) =>
                {
                    p
                }
                _ => return None,
            };
            (key, after.trim())
        } else {
            (String::new(), trimmed)
        };
        let (owner, repo) = match rest.split_once('/') {
            Some((o, r)) => (o.trim(), r.trim()),
            None => (rest, REPO),
        };
        Some(Self {
            account_key,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
        })
    }
}

/// 本机设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settings {
    /// 使用账号识别本人的设备。
    #[serde(default = "yes")]
    enabled: bool,
    /// 允许本账号的设备直接控制本机（不需要确认）。
    #[serde(default = "yes")]
    auto_accept: bool,
    /// 用户选择不使用的平台（即使本机 git 已登录）。
    #[serde(default)]
    ignored: Vec<String>,
    /// 可选的自建 Git 实例配置（兼容旧版本配置）。
    #[serde(default)]
    custom: Option<CustomGit>,
    /// 额外绑定的多账号 / 多平台备份槽位。
    #[serde(default)]
    slots: Vec<AccountSlot>,
    /// 下一个备份槽位自增编号。
    #[serde(default)]
    next_slot_id: u32,
    /// 跨账号共享仓库列表（通过 Git 协作者权限互联）。
    #[serde(default)]
    shared_repos: Vec<SharedRepo>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_accept: true,
            ignored: Vec::new(),
            custom: None,
            slots: Vec::new(),
            next_slot_id: 0,
            shared_repos: Vec::new(),
        }
    }
}

fn yes() -> bool {
    true
}

/// 一个账号（或共享仓库）的缓存。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedAccount {
    login: String,
    /// 仓库名（默认 `rustflows-account`）。
    #[serde(default = "default_repo_name")]
    repo: String,
    /// 令牌来源：`"git"`（本机已有登录）或 `"token"`（手动）。
    source: String,
    /// 是否为跨账号共享仓库（共享仓库中的设备默认需要本机同意，不静默自动授权）。
    #[serde(default)]
    shared: bool,
    /// 指纹 → (sha, 记录)。
    devices: BTreeMap<String, (String, DeviceRecord)>,
    /// 上次写入的本机记录与其 sha。
    own: Option<(String, DeviceRecord)>,
    /// 最近一次同步是否健康。
    #[serde(default = "yes")]
    healthy: bool,
    /// 最近一次成功同步时间（Unix 秒）。
    #[serde(default)]
    last_ok_unix: u64,
    /// 最近一次同步失败的错误原因。
    #[serde(default)]
    last_error: Option<String>,
}

impl Default for CachedAccount {
    fn default() -> Self {
        Self {
            login: String::new(),
            repo: default_repo_name(),
            source: String::new(),
            shared: false,
            devices: BTreeMap::new(),
            own: None,
            healthy: true,
            last_ok_unix: 0,
            last_error: None,
        }
    }
}

fn default_repo_name() -> String {
    REPO.to_owned()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Cache {
    accounts: BTreeMap<String, CachedAccount>,
}

/// 账号信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    /// 唯一账号键（`"github"` / `"gitee"` / `"gitlab"` / `"custom"` / `"slot-1"` 等）。
    pub key: String,
    /// 平台。
    pub provider: Provider,
    /// 自建实例地址（公共平台为 None）。
    pub host: Option<String>,
    /// 登录名。
    pub login: String,
    /// 可选备注（用于区分同一平台上的主/备账号或不同自建实例）。
    pub label: Option<String>,
    /// 仓库名（默认 `rustflows-account`）。
    pub repo: String,
    /// 使用的是本机已有的 git 登录。
    pub from_git: bool,
    /// 最近一次同步是否健康。
    pub healthy: bool,
    /// 该通道同步到的设备总数（含本机）。
    pub device_count: usize,
    /// 最近一次成功同步时间（Unix 秒）。
    pub last_ok_unix: u64,
    /// 若当前通道异常，记录最近一次错误。
    pub last_error: Option<String>,
}

/// 界面展示用的状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonalView {
    /// 是否启用账号识别。
    pub enabled: bool,
    /// 是否允许本账号的设备直接控制本机。
    pub auto_accept: bool,
    /// 已识别的账号（含多账号与多平台热备通道）。
    pub accounts: Vec<AccountInfo>,
    /// 当前健康在线的本人账号/平台通道数。
    pub healthy_accounts: usize,
    /// 已配置的跨账号共享仓库。
    pub shared_repos: Vec<SharedRepo>,
    /// 本账号及共享仓库中的其他设备（按名称排序，按最新时间戳合并去重）。
    pub devices: Vec<DeviceRecord>,
    /// 每台设备（按 fingerprint 索引）在多少个独立 Git 通道上有热备副本。
    pub device_replicas: BTreeMap<String, usize>,
    /// 后台正在进行的操作。
    pub busy: bool,
    /// 最近一次错误。
    pub error: Option<String>,
    /// 至少完成过一次同步。
    pub synced: bool,
}

struct IssueListener {
    identity: Arc<Identity>,
    tx: Sender<Link>,
    waker: Option<Waker>,
}

struct State {
    dir: PathBuf,
    me: DeviceRecord,
    settings: Settings,
    cache: Cache,
    /// 可选账号签名策略与防回滚执行器（状态持久化于 `data_dir/personal/policy-state.txt`）。
    policy: PolicyEnforcer,
    /// 当前活跃账号与共享仓库的内存访问句柄（绝不落盘）。
    endpoints: BTreeMap<String, RepoEndpoint>,
    /// 已注册的 Git Issue 跨网接入监听服务（`"desktop"` / `"kvm"` / `"terminal"`）。
    issue_listeners: BTreeMap<String, IssueListener>,
    /// Git Issue 信令与密文通道时序参数。
    timing: TunnelTiming,
    /// 是否将本机记录写入远端 Git 仓库（离屏截图 / 只读模式设为 false，避免污染主实例端口）。
    publish_self: bool,
    synced_at: Option<Instant>,
    requested_at: Option<Instant>,
    busy: bool,
    pending_cmds: usize,
    error: Option<String>,
    waker: Option<Waker>,
}

impl State {
    fn wake(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    fn save_settings(&mut self) {
        let text = serde_json::to_string_pretty(&self.settings).unwrap_or_default();
        if let Err(e) = write_private(&self.dir.join("settings.json"), &text) {
            self.error = Some(format!("无法保存设置：{e}"));
        }
    }

    fn save_cache(&mut self) {
        let text = serde_json::to_string_pretty(&self.cache).unwrap_or_default();
        if let Err(e) = write_private(&self.dir.join("cache.json"), &text) {
            self.error = Some(format!("无法保存设备目录：{e}"));
        }
    }
}

fn write_private(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        io::Write::write_all(&mut f, text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

const CUSTOM_KEY: &str = "custom";

fn token_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("token-{key}"))
}

enum Cmd {
    Sync,
    UseToken(Provider, String),
    UseCustomToken(Provider, String, String),
    AddBackupAccount {
        provider: Provider,
        base_url: Option<String>,
        token: String,
        label: Option<String>,
    },
    RemoveAccount(String),
    RemoveDevice(String),
    Forget(Provider),
    ForgetCustom,
}

type Discover = dyn Fn(Provider) -> Option<String> + Send;
type MakeApi = dyn Fn(Provider, Option<&str>, String) -> Box<dyn RepoApi> + Send + Sync;

/// 个人设备目录服务。可克隆，在插件之间共享。
#[derive(Clone)]
pub struct Personal {
    state: Arc<Mutex<State>>,
    hub_cv: Arc<Condvar>,
    tx: Arc<Mutex<Sender<Cmd>>>,
    discover: Arc<Mutex<Box<Discover>>>,
    make: Arc<MakeApi>,
}

impl std::fmt::Debug for Personal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Personal").finish_non_exhaustive()
    }
}

impl Personal {
    /// 打开本机的个人设备目录。`os` 为本机系统名称。
    ///
    /// 环境变量 `RUSTFLOWS_ACCOUNT_DISCOVERY=0` 时不读取本机的 git 登录（测试或用户不希望时）。
    pub fn open(data_dir: &Path, os: &str) -> Self {
        let discovery = std::env::var("RUSTFLOWS_ACCOUNT_DISCOVERY").map_or(true, |v| v != "0");
        Self::with_custom_backend(
            data_dir,
            os,
            Box::new(move |p| {
                if discovery {
                    rf_git_provider::discover_token(p)
                } else {
                    None
                }
            }),
            Box::new(|p, base, t| Box::new(HttpRepo::with_base(p, base, t)) as Box<dyn RepoApi>),
        )
    }

    /// 使用自定义的凭据发现与仓库接口（测试用）。
    pub fn with_backend(
        data_dir: &Path,
        os: &str,
        discover: Box<Discover>,
        make: Box<dyn Fn(Provider, String) -> Box<dyn RepoApi> + Send + Sync>,
    ) -> Self {
        Self::with_custom_backend(
            data_dir,
            os,
            discover,
            Box::new(move |p, _base, t| make(p, t)),
        )
    }

    /// 使用支持自建实例的仓库接口工厂（测试与主程序共用）。
    pub fn with_custom_backend(
        data_dir: &Path,
        os: &str,
        discover: Box<Discover>,
        make: Box<MakeApi>,
    ) -> Self {
        let dir = data_dir.join("personal");
        let fingerprint = Identity::load_or_create(&data_dir.join("identity"))
            .map(|id| fingerprint_hex(id.fingerprint()))
            .unwrap_or_default();
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
        let settings = read("settings.json")
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let cache = read("cache.json")
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let policy = PolicyEnforcer::open(Some(dir.join("policy-state.txt")));
        let me = DeviceRecord {
            fingerprint,
            owner: None,
            name: device_name(),
            os: os.to_owned(),
            addrs: lan_addresses(),
            services: BTreeMap::new(),
            relay: None,
            updated: 0,
        };
        let state = Arc::new(Mutex::new(State {
            dir,
            me,
            settings,
            cache,
            policy,
            endpoints: BTreeMap::new(),
            issue_listeners: BTreeMap::new(),
            timing: TunnelTiming::default(),
            publish_self: true,
            synced_at: None,
            requested_at: None,
            busy: false,
            pending_cmds: 0,
            error: None,
            waker: None,
        }));
        let hub_cv = Arc::new(Condvar::new());
        let (tx, rx) = mpsc::channel();
        let worker_state = state.clone();
        let worker_cv = hub_cv.clone();
        let discover: Arc<Mutex<Box<Discover>>> = Arc::new(Mutex::new(discover));
        let worker_discover = discover.clone();
        let make: Arc<MakeApi> = Arc::from(make);
        let worker_make = make.clone();
        let _ = thread::Builder::new()
            .name("rf-personal".to_owned())
            .spawn(move || worker(worker_state, worker_cv, rx, worker_discover, worker_make));
        let hub_state = state.clone();
        let poll_cv = hub_cv.clone();
        let _ = thread::Builder::new()
            .name("rf-issue-hub".to_owned())
            .spawn(move || issue_hub_loop(hub_state, poll_cv));
        Self {
            state,
            hub_cv,
            tx: Arc::new(Mutex::new(tx)),
            discover,
            make,
        }
    }

    /// 控制是否允许将本机设备信息与端口写回远端 Git 仓库。
    /// 离屏截图等临时进程设为 `false`，避免把临时随机端口覆盖主实例记录。
    pub fn set_publish_self(&self, publish: bool) {
        self.lock().publish_self = publish;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, cmd: Cmd) {
        {
            let mut s = self.lock();
            s.requested_at = Some(Instant::now());
            s.pending_cmds = s.pending_cmds.saturating_add(1);
            s.wake();
        }
        let sent = self
            .tx
            .lock()
            .map(|tx| tx.send(cmd).is_ok())
            .unwrap_or(false);
        if !sent {
            let mut s = self.lock();
            s.pending_cmds = s.pending_cmds.saturating_sub(1);
        }
    }

    /// 状态变化时调用。
    pub fn set_waker(&self, waker: Waker) {
        self.lock().waker = Some(waker);
    }

    /// 设置本机在账号中显示的名称（例如手机或头显的型号）。
    pub fn set_name(&self, name: &str) {
        let name: String = name.trim().chars().take(64).collect();
        if !name.is_empty() {
            self.lock().me.name = name;
        }
    }

    /// 本机的设备记录。
    pub fn me(&self) -> DeviceRecord {
        self.lock().me.clone()
    }

    /// 界面展示用的状态。
    pub fn view(&self) -> PersonalView {
        let s = self.lock();
        let mut accounts = Vec::new();
        let push_account = |accounts: &mut Vec<AccountInfo>,
                            key: &str,
                            provider: Provider,
                            host: Option<String>,
                            label: Option<String>,
                            acc: &CachedAccount| {
            accounts.push(AccountInfo {
                key: key.to_owned(),
                provider,
                host,
                login: acc.login.clone(),
                label,
                repo: acc.repo.clone(),
                from_git: acc.source == "git",
                healthy: acc.healthy,
                device_count: acc.devices.len(),
                last_ok_unix: acc.last_ok_unix,
                last_error: acc.last_error.clone(),
            });
        };

        for p in Provider::ALL {
            if let Some(acc) = s.cache.accounts.get(p.key())
                && !acc.shared
            {
                push_account(&mut accounts, p.key(), p, None, None, acc);
            }
        }
        if let Some(c) = &s.settings.custom
            && let Some(p) = Provider::from_key(&c.provider)
            && let Some(acc) = s.cache.accounts.get(CUSTOM_KEY)
            && !acc.shared
        {
            push_account(
                &mut accounts,
                CUSTOM_KEY,
                p,
                Some(c.base_url.clone()),
                None,
                acc,
            );
        }
        for slot in &s.settings.slots {
            if let Some(p) = Provider::from_key(&slot.provider)
                && let Some(acc) = s.cache.accounts.get(&slot.id)
                && !acc.shared
            {
                push_account(
                    &mut accounts,
                    &slot.id,
                    p,
                    slot.base_url.clone(),
                    slot.label.clone(),
                    acc,
                );
            }
        }

        let healthy_accounts = accounts.iter().filter(|a| a.healthy).count();
        let mut devices: BTreeMap<String, DeviceRecord> = BTreeMap::new();
        let mut device_replicas: BTreeMap<String, usize> = BTreeMap::new();
        for acc in s.cache.accounts.values() {
            for (fp, (_, rec)) in &acc.devices {
                if *fp != s.me.fingerprint {
                    *device_replicas.entry(fp.clone()).or_insert(0) += 1;
                    match devices.get_mut(fp) {
                        Some(existing) => merge_device_record(existing, rec),
                        None => {
                            devices.insert(fp.clone(), rec.clone());
                        }
                    }
                }
            }
        }
        let mut devices: Vec<DeviceRecord> = devices.into_values().collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
        PersonalView {
            enabled: s.settings.enabled,
            auto_accept: s.settings.auto_accept,
            accounts,
            healthy_accounts,
            shared_repos: s.settings.shared_repos.clone(),
            devices,
            device_replicas,
            busy: s.busy || s.pending_cmds > 0,
            error: s.error.clone(),
            synced: s.synced_at.is_some(),
        }
    }

    /// 返回全部本人账号（非共享仓库）中缓存的其他设备记录（含本机旧指纹与同机重复旧记录），
    /// 供「设置 → 账号」的设备清理管理与 `ctl devices` 使用。
    pub fn own_devices(&self) -> Vec<DeviceRecord> {
        let s = self.lock();
        let mut devices: BTreeMap<String, DeviceRecord> = BTreeMap::new();
        for acc in s.cache.accounts.values().filter(|a| !a.shared) {
            for (fp, (_, rec)) in &acc.devices {
                if *fp != s.me.fingerprint {
                    match devices.get_mut(fp) {
                        Some(existing) => merge_device_record(existing, rec),
                        None => {
                            devices.insert(fp.clone(), rec.clone());
                        }
                    }
                }
            }
        }
        let mut out: Vec<DeviceRecord> = devices.into_values().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
        out
    }

    /// 识别本人账号中的全部过期影子记录（返回 `(设备记录, 原因标签)`）：
    /// - `"本机旧记录"`：与当前本机同名、同系统且共享同一非回环局域网 IPv4；
    /// - `"重复旧记录"`：与本人账号内另一台更新/服务更完整的远端同机记录同名、同系统、同拥有者且共享非回环局域网 IPv4。
    pub fn stale_shadow_devices(&self) -> Vec<(DeviceRecord, &'static str)> {
        let me = self.me();
        let own = self.own_devices();
        let mut out = Vec::new();
        let mut non_local: Vec<DeviceRecord> = Vec::new();
        for rec in own {
            if is_local_host_shadow(&rec, &me) {
                out.push((rec, "本机旧记录"));
            } else {
                non_local.push(rec);
            }
        }
        let shadow_fps = remote_host_shadow_fingerprints(&non_local);
        for rec in non_local {
            if shadow_fps.contains(&rec.fingerprint) {
                out.push((rec, "重复旧记录"));
            }
        }
        out
    }

    /// 判断一条设备记录是否是当前电脑的旧指纹残留影子（本人账号中与本机同名、同系统且共享
    /// 同一非回环局域网 IPv4，通常由重装、密钥轮换或本地测试代理遗留）。
    pub fn is_local_host_shadow(&self, rec: &DeviceRecord) -> bool {
        let s = self.lock();
        if s.cache
            .accounts
            .values()
            .filter(|a| a.shared)
            .any(|a| a.devices.contains_key(&rec.fingerprint))
        {
            return false;
        }
        is_local_host_shadow(rec, &s.me)
    }

    /// 返回适合界面展示的对端设备列表：在 [`Personal::view`] 基础上同时过滤：
    /// 1. 本机旧指纹残留影子；
    /// 2. 本人账号中其他物理主机因重装/轮换密钥留下的同机重复旧记录（保留服务最完整、时间戳最新的主记录）。
    pub fn visible_peers(&self) -> Vec<DeviceRecord> {
        let view = self.view();
        let stale: HashSet<String> = self
            .stale_shadow_devices()
            .into_iter()
            .map(|(d, _)| d.fingerprint)
            .collect();
        view.devices
            .into_iter()
            .filter(|d| !stale.contains(&d.fingerprint))
            .collect()
    }

    /// 立即同步。
    pub fn sync(&self) {
        if self.lock().settings.enabled {
            self.send(Cmd::Sync);
        }
    }

    /// 重新检测本机已有的 git / gh / glab 凭据（清除曾忽略的平台标记并立即同步）。
    pub fn rediscover_local(&self) {
        {
            let mut s = self.lock();
            s.settings.enabled = true;
            if !s.settings.ignored.is_empty() {
                s.settings.ignored.clear();
            }
            s.save_settings();
        }
        self.send(Cmd::Sync);
    }

    /// 距上次同步（或请求）超过 `max_age` 时同步。
    pub fn sync_if_stale(&self, max_age: Duration) {
        let stale = {
            let s = self.lock();
            let last = s.synced_at.max(s.requested_at);
            s.settings.enabled
                && !s.busy
                && s.pending_cmds == 0
                && last.is_none_or(|t| t.elapsed() >= max_age)
        };
        if stale {
            self.sync();
        }
    }

    /// 启用或关闭账号识别。关闭时不再同步，也不再信任账号中的设备。
    pub fn set_enabled(&self, on: bool) {
        let mut s = self.lock();
        s.settings.enabled = on;
        s.save_settings();
        s.wake();
        drop(s);
        if on {
            self.sync();
        }
    }

    /// 是否允许本账号的设备直接控制本机。
    pub fn set_auto_accept(&self, on: bool) {
        let mut s = self.lock();
        s.settings.auto_accept = on;
        s.save_settings();
        s.wake();
    }

    /// 没有 git 登录的设备：使用令牌（浏览器授权得到的或手动创建的）。
    pub fn use_token(&self, provider: Provider, token: &str) {
        let token = token.trim().to_owned();
        if !token.is_empty() {
            self.send(Cmd::UseToken(provider, token));
        }
    }

    /// 登录自建 Git 实例（Gitea / Forgejo / 自建 GitLab）。
    pub fn use_custom_token(&self, provider: Provider, base_url: &str, token: &str) {
        let base = base_url.trim().to_owned();
        let token = token.trim().to_owned();
        if !base.is_empty() && !token.is_empty() {
            self.send(Cmd::UseCustomToken(provider, base, token));
        }
    }

    /// 新增一个备份 Git 账号（支持同一平台绑定多个备份账号、跨多平台热备、或多个自建 Gitea/Forgejo/GitLab 实例）。
    ///
    /// 绝不覆盖已有账号；所有活跃账号并行同步设备列表并在故障时自动切换。
    pub fn add_backup_account(
        &self,
        provider: Provider,
        base_url: Option<&str>,
        token: &str,
        label: Option<&str>,
    ) {
        let token = token.trim().to_owned();
        if token.is_empty() {
            return;
        }
        let base_url = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let label = label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(32).collect());
        self.send(Cmd::AddBackupAccount {
            provider,
            base_url,
            token,
            label,
        });
    }

    /// 按唯一账号键（`AccountInfo::key`）移除指定账号（内置平台、自建实例或任意备份槽位）。
    pub fn remove_account(&self, key: &str) {
        let key = key.trim();
        if !key.is_empty() {
            self.send(Cmd::RemoveAccount(key.to_owned()));
        }
    }

    /// 从所有可写的本人 Git 账号仓库及本地缓存中移除指定指纹的旧/失效设备记录。
    /// 支持完整 64 位十六进制指纹或唯一匹配的前缀（如前 12 位）。
    pub fn remove_device(&self, fingerprint_or_prefix: &str) -> Result<String, String> {
        let needle: String = fingerprint_or_prefix
            .trim()
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if needle.len() < 8 {
            return Err("请至少提供 8 位十六进制设备指纹前缀".to_owned());
        }
        let target = {
            let s = self.lock();
            if needle.len() == 64 && valid_hex(&needle) {
                needle
            } else {
                let mut matches: Vec<String> = s
                    .cache
                    .accounts
                    .values()
                    .filter(|a| !a.shared)
                    .flat_map(|a| a.devices.keys())
                    .filter(|fp| fp.starts_with(&needle))
                    .cloned()
                    .collect();
                matches.sort();
                matches.dedup();
                match matches.len() {
                    0 => return Err(format!("未在本人账号缓存中找到指纹前缀 `{needle}` 对应的设备")),
                    1 => matches.remove(0),
                    n => {
                        return Err(format!(
                            "指纹前缀 `{needle}` 匹配到 {n} 台设备，请提供更长的指纹前缀"
                        ));
                    }
                }
            }
        };
        if target == self.lock().me.fingerprint {
            return Err("不能通过 remove_device 删除当前本机记录".to_owned());
        }
        self.send(Cmd::RemoveDevice(target.clone()));
        Ok(target)
    }

    /// 不再使用某个账号：删除手动令牌并从该账号中移除本机。
    pub fn forget(&self, provider: Provider) {
        self.send(Cmd::Forget(provider));
    }

    /// 不再使用自建 Git 实例账号。
    pub fn forget_custom(&self) {
        self.send(Cmd::ForgetCustom);
    }

    /// 添加一个跨账号共享仓库（支持 `owner`、`owner/repo` 或 `gitee:owner/repo`）。
    ///
    /// 在 Git 平台给对方账号添加仓库协作者权限即可双向发现并跨网互联；移出协作者即撤销权限。
    pub fn add_shared_repo(&self, spec: &str) -> Result<(), String> {
        let validated = validate_shared_repo_spec(spec)?;
        let repo = SharedRepo::parse(&validated).ok_or_else(|| {
            "格式应为 对方账号/仓库名（例如 alice/rustflows-account 或 gitee:alice/team）"
                .to_owned()
        })?;
        {
            let mut s = self.lock();
            if !s.settings.shared_repos.contains(&repo) {
                s.settings.shared_repos.push(repo);
                s.save_settings();
                s.wake();
            }
        }
        self.sync();
        Ok(())
    }

    /// 移除一个跨账号共享仓库（同时清理其本地设备缓存与监听）。
    pub fn remove_shared_repo(&self, owner: &str, repo: &str) {
        let mut s = self.lock();
        let removed: Vec<String> = s
            .settings
            .shared_repos
            .iter()
            .filter(|r| r.owner == owner && r.repo == repo)
            .map(SharedRepo::cache_key)
            .collect();
        s.settings
            .shared_repos
            .retain(|r| !(r.owner == owner && r.repo == repo));
        for k in removed {
            s.cache.accounts.remove(&k);
            s.endpoints.remove(&k);
        }
        s.save_settings();
        s.save_cache();
        s.wake();
    }

    /// 调整 Git Issue 信令与密文通道时序参数（测试用）。
    pub fn set_tunnel_timing(&self, timing: TunnelTiming) {
        self.lock().timing = timing;
        self.hub_cv.notify_all();
    }

    /// 注册被控服务的 Git Issue 跨网接入监听（支持 STUN+UDP P2P 打洞与 Git 密文通道兜底）。
    ///
    /// 多个服务共用同一个后台轮询线程，不产生重复 API 请求。
    pub fn register_issue_listener(
        &self,
        service: &str,
        identity: Arc<Identity>,
        waker: Option<Waker>,
    ) -> Receiver<Link> {
        let (tx, rx) = mpsc::channel();
        {
            let mut s = self.lock();
            s.issue_listeners.insert(
                service.to_owned(),
                IssueListener {
                    identity,
                    tx,
                    waker,
                },
            );
        }
        self.hub_cv.notify_all();
        rx
    }

    /// 取消被控服务的 Git Issue 监听。
    pub fn unregister_issue_listener(&self, service: &str) {
        self.lock().issue_listeners.remove(service);
        self.hub_cv.notify_all();
    }

    /// 查找某个目标设备所属的首选 Git 仓库访问句柄（健康通道优先，多账号/多平台自动排序）。
    /// 若后台首轮同步尚未完成导致内存句柄尚未就绪，按需即时结合本地缓存与本机凭据构造句柄，
    /// 避免启动刚点连接就误报“没有可用的 Git 账号”。
    pub fn endpoint_for_peer(&self, peer: Fingerprint) -> Option<RepoEndpoint> {
        self.endpoints_for_peer(peer).into_iter().next()
    }

    /// 返回可用于联系目标设备的全部候选 Git 通道（按优先级排序：健康本人含目标 > 健康共享含目标 >
    /// 健康本人备用 > 降级通道兜底），供跨网建连自动故障切换。
    pub fn endpoints_for_peer(&self, peer: Fingerprint) -> Vec<RepoEndpoint> {
        self.labeled_endpoints_for_peer(peer)
            .into_iter()
            .map(|(_, ep)| ep)
            .collect()
    }

    fn labeled_endpoints_for_peer(&self, peer: Fingerprint) -> Vec<(String, RepoEndpoint)> {
        let hex = fingerprint_hex(peer);
        struct Candidate {
            tier: u8,
            key: String,
            owner: String,
            repo: String,
            shared: bool,
            endpoint: Option<RepoEndpoint>,
        }
        let mut candidates: Vec<Candidate> = {
            let s = self.lock();
            if !s.settings.enabled {
                return Vec::new();
            }
            let mut list = Vec::new();
            let mut seen_keys = HashSet::new();
            for (key, acc) in &s.cache.accounts {
                seen_keys.insert(key.clone());
                let has_peer = acc.devices.contains_key(&hex);
                let tier = match (acc.healthy, acc.shared, has_peer) {
                    (true, false, true) => 0,
                    (true, true, true) => 1,
                    (true, false, false) => 2,
                    (false, false, true) => 3,
                    (false, true, true) => 4,
                    _ => 5,
                };
                list.push(Candidate {
                    tier,
                    key: key.clone(),
                    owner: acc.login.clone(),
                    repo: acc.repo.clone(),
                    shared: acc.shared,
                    endpoint: s.endpoints.get(key).cloned(),
                });
            }
            for (key, ep) in &s.endpoints {
                if seen_keys.insert(key.clone()) {
                    let is_shared = key.starts_with("shared:");
                    list.push(Candidate {
                        tier: if is_shared { 5 } else { 2 },
                        key: key.clone(),
                        owner: ep.owner.clone(),
                        repo: ep.repo.clone(),
                        shared: is_shared,
                        endpoint: Some(ep.clone()),
                    });
                }
            }
            list
        };
        candidates.sort_by(|a, b| a.tier.cmp(&b.tier).then_with(|| a.key.cmp(&b.key)));

        let mut out = Vec::new();
        let mut hydrated_any = false;
        for c in candidates {
            let ep = match c.endpoint {
                Some(ep) => Some(ep),
                None => {
                    let h = self.hydrate_cached_endpoint(&c.key, &c.owner, &c.repo, c.shared);
                    if let Some(ep) = &h {
                        self.lock().endpoints.insert(c.key.clone(), ep.clone());
                        hydrated_any = true;
                    }
                    h
                }
            };
            if let Some(ep) = ep {
                let label = format!("{}({}/{})", c.key, ep.owner, ep.repo);
                out.push((label, ep));
            }
        }
        if hydrated_any {
            self.hub_cv.notify_all();
        }
        out
    }

    fn hydrate_cached_endpoint(
        &self,
        key: &str,
        owner: &str,
        repo: &str,
        is_shared: bool,
    ) -> Option<RepoEndpoint> {
        if owner.is_empty() || repo.is_empty() {
            return None;
        }
        let (dir, custom, slots, shared_account_key) = {
            let s = self.lock();
            let sr_key = if is_shared {
                s.settings
                    .shared_repos
                    .iter()
                    .find(|r| r.cache_key() == key)
                    .map(|r| r.account_key.clone())
                    .unwrap_or_default()
            } else {
                key.to_owned()
            };
            (
                s.dir.clone(),
                s.settings.custom.clone(),
                s.settings.slots.clone(),
                sr_key,
            )
        };
        let read_tok = |k: &str| {
            std::fs::read_to_string(token_path(&dir, k))
                .ok()
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
        };
        let resolve_slot = |slot: &AccountSlot| -> Option<(Provider, Option<String>, String)> {
            let p = Provider::from_key(&slot.provider)?;
            let token = read_tok(&slot.id)?;
            Some((p, slot.base_url.clone(), token))
        };
        let resolve_provider = |account_key: &str| -> Option<(Provider, Option<String>, String)> {
            if account_key == CUSTOM_KEY {
                let c = custom.as_ref()?;
                let p = Provider::from_key(&c.provider)?;
                let token = read_tok(CUSTOM_KEY)?;
                return Some((p, Some(c.base_url.clone()), token));
            }
            if let Some(slot) = slots.iter().find(|s| s.id == account_key) {
                return resolve_slot(slot);
            }
            if let Some(p) = Provider::from_key(account_key) {
                if let Some((token, _)) = token_for(&self.state, &self.discover, p) {
                    return Some((p, None, token));
                }
                if is_shared {
                    return slots
                        .iter()
                        .filter(|s| s.provider == account_key)
                        .find_map(resolve_slot);
                }
            }
            None
        };

        let (provider, base_url, token) = if shared_account_key.is_empty() {
            Provider::ALL
                .into_iter()
                .find_map(|p| resolve_provider(p.key()))
                .or_else(|| resolve_provider(CUSTOM_KEY))
                .or_else(|| slots.iter().find_map(resolve_slot))?
        } else {
            resolve_provider(&shared_account_key)?
        };
        Some(make_endpoint(
            &self.make,
            provider,
            base_url,
            token,
            owner.to_owned(),
            repo.to_owned(),
        ))
    }

    /// 经目标设备所在的全部 Git 仓库自动故障切换发起跨网连接：
    /// 优先健康通道（STUN + UDP P2P 打洞 → 可选中继 → Git Issue 密文兜底）；若某平台宕机、限流或超时，
    /// 自动无缝切换到下一个备用 Git 账号 / 备用平台。
    pub fn connect_via_git<F>(
        &self,
        service: &str,
        target_fp: Fingerprint,
        identity: &Identity,
        waker: Option<Waker>,
        mut relay_fallback: Option<F>,
    ) -> Result<Link, LinkError>
    where
        F: FnOnce() -> Result<Link, LinkError>,
    {
        let endpoints = self.labeled_endpoints_for_peer(target_fp);
        if endpoints.is_empty() {
            // 跨网中继独立于 Git 账号：无可用 Git 账号或账号发现关闭时，仍必须尝试已配置的密文中继。
            if let Some(try_relay) = relay_fallback.take() {
                return try_relay();
            }
            return Err(LinkError::Relay(
                "当前没有可用的 Git 账号用于跨网打洞或通道连接，且未配置可用的中继服务器".to_owned(),
            ));
        }
        let timing = self.lock().timing.clone();
        let mut failures = Vec::new();
        for (label, endpoint) in endpoints {
            match tunnel::connect_via_git_issue_mut(
                &endpoint,
                service,
                target_fp,
                identity,
                waker.clone(),
                &mut relay_fallback,
                &timing,
            ) {
                Ok(link) => return Ok(link),
                Err(LinkError::FingerprintMismatch) => {
                    return Err(LinkError::FingerprintMismatch);
                }
                Err(e) => failures.push(format!("{label}：{e}")),
            }
        }
        // 若所有 Git 通道均因信令失败/超时而提前返回，且尚未尝试过中继，则独立回退到中继服务器。
        if let Some(try_relay) = relay_fallback.take() {
            match try_relay() {
                Ok(link) => return Ok(link),
                Err(LinkError::FingerprintMismatch) => {
                    return Err(LinkError::FingerprintMismatch);
                }
                Err(relay_err) => failures.push(format!("密文中继：{relay_err}")),
            }
        }
        Err(LinkError::Relay(format!(
            "全部跨网通道均连接失败（{}）",
            failures.join("；")
        )))
    }

    /// 设置本机登记的中继服务器地址（不含口令）；变化时同步到账号设备目录。
    pub fn set_relay(&self, relay: Option<&str>) {
        let next = relay
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let changed = {
            let mut s = self.lock();
            if s.me.relay == next {
                false
            } else {
                s.me.relay = next;
                true
            }
        };
        if changed {
            self.sync();
        }
    }

    /// 本机正在提供的服务（例如 `kvm` 的监听端口）。变化时同步到账号。
    pub fn set_service(&self, name: &str, port: Option<u16>) {
        let changed = {
            let mut s = self.lock();
            let before = s.me.services.get(name).copied();
            match port {
                Some(p) => s.me.services.insert(name.to_owned(), p),
                None => s.me.services.remove(name),
            };
            s.me.addrs = lan_addresses();
            before != port
        };
        if changed {
            self.sync();
        }
    }

    /// 对方是否是本人同一账号中的其他设备（不含跨账号共享仓库设备；多通道按最新时间戳合并）。
    ///
    /// 若该设备指纹已被当前签名账号策略撤销，则始终返回 `None`。
    pub fn same_account(&self, peer: Fingerprint) -> Option<DeviceRecord> {
        let s = self.lock();
        if !s.settings.enabled || s.policy.is_revoked(peer) {
            return None;
        }
        let hex = fingerprint_hex(peer);
        if hex == s.me.fingerprint {
            return None;
        }
        let mut best: Option<DeviceRecord> = None;
        for a in s.cache.accounts.values().filter(|a| !a.shared) {
            if let Some((_, rec)) = a
                .devices
                .get(&hex)
                .filter(|(_, r)| r.owner.as_deref().is_none_or(|o| o == a.login))
            {
                match &mut best {
                    Some(cur) => merge_device_record(cur, rec),
                    None => best = Some(rec.clone()),
                }
            }
        }
        best
    }

    /// 对方是否是跨账号共享仓库中的协作设备（已固定公钥指纹，但仍需本机显式同意）。
    pub fn shared_peer(&self, peer: Fingerprint) -> Option<DeviceRecord> {
        let s = self.lock();
        if !s.settings.enabled {
            return None;
        }
        let hex = fingerprint_hex(peer);
        if hex == s.me.fingerprint {
            return None;
        }
        let mut best: Option<DeviceRecord> = None;
        for a in s.cache.accounts.values().filter(|a| a.shared) {
            if let Some((_, rec)) = a.devices.get(&hex) {
                match &mut best {
                    Some(cur) => merge_device_record(cur, rec),
                    None => best = Some(rec.clone()),
                }
            }
        }
        best
    }

    /// 对方是本人账号的设备，且本机允许它直接控制（跨账号共享仓库设备绝不静默自动同意）。
    pub fn auto_accept(&self, peer: Fingerprint) -> Option<DeviceRecord> {
        if !self.lock().settings.auto_accept {
            return None;
        }
        self.same_account(peer)
    }

    /// 指定设备公钥指纹是否已被当前账号签名策略撤销。
    pub fn is_fingerprint_revoked(&self, fp: Fingerprint) -> bool {
        self.lock().policy.is_revoked(fp)
    }

    /// 当前已加载账号签名策略的摘要快照。
    pub fn policy_summary(&self) -> PolicySummary {
        self.lock().policy.summary()
    }
}

fn worker(
    state: Arc<Mutex<State>>,
    hub_cv: Arc<Condvar>,
    rx: Receiver<Cmd>,
    discover: Arc<Mutex<Box<Discover>>>,
    make: Arc<MakeApi>,
) {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    // 第一次同步由使用方触发（例如插件的定时驱动），之后定期同步。
    let mut started = false;
    loop {
        let (cmd, from_queue) = match rx.recv_timeout(PERIOD) {
            Ok(cmd) => (cmd, true),
            Err(RecvTimeoutError::Timeout) if started => (Cmd::Sync, false),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        started = true;
        {
            let mut s = lock();
            if !s.settings.enabled && matches!(cmd, Cmd::Sync) {
                if from_queue {
                    s.pending_cmds = s.pending_cmds.saturating_sub(1);
                    s.wake();
                }
                continue;
            }
            s.busy = true;
            s.wake();
        }
        let error = match cmd {
            Cmd::Sync => sync_all(&state, &discover, &make),
            Cmd::UseToken(p, t) => {
                let dir = {
                    let mut s = lock();
                    s.settings.ignored.retain(|k| k != p.key());
                    s.save_settings();
                    s.dir.clone()
                };
                match write_private(&token_path(&dir, p.key()), &t) {
                    Ok(()) => sync_all(&state, &discover, &make),
                    Err(e) => Some(format!("无法保存令牌：{e}")),
                }
            }
            Cmd::UseCustomToken(p, base_url, t) => {
                let dir = {
                    let mut s = lock();
                    s.settings.custom = Some(CustomGit {
                        provider: p.key().to_owned(),
                        base_url,
                    });
                    s.save_settings();
                    s.dir.clone()
                };
                match write_private(&token_path(&dir, CUSTOM_KEY), &t) {
                    Ok(()) => sync_all(&state, &discover, &make),
                    Err(e) => Some(format!("无法保存令牌：{e}")),
                }
            }
            Cmd::AddBackupAccount {
                provider,
                base_url,
                token,
                label,
            } => {
                let (dir, slot_id) = {
                    let mut s = lock();
                    let mut id = String::new();
                    while id.is_empty() || s.settings.slots.iter().any(|x| x.id == id) {
                        s.settings.next_slot_id = s.settings.next_slot_id.saturating_add(1);
                        id = format!("slot-{}", s.settings.next_slot_id);
                    }
                    s.settings.slots.push(AccountSlot {
                        id: id.clone(),
                        provider: provider.key().to_owned(),
                        base_url,
                        label,
                    });
                    s.save_settings();
                    (s.dir.clone(), id)
                };
                match write_private(&token_path(&dir, &slot_id), &token) {
                    Ok(()) => sync_all(&state, &discover, &make),
                    Err(e) => Some(format!("无法保存令牌：{e}")),
                }
            }
            Cmd::RemoveAccount(key) => remove_account_cmd(&state, &discover, &*make, &key),
            Cmd::RemoveDevice(fp) => remove_device_cmd(&state, &discover, &*make, &fp),
            Cmd::Forget(p) => forget(&state, &discover, &*make, p),
            Cmd::ForgetCustom => forget_custom(&state, &*make),
        };
        let mut s = lock();
        s.busy = false;
        if from_queue {
            s.pending_cmds = s.pending_cmds.saturating_sub(1);
        }
        s.error = error;
        s.wake();
        drop(s);
        hub_cv.notify_all();
    }
}

fn token_for(
    state: &Arc<Mutex<State>>,
    discover: &Arc<Mutex<Box<Discover>>>,
    p: Provider,
) -> Option<(String, &'static str)> {
    let (dir, ignored) = {
        let s = state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            s.dir.clone(),
            s.settings.ignored.iter().any(|k| k == p.key()),
        )
    };
    if ignored {
        return None;
    }
    if let Some(t) = std::fs::read_to_string(token_path(&dir, p.key()))
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
    {
        return Some((t, "token"));
    }
    let found = discover
        .lock()
        .unwrap_or_else(PoisonError::into_inner)(p);
    found.map(|t| (t, "git"))
}

fn make_endpoint(
    make: &Arc<MakeApi>,
    provider: Provider,
    base_url: Option<String>,
    token: String,
    owner: String,
    repo: String,
) -> RepoEndpoint {
    let make = make.clone();
    RepoEndpoint {
        owner,
        repo,
        make: Arc::new(move || make(provider, base_url.as_deref(), token.clone())),
    }
}

struct SyncJob {
    key: String,
    provider: Provider,
    base_url: Option<String>,
    token: String,
    source: &'static str,
    display: String,
    create_on_fail: bool,
}

/// 并行同步全部平台、多备份账号、多个自建 Git 实例与跨账号共享仓库。
/// 任意单个平台宕机或限流都不会阻塞其他备用通道，且保留失效通道的最后一份设备缓存。
fn sync_all(
    state: &Arc<Mutex<State>>,
    discover: &Arc<Mutex<Box<Discover>>>,
    make: &Arc<MakeApi>,
) -> Option<String> {
    let mut own_jobs: Vec<SyncJob> = Vec::new();
    for p in Provider::ALL {
        let Some((token, source)) = token_for(state, discover, p) else {
            // 本机已不再登录该平台：不再信任其中的设备。
            let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
            s.endpoints.remove(p.key());
            if s.cache.accounts.remove(p.key()).is_some() {
                s.save_cache();
            }
            continue;
        };
        own_jobs.push(SyncJob {
            key: p.key().to_owned(),
            provider: p,
            base_url: None,
            token,
            source,
            display: p.label().to_owned(),
            create_on_fail: false,
        });
    }

    let (dir, custom, slots, shared_repos) = {
        let s = state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            s.dir.clone(),
            s.settings.custom.clone(),
            s.settings.slots.clone(),
            s.settings.shared_repos.clone(),
        )
    };
    let read_tok = |k: &str| {
        std::fs::read_to_string(token_path(&dir, k))
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
    };
    if let Some(c) = custom
        && let Some(p) = Provider::from_key(&c.provider)
        && let Some(token) = read_tok(CUSTOM_KEY)
    {
        own_jobs.push(SyncJob {
            key: CUSTOM_KEY.to_owned(),
            provider: p,
            base_url: Some(c.base_url.clone()),
            token,
            source: "token",
            display: format!("{}（{}）", p.label(), c.base_url),
            create_on_fail: true,
        });
    }
    for slot in &slots {
        let Some(p) = Provider::from_key(&slot.provider) else {
            continue;
        };
        let Some(token) = read_tok(&slot.id) else {
            continue;
        };
        let display = match (&slot.label, &slot.base_url) {
            (Some(lbl), Some(url)) => format!("{lbl}（{url}）"),
            (Some(lbl), None) => format!("{lbl}（{}）", p.label()),
            (None, Some(url)) => format!("{}（{url}）", p.label()),
            (None, None) => format!("{} 备用", p.label()),
        };
        own_jobs.push(SyncJob {
            key: slot.id.clone(),
            provider: p,
            base_url: slot.base_url.clone(),
            token,
            source: "token",
            display,
            create_on_fail: true,
        });
    }

    // 所有本人账号与备份平台并行同步：一个平台挂掉或超时绝不拖慢其他热备通道。
    let own_results: Vec<(SyncJob, Result<SyncOutcome, ProviderError>)> = thread::scope(|scope| {
        let handles: Vec<_> = own_jobs
            .into_iter()
            .map(|job| {
                scope.spawn(move || {
                    let api = make(job.provider, job.base_url.as_deref(), job.token.clone());
                    let res = sync_one(state, &*api, &job.key, job.source, None);
                    (job, res)
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });

    let mut errors = Vec::new();
    let mut present_policies: Vec<Vec<u8>> = Vec::new();
    let mut any_policy_missing = false;
    let mut any_policy_or_own_error = false;
    // 本轮健康账号凭据（account_key -> (provider, base_url, token)），供共享仓库复用。
    let mut active_creds: BTreeMap<String, (Provider, Option<String>, String)> = BTreeMap::new();
    for (job, res) in own_results {
        match res {
            Ok(outcome) => {
                match outcome.policy {
                    Some(PolicyFetch::Present(bytes)) => present_policies.push(bytes),
                    Some(PolicyFetch::Missing) => any_policy_missing = true,
                    Some(PolicyFetch::Error) => any_policy_or_own_error = true,
                    None => {}
                }
                let ep = make_endpoint(
                    make,
                    job.provider,
                    job.base_url.clone(),
                    job.token.clone(),
                    outcome.owner,
                    REPO.to_owned(),
                );
                state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .endpoints
                    .insert(job.key.clone(), ep);
                active_creds.insert(job.key, (job.provider, job.base_url, job.token));
            }
            Err(ProviderError::Unauthorized) if job.source == "git" => {
                // 本机的 git 登录不能用于接口（例如 Gitee 保存的是账号密码）：忽略该平台。
                let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
                s.endpoints.remove(&job.key);
                if s.cache.accounts.remove(&job.key).is_some() {
                    s.save_cache();
                }
            }
            Err(e) => {
                let msg = e.to_string();
                let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(acc) = s.cache.accounts.get_mut(&job.key) {
                    acc.healthy = false;
                    acc.last_error = Some(msg.clone());
                    s.save_cache();
                } else if job.create_on_fail {
                    s.cache.accounts.insert(
                        job.key.clone(),
                        CachedAccount {
                            login: String::new(),
                            repo: REPO.to_owned(),
                            source: job.source.to_owned(),
                            shared: false,
                            devices: BTreeMap::new(),
                            own: None,
                            healthy: false,
                            last_ok_unix: 0,
                            last_error: Some(msg.clone()),
                        },
                    );
                    s.save_cache();
                }
                any_policy_or_own_error = true;
                errors.push(format!("{}：{msg}", job.display));
            }
        }
    }

    if !present_policies.is_empty() {
        // 多通道同时存在 policy.json 时优先取声明版本最高的候选，避免滞后备份误报回滚。
        present_policies.sort_by_key(|bytes| std::cmp::Reverse(control::peek_policy_revision(bytes).unwrap_or(0)));
        if let Some(bytes) = present_policies.first() {
            let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    let _ = s.policy.apply_json(text, unix_now());
                }
                Err(_) => {
                    let _ = s.policy.apply_json("", unix_now());
                }
            }
        }
    } else if any_policy_missing && !any_policy_or_own_error {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .policy
            .record_missing();
    }

    // 并行同步跨账号共享仓库（精确匹配 account_key，未命中时按平台类型回退到健康备份槽位）。
    let shared_jobs: Vec<(SharedRepo, Provider, Option<String>, String)> = shared_repos
        .into_iter()
        .filter_map(|sr| {
            let cred = if sr.account_key.is_empty() {
                active_creds.values().next()
            } else {
                active_creds.get(&sr.account_key).or_else(|| {
                    active_creds
                        .values()
                        .find(|(p, _, _)| p.key() == sr.account_key)
                })
            }?;
            Some((sr, cred.0, cred.1.clone(), cred.2.clone()))
        })
        .collect();

    let shared_results: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = shared_jobs
            .into_iter()
            .map(|(sr, p, base_url, token)| {
                scope.spawn(move || {
                    let cache_key = sr.cache_key();
                    let api = make(p, base_url.as_deref(), token.clone());
                    let res = sync_one(
                        state,
                        &*api,
                        &cache_key,
                        "shared",
                        Some((&sr.owner, &sr.repo)),
                    );
                    (sr, cache_key, p, base_url, token, res)
                })
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });

    for (sr, cache_key, p, base_url, token, res) in shared_results {
        match res {
            Ok(_) => {
                let ep = make_endpoint(make, p, base_url, token, sr.owner, sr.repo);
                state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .endpoints
                    .insert(cache_key, ep);
            }
            Err(e) => {
                let msg = e.to_string();
                let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(acc) = s.cache.accounts.get_mut(&cache_key) {
                    acc.healthy = false;
                    acc.last_error = Some(msg.clone());
                    s.save_cache();
                }
                errors.push(format!("共享仓库 {}/{}：{msg}", sr.owner, sr.repo));
            }
        }
    }

    let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
    s.synced_at = Some(Instant::now());
    (!errors.is_empty()).then(|| errors.join("；"))
}

fn own_path(fp: &str) -> String {
    format!("{DEVICES_DIR}/{fp}.json")
}

enum PolicyFetch {
    Present(Vec<u8>),
    Missing,
    Error,
}

struct SyncOutcome {
    owner: String,
    policy: Option<PolicyFetch>,
}

fn sync_one(
    state: &Arc<Mutex<State>>,
    api: &dyn RepoApi,
    cache_key: &str,
    source: &str,
    shared_target: Option<(&str, &str)>,
) -> Result<SyncOutcome, ProviderError> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let is_shared = shared_target.is_some();
    let (owner, repo_name, my_login) = match shared_target {
        Some((o, r)) => (o.to_owned(), r.to_owned(), api.login().ok()),
        None => {
            let login = api.login()?;
            api.ensure_private_repo(&login, REPO, REPO_DESCRIPTION)?;
            (login.clone(), REPO.to_owned(), Some(login))
        }
    };
    let current_addrs = lan_addresses();
    let (me, previous, publish_self) = {
        let mut s = lock();
        s.me.addrs = current_addrs;
        let mut mine_rec = s.me.clone();
        mine_rec.owner = my_login;
        let prev = s
            .cache
            .accounts
            .get(cache_key)
            .filter(|a| a.login == owner && a.repo == repo_name)
            .cloned()
            .unwrap_or_default();
        (mine_rec, prev, s.publish_self)
    };
    let mine = format!("{}.json", me.fingerprint);
    let mut files = api.list(&owner, &repo_name, DEVICES_DIR)?;

    // 本机记录：仅在允许发布模式，且内容变化、远端缺失或被改动、或超过一天时写入。
    let remote_own = files.iter().find(|f| f.name == mine).map(|f| f.sha.clone());
    let fresh = previous.own.as_ref().is_some_and(|(sha, rec)| {
        Some(sha) == remote_own.as_ref()
            && rec.same_content(&me)
            && unix_now().saturating_sub(rec.updated) < 86_400
    });
    let mut own = previous.own.clone();
    if publish_self && !me.fingerprint.is_empty() && !fresh {
        let record = DeviceRecord {
            updated: unix_now(),
            ..me.clone()
        };
        let body = serde_json::to_vec_pretty(&record).unwrap_or_default();
        let message = format!("更新设备 {}", record.name);
        let path = own_path(&me.fingerprint);
        let write_res = match api.write(
            &owner,
            &repo_name,
            &path,
            &body,
            remote_own.as_deref(),
            &message,
        ) {
            Err(ProviderError::Conflict) => {
                // 远端在列出后被修改：取最新版本再写一次。
                let (_, sha) = api.read(&owner, &repo_name, &path)?;
                api.write(&owner, &repo_name, &path, &body, Some(&sha), &message)
            }
            other => other,
        };
        match write_res {
            Ok(()) => {
                files = api.list(&owner, &repo_name, DEVICES_DIR)?;
                let sha = files
                    .iter()
                    .find(|f| f.name == mine)
                    .map(|f| f.sha.clone())
                    .unwrap_or_default();
                own = Some((sha, record));
            }
            // 跨账号共享仓库若仅有只读权限，仍继续读取对方的设备列表。
            Err(ProviderError::Forbidden(_)) if is_shared => {}
            Err(e) => return Err(e),
        }
    }

    // 其他设备：只读取有变化的文件。文件名必须是指纹，内容中的指纹必须与文件名一致。
    let mut devices = BTreeMap::new();
    for f in files.iter().take(MAX_DEVICES) {
        let Some(fp) = f.name.strip_suffix(".json").filter(|s| valid_hex(s)) else {
            continue;
        };
        if let Some((sha, rec)) = previous.devices.get(fp)
            && *sha == f.sha
        {
            devices.insert(fp.to_owned(), (sha.clone(), rec.clone()));
            continue;
        }
        let (bytes, sha) = api.read(&owner, &repo_name, &format!("{DEVICES_DIR}/{}", f.name))?;
        if let Ok(mut rec) = serde_json::from_slice::<DeviceRecord>(&bytes) {
            rec.fingerprint.make_ascii_lowercase();
            if rec.fingerprint == fp {
                rec.name = rec.name.chars().take(64).collect();
                rec.addrs.truncate(8);
                devices.insert(fp.to_owned(), (sha, rec));
            }
        }
    }

    // 仅从本人账号仓库读取可选的 policy.json（绝不从跨账号共享仓库加载账号策略）。
    let policy = if is_shared {
        None
    } else {
        Some(match api.read(&owner, &repo_name, control::POLICY_FILE) {
            Ok((bytes, _)) => PolicyFetch::Present(bytes),
            Err(ProviderError::NotFound) => PolicyFetch::Missing,
            Err(_) => PolicyFetch::Error,
        })
    };

    let mut s = lock();
    s.cache.accounts.insert(
        cache_key.to_owned(),
        CachedAccount {
            login: owner.clone(),
            repo: repo_name,
            source: source.to_owned(),
            shared: is_shared,
            devices,
            own,
            healthy: true,
            last_ok_unix: unix_now(),
            last_error: None,
        },
    );
    s.save_cache();
    Ok(SyncOutcome { owner, policy })
}

/// 多平台并发 Git Issue 轮询中心：
/// - 按 `(account_key, owner, repo)` 去重（同一用户名横跨 GitHub/Gitee/自建 Gitea 时全部独立监听）；
/// - 并行轮询所有健康通道，发现发往本机的邀约后立即派发接管，绝不被单个宕机/超时的平台拖慢；
/// - 单个通道连续失败时自动指数退避（最多 60s），恢复后立即清零退避。
fn issue_hub_loop(state: Arc<Mutex<State>>, cv: Arc<Condvar>) {
    let handled: Mutex<HashSet<(String, String, String, String)>> = Mutex::new(HashSet::new());
    let backoff: Mutex<HashMap<String, (u32, Instant)>> = Mutex::new(HashMap::new());
    // 跨轮询周期复用 RepoApi 实例：保持 HTTPS TCP/TLS 长连接复用与 ETag 条件缓存（304 零正文、免限流）。
    type ApiPoolKey = (String, String, String, usize);
    let mut api_pool: HashMap<ApiPoolKey, Box<dyn RepoApi>> = HashMap::new();
    loop {
        let (my_fp16, endpoints, timing, services) = {
            let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                let ready = s.settings.enabled
                    && !s.issue_listeners.is_empty()
                    && !s.endpoints.is_empty()
                    && s.me.fingerprint.len() >= 16;
                if ready {
                    break;
                }
                s = match cv.wait_timeout(s, Duration::from_secs(10)) {
                    Ok((g, _)) => g,
                    Err(e) => e.into_inner().0,
                };
            }
            let fp16: String = s.me.fingerprint.chars().take(16).collect();
            let eps: Vec<(String, RepoEndpoint)> = s
                .endpoints
                .iter()
                .map(|(k, ep)| (k.clone(), ep.clone()))
                .collect();
            let timing = s.timing.clone();
            let services: Vec<String> = s.issue_listeners.keys().cloned().collect();
            (fp16, eps, timing, services)
        };

        let active_keys: HashSet<ApiPoolKey> = endpoints
            .iter()
            .map(|(k, ep)| {
                (
                    k.clone(),
                    ep.owner.clone(),
                    ep.repo.clone(),
                    Arc::as_ptr(&ep.make) as *const () as usize,
                )
            })
            .collect();
        api_pool.retain(|k, _| active_keys.contains(k));

        // 按 (account_key, owner, repo) 去重，同时跳过处于退避窗口内的异常通道。
        let now = Instant::now();
        let mut polled: HashSet<(String, String, String)> = HashSet::new();
        let ready_eps: Vec<(String, RepoEndpoint, ApiPoolKey, Box<dyn RepoApi>)> = {
            let bo = backoff.lock().unwrap_or_else(PoisonError::into_inner);
            endpoints
                .into_iter()
                .filter_map(|(key, ep)| {
                    if !polled.insert((key.clone(), ep.owner.clone(), ep.repo.clone())) {
                        return None;
                    }
                    if bo.get(&key).is_some_and(|(_, until)| now < *until) {
                        return None;
                    }
                    let pool_key = (
                        key.clone(),
                        ep.owner.clone(),
                        ep.repo.clone(),
                        Arc::as_ptr(&ep.make) as *const () as usize,
                    );
                    let api = api_pool.remove(&pool_key).unwrap_or_else(|| (ep.make)());
                    Some((key, ep, pool_key, api))
                })
                .collect()
        };

        let returned: Vec<(ApiPoolKey, Box<dyn RepoApi>)> = thread::scope(|scope| {
            let handles: Vec<_> = ready_eps
                .into_iter()
                .map(|(key, ep, pool_key, api)| {
                    let state = &state;
                    let handled = &handled;
                    let backoff = &backoff;
                    let my_fp16 = &my_fp16;
                    let services = &services;
                    let timing = &timing;
                    scope.spawn(move || {
                        let issues = match api.list_open_issues(&ep.owner, &ep.repo) {
                            Ok(list) => {
                                backoff
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .remove(&key);
                                list
                            }
                            Err(_) => {
                                let mut bo =
                                    backoff.lock().unwrap_or_else(PoisonError::into_inner);
                                let fails = bo.get(&key).map_or(1, |(n, _)| n.saturating_add(1));
                                let mult = 1u32 << fails.min(4);
                                let delay = timing
                                    .issue_poll
                                    .saturating_mul(mult)
                                    .min(Duration::from_secs(60));
                                bo.insert(key, (fails, Instant::now() + delay));
                                return (pool_key, api);
                            }
                        };
                        for issue in issues {
                            let Some(offer) = tunnel::parse_offer_title(&issue.title) else {
                                continue;
                            };
                            if offer.target_fp16 != *my_fp16 || !services.contains(&offer.service) {
                                continue;
                            }
                            {
                                let mut h = handled.lock().unwrap_or_else(PoisonError::into_inner);
                                let dedup = (
                                    key.clone(),
                                    ep.owner.clone(),
                                    ep.repo.clone(),
                                    issue.number.clone(),
                                );
                                if !h.insert(dedup) {
                                    continue;
                                }
                                if h.len() > 2048 {
                                    h.clear();
                                }
                            }
                            let listener = {
                                let s = state.lock().unwrap_or_else(PoisonError::into_inner);
                                s.issue_listeners
                                    .get(&offer.service)
                                    .map(|l| (l.identity.clone(), l.tx.clone(), l.waker.clone()))
                            };
                            let Some((identity, tx, waker)) = listener else {
                                continue;
                            };
                            let ep_clone = ep.clone();
                            let timing_clone = timing.clone();
                            let _ = thread::Builder::new()
                                .name(format!("rf-issue-acc-{}", offer.service))
                                .spawn(move || {
                                    if let Some(link) = tunnel::accept_incoming_issue(
                                        ep_clone,
                                        issue,
                                        offer,
                                        identity,
                                        waker.clone(),
                                        timing_clone,
                                    ) {
                                        let _ = tx.send(link);
                                        if let Some(w) = waker {
                                            w();
                                        }
                                    }
                                });
                        }
                        (pool_key, api)
                    })
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for (k, api) in returned {
            api_pool.insert(k, api);
        }

        let s = state.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = cv.wait_timeout(s, timing.issue_poll);
    }
}

fn shares_non_loopback_ipv4(a: &[String], b: &[String]) -> bool {
    a.iter().any(|addr| {
        addr.parse::<std::net::IpAddr>()
            .ok()
            .is_some_and(|ip| match ip {
                std::net::IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => {
                    b.iter().any(|other| other == addr)
                }
                _ => false,
            })
    })
}

fn is_local_host_shadow(rec: &DeviceRecord, me: &DeviceRecord) -> bool {
    if rec.fingerprint == me.fingerprint {
        return false;
    }
    if rec.name.trim().is_empty() || rec.name != me.name || rec.os != me.os {
        return false;
    }
    shares_non_loopback_ipv4(&rec.addrs, &me.addrs)
}

fn device_service_score(rec: &DeviceRecord) -> u8 {
    let mut score = 0u8;
    if rec.services.contains_key("desktop") {
        score += 4;
    }
    if rec.services.contains_key("kvm") {
        score += 2;
    }
    if rec.services.contains_key("terminal") {
        score += 1;
    }
    score
}

/// 在本人账号的一组非本机记录中识别“同一物理远端主机”的重复旧指纹影子：
/// 当两条记录同名、同系统、同拥有者且共享同一非回环局域网 IPv4 时，保留服务最完整、时间戳最新的主记录，
/// 其余标记为重复旧记录。
fn remote_host_shadow_fingerprints(records: &[DeviceRecord]) -> HashSet<String> {
    let mut shadows = HashSet::new();
    for i in 0..records.len() {
        for j in (i + 1)..records.len() {
            let a = &records[i];
            let b = &records[j];
            if a.name.trim().is_empty()
                || a.name != b.name
                || a.os != b.os
                || a.owner != b.owner
                || !shares_non_loopback_ipv4(&a.addrs, &b.addrs)
            {
                continue;
            }
            let key_a = (device_service_score(a), a.updated, a.fingerprint.as_str());
            let key_b = (device_service_score(b), b.updated, b.fingerprint.as_str());
            if key_a >= key_b {
                shadows.insert(b.fingerprint.clone());
            } else {
                shadows.insert(a.fingerprint.clone());
            }
        }
    }
    shadows
}

fn remove_device_cmd(
    state: &Arc<Mutex<State>>,
    discover: &Arc<Mutex<Box<Discover>>>,
    make: &MakeApi,
    target_fp: &str,
) -> Option<String> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let (dir, custom, slots) = {
        let s = lock();
        (
            s.dir.clone(),
            s.settings.custom.clone(),
            s.settings.slots.clone(),
        )
    };
    let filename = format!("{target_fp}.json");
    let path = own_path(target_fp);
    let mut errors = Vec::new();

    let mut delete_from = |label: String, api: Box<dyn RepoApi>| {
        let result = api.login().and_then(|login| {
            let files = api.list(&login, REPO, DEVICES_DIR)?;
            if let Some(f) = files.iter().find(|f| f.name == filename) {
                api.delete(&login, REPO, &path, &f.sha, "移除过期设备记录")?;
            }
            Ok(())
        });
        if let Err(e) = result {
            errors.push(format!("{label}：{e}"));
        }
    };

    for p in Provider::ALL {
        if let Some((token, _)) = token_for(state, discover, p) {
            delete_from(p.label().to_owned(), make(p, None, token));
        }
    }
    if let Some(c) = &custom
        && let Some(p) = Provider::from_key(&c.provider)
        && let Ok(token) = std::fs::read_to_string(token_path(&dir, CUSTOM_KEY))
        && !token.trim().is_empty()
    {
        delete_from(
            c.base_url.clone(),
            make(p, Some(&c.base_url), token.trim().to_owned()),
        );
    }
    for slot in &slots {
        if let Some(p) = Provider::from_key(&slot.provider)
            && let Ok(token) = std::fs::read_to_string(token_path(&dir, &slot.id))
            && !token.trim().is_empty()
        {
            let label = slot
                .label
                .as_deref()
                .or(slot.base_url.as_deref())
                .unwrap_or(p.label())
                .to_owned();
            delete_from(label, make(p, slot.base_url.as_deref(), token.trim().to_owned()));
        }
    }

    let mut s = lock();
    for acc in s.cache.accounts.values_mut().filter(|a| !a.shared) {
        acc.devices.remove(target_fp);
    }
    s.save_cache();
    if errors.is_empty() {
        None
    } else {
        Some(format!("部分通道未能移除设备：{}", errors.join("；")))
    }
}

fn remove_account_cmd(
    state: &Arc<Mutex<State>>,
    discover: &Arc<Mutex<Box<Discover>>>,
    make: &MakeApi,
    key: &str,
) -> Option<String> {
    if key == CUSTOM_KEY {
        return forget_custom(state, make);
    }
    if let Some(p) = Provider::from_key(key) {
        return forget(state, discover, make, p);
    }
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let (dir, slot, fp) = {
        let s = lock();
        let slot = s.settings.slots.iter().find(|x| x.id == key).cloned();
        (s.dir.clone(), slot, s.me.fingerprint.clone())
    };
    let mut error = None;
    if let Some(slot) = &slot
        && let Some(p) = Provider::from_key(&slot.provider)
        && let Ok(token) = std::fs::read_to_string(token_path(&dir, &slot.id))
        && !token.trim().is_empty()
    {
        let api = make(p, slot.base_url.as_deref(), token.trim().to_owned());
        let result = api.login().and_then(|login| {
            let files = api.list(&login, REPO, DEVICES_DIR)?;
            if let Some(f) = files.iter().find(|f| f.name == format!("{fp}.json")) {
                api.delete(&login, REPO, &own_path(&fp), &f.sha, "移除设备")?;
            }
            Ok(())
        });
        if let Err(e) = result {
            let name = slot
                .label
                .as_deref()
                .or(slot.base_url.as_deref())
                .unwrap_or(p.label());
            error = Some(format!("没能从 {name} 移除本机：{e}"));
        }
    }
    let mut s = lock();
    let _ = std::fs::remove_file(token_path(&s.dir, key));
    s.settings.slots.retain(|x| x.id != key);
    s.cache.accounts.remove(key);
    s.endpoints.remove(key);
    s.save_cache();
    s.save_settings();
    error
}

fn forget(
    state: &Arc<Mutex<State>>,
    discover: &Arc<Mutex<Box<Discover>>>,
    make: &MakeApi,
    p: Provider,
) -> Option<String> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let mut error = None;
    if let Some((token, _)) = token_for(state, discover, p) {
        let api = make(p, None, token);
        let fp = lock().me.fingerprint.clone();
        let result = api.login().and_then(|login| {
            let files = api.list(&login, REPO, DEVICES_DIR)?;
            if let Some(f) = files.iter().find(|f| f.name == format!("{fp}.json")) {
                api.delete(&login, REPO, &own_path(&fp), &f.sha, "移除设备")?;
            }
            Ok(())
        });
        if let Err(e) = result {
            error = Some(format!("没能从 {} 账号中移除本机：{e}", p.label()));
        }
    }
    let mut s = lock();
    let _ = std::fs::remove_file(token_path(&s.dir, p.key()));
    s.cache.accounts.remove(p.key());
    s.endpoints.remove(p.key());
    s.save_cache();
    // 不再自动使用本机 git 对该平台的登录，直到用户重新登录。
    if !s.settings.ignored.iter().any(|k| k == p.key()) {
        s.settings.ignored.push(p.key().to_owned());
    }
    s.save_settings();
    error
}

fn forget_custom(state: &Arc<Mutex<State>>, make: &MakeApi) -> Option<String> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let (dir, custom, fp) = {
        let s = lock();
        (s.dir.clone(), s.settings.custom.clone(), s.me.fingerprint.clone())
    };
    let mut error = None;
    if let Some(c) = &custom
        && let Some(p) = Provider::from_key(&c.provider)
        && let Ok(token) = std::fs::read_to_string(token_path(&dir, CUSTOM_KEY))
        && !token.trim().is_empty()
    {
        let api = make(p, Some(&c.base_url), token.trim().to_owned());
        let result = api.login().and_then(|login| {
            let files = api.list(&login, REPO, DEVICES_DIR)?;
            if let Some(f) = files.iter().find(|f| f.name == format!("{fp}.json")) {
                api.delete(&login, REPO, &own_path(&fp), &f.sha, "移除设备")?;
            }
            Ok(())
        });
        if let Err(e) = result {
            error = Some(format!("没能从 {} 移除本机：{e}", c.base_url));
        }
    }
    let mut s = lock();
    let _ = std::fs::remove_file(token_path(&s.dir, CUSTOM_KEY));
    s.settings.custom = None;
    s.cache.accounts.remove(CUSTOM_KEY);
    s.endpoints.remove(CUSTOM_KEY);
    s.save_cache();
    s.save_settings();
    error
}

mod control;
pub mod memory;
pub mod tunnel;

#[cfg(test)]
mod tests;
