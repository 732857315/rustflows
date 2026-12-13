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

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rf_git_provider::{HttpRepo, Provider, ProviderError, RepoApi};
use rf_link::{Fingerprint, Identity};
use serde::{Deserialize, Serialize};

pub use rf_git_provider::Provider as AccountProvider;

/// 账号中的私有仓库名。
pub const REPO: &str = "rustflows-account";
/// 设备目录。
pub const DEVICES_DIR: &str = "devices";
const REPO_DESCRIPTION: &str = "RustFlows 设备目录（由 RustFlows 自动维护）";
/// 定期同步间隔。
const PERIOD: Duration = Duration::from_secs(5 * 60);
/// 一个账号最多读取的设备数。
const MAX_DEVICES: usize = 128;

/// 有新状态时调用（例如让界面重绘）。
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// 单台设备的记录（`devices/<指纹>.json` 的内容）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// 设备公钥指纹（64 个小写十六进制字符）。
    pub fingerprint: String,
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

/// 指纹的小写十六进制形式。
pub fn fingerprint_hex(fp: Fingerprint) -> String {
    fp.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_hex(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 本机可供其他设备连接的地址：局域网私有地址优先，其次是其他可路由地址（例如组网 VPN）。
/// 排除回环、链路本地和代理软件常用的 198.18.0.0/15 虚拟网卡地址。
pub fn lan_addresses() -> Vec<String> {
    let mut v4: Vec<std::net::Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) => Some(ip),
            std::net::IpAddr::V6(_) => None,
        })
        .filter(|ip| {
            let o = ip.octets();
            let proxy_tun = o[0] == 198 && (o[1] & 0xFE) == 18;
            !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || proxy_tun)
        })
        .collect();
    v4.sort_by_key(|ip| (!ip.is_private(), *ip));
    v4.dedup();
    v4.into_iter().take(4).map(|ip| ip.to_string()).collect()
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
    /// 可选的自建 Git 实例配置。
    #[serde(default)]
    custom: Option<CustomGit>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_accept: true,
            ignored: Vec::new(),
            custom: None,
        }
    }
}

fn yes() -> bool {
    true
}

/// 一个账号的缓存。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CachedAccount {
    login: String,
    /// 令牌来源：`"git"`（本机已有登录）或 `"token"`（手动）。
    source: String,
    /// 指纹 → (sha, 记录)。
    devices: BTreeMap<String, (String, DeviceRecord)>,
    /// 上次写入的本机记录与其 sha。
    own: Option<(String, DeviceRecord)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Cache {
    accounts: BTreeMap<String, CachedAccount>,
}

/// 账号信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    /// 平台。
    pub provider: Provider,
    /// 自建实例地址（公共平台为 None）。
    pub host: Option<String>,
    /// 登录名。
    pub login: String,
    /// 使用的是本机已有的 git 登录。
    pub from_git: bool,
}

/// 界面展示用的状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonalView {
    /// 是否启用账号识别。
    pub enabled: bool,
    /// 是否允许本账号的设备直接控制本机。
    pub auto_accept: bool,
    /// 已识别的账号。
    pub accounts: Vec<AccountInfo>,
    /// 本账号的其他设备（按名称排序，去重）。
    pub devices: Vec<DeviceRecord>,
    /// 后台正在进行的操作。
    pub busy: bool,
    /// 最近一次错误。
    pub error: Option<String>,
    /// 至少完成过一次同步。
    pub synced: bool,
}

struct State {
    dir: PathBuf,
    me: DeviceRecord,
    settings: Settings,
    cache: Cache,
    synced_at: Option<Instant>,
    requested_at: Option<Instant>,
    busy: bool,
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
    let tmp = path.with_extension("tmp");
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
    Forget(Provider),
    ForgetCustom,
}

type Discover = dyn Fn(Provider) -> Option<String> + Send;
type MakeApi = dyn Fn(Provider, Option<&str>, String) -> Box<dyn RepoApi> + Send;

/// 个人设备目录服务。可克隆，在插件之间共享。
#[derive(Clone)]
pub struct Personal {
    state: Arc<Mutex<State>>,
    tx: Arc<Mutex<Sender<Cmd>>>,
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
        make: Box<dyn Fn(Provider, String) -> Box<dyn RepoApi> + Send>,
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
        let me = DeviceRecord {
            fingerprint,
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
            synced_at: None,
            requested_at: None,
            busy: false,
            error: None,
            waker: None,
        }));
        let (tx, rx) = mpsc::channel();
        let worker_state = state.clone();
        let _ = thread::Builder::new()
            .name("rf-personal".to_owned())
            .spawn(move || worker(worker_state, rx, discover, make));
        Self {
            state,
            tx: Arc::new(Mutex::new(tx)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, cmd: Cmd) {
        self.lock().requested_at = Some(Instant::now());
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(cmd);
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
        let mut devices: BTreeMap<String, DeviceRecord> = BTreeMap::new();
        for (key, acc) in &s.cache.accounts {
            let (provider, host) = if key == CUSTOM_KEY {
                let Some(c) = &s.settings.custom else {
                    continue;
                };
                let Some(p) = Provider::from_key(&c.provider) else {
                    continue;
                };
                (p, Some(c.base_url.clone()))
            } else {
                let Some(p) = Provider::from_key(key) else {
                    continue;
                };
                (p, None)
            };
            accounts.push(AccountInfo {
                provider,
                host,
                login: acc.login.clone(),
                from_git: acc.source == "git",
            });
            for (fp, (_, rec)) in &acc.devices {
                if *fp != s.me.fingerprint {
                    devices.entry(fp.clone()).or_insert_with(|| rec.clone());
                }
            }
        }
        let mut devices: Vec<DeviceRecord> = devices.into_values().collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
        PersonalView {
            enabled: s.settings.enabled,
            auto_accept: s.settings.auto_accept,
            accounts,
            devices,
            busy: s.busy,
            error: s.error.clone(),
            synced: s.synced_at.is_some(),
        }
    }

    /// 立即同步。
    pub fn sync(&self) {
        if self.lock().settings.enabled {
            self.send(Cmd::Sync);
        }
    }

    /// 距上次同步（或请求）超过 `max_age` 时同步。
    pub fn sync_if_stale(&self, max_age: Duration) {
        let stale = {
            let s = self.lock();
            let last = s.synced_at.max(s.requested_at);
            s.settings.enabled && !s.busy && last.is_none_or(|t| t.elapsed() >= max_age)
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

    /// 不再使用某个账号：删除手动令牌并从该账号中移除本机。
    pub fn forget(&self, provider: Provider) {
        self.send(Cmd::Forget(provider));
    }

    /// 不再使用自建 Git 实例账号。
    pub fn forget_custom(&self) {
        self.send(Cmd::ForgetCustom);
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

    /// 对方是否是本账号中的其他设备。
    pub fn same_account(&self, peer: Fingerprint) -> Option<DeviceRecord> {
        let s = self.lock();
        if !s.settings.enabled {
            return None;
        }
        let hex = fingerprint_hex(peer);
        if hex == s.me.fingerprint {
            return None;
        }
        s.cache
            .accounts
            .values()
            .find_map(|a| a.devices.get(&hex).map(|(_, r)| r.clone()))
    }

    /// 对方是本账号的设备，且本机允许它直接控制。
    pub fn auto_accept(&self, peer: Fingerprint) -> Option<DeviceRecord> {
        if !self.lock().settings.auto_accept {
            return None;
        }
        self.same_account(peer)
    }
}

fn worker(
    state: Arc<Mutex<State>>,
    rx: Receiver<Cmd>,
    discover: Box<Discover>,
    make: Box<MakeApi>,
) {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    // 第一次同步由使用方触发（例如插件的定时驱动），之后定期同步。
    let mut started = false;
    loop {
        let cmd = match rx.recv_timeout(PERIOD) {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) if started => Cmd::Sync,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        started = true;
        {
            let mut s = lock();
            if !s.settings.enabled && matches!(cmd, Cmd::Sync) {
                continue;
            }
            s.busy = true;
            s.wake();
        }
        let error = match cmd {
            Cmd::Sync => sync_all(&state, &*discover, &*make),
            Cmd::UseToken(p, t) => {
                let dir = {
                    let mut s = lock();
                    s.settings.ignored.retain(|k| k != p.key());
                    s.save_settings();
                    s.dir.clone()
                };
                match write_private(&token_path(&dir, p.key()), &t) {
                    Ok(()) => sync_all(&state, &*discover, &*make),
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
                    Ok(()) => sync_all(&state, &*discover, &*make),
                    Err(e) => Some(format!("无法保存令牌：{e}")),
                }
            }
            Cmd::Forget(p) => forget(&state, &*discover, &*make, p),
            Cmd::ForgetCustom => forget_custom(&state, &*make),
        };
        let mut s = lock();
        s.busy = false;
        s.error = error;
        s.wake();
    }
}

fn token_for(
    state: &Arc<Mutex<State>>,
    discover: &Discover,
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
    discover(p).map(|t| (t, "git"))
}

/// 同步全部平台（含可选的自建 Git 实例）。返回需要提示的错误。
fn sync_all(state: &Arc<Mutex<State>>, discover: &Discover, make: &MakeApi) -> Option<String> {
    let mut errors = Vec::new();
    for p in Provider::ALL {
        let Some((token, source)) = token_for(state, discover, p) else {
            // 本机已不再登录该平台：不再信任其中的设备。
            let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
            if s.cache.accounts.remove(p.key()).is_some() {
                s.save_cache();
            }
            continue;
        };
        match sync_one(state, &*make(p, None, token), p.key(), source) {
            Ok(()) => {}
            Err(ProviderError::Unauthorized) if source == "git" => {
                // 本机的 git 登录不能用于接口（例如 Gitee 保存的是账号密码）：忽略该平台。
                let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
                if s.cache.accounts.remove(p.key()).is_some() {
                    s.save_cache();
                }
            }
            Err(e) => errors.push(format!("{}：{e}", p.label())),
        }
    }
    // 同步自建 Git 实例（Gitea / Forgejo / 自建 GitLab）。
    let custom = {
        let s = state.lock().unwrap_or_else(PoisonError::into_inner);
        (s.dir.clone(), s.settings.custom.clone())
    };
    if let (dir, Some(c)) = custom
        && let Some(p) = Provider::from_key(&c.provider)
    {
        let token = std::fs::read_to_string(token_path(&dir, CUSTOM_KEY))
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        if let Some(token) = token
            && let Err(e) =
                sync_one(state, &*make(p, Some(&c.base_url), token), CUSTOM_KEY, "token")
        {
            errors.push(format!("{}（{}）：{e}", p.label(), c.base_url));
        }
    }
    let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
    s.synced_at = Some(Instant::now());
    (!errors.is_empty()).then(|| errors.join("；"))
}

fn own_path(fp: &str) -> String {
    format!("{DEVICES_DIR}/{fp}.json")
}

fn sync_one(
    state: &Arc<Mutex<State>>,
    api: &dyn RepoApi,
    cache_key: &str,
    source: &str,
) -> Result<(), ProviderError> {
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let login = api.login()?;
    api.ensure_private_repo(&login, REPO, REPO_DESCRIPTION)?;
    let (me, previous) = {
        let s = lock();
        let prev = s
            .cache
            .accounts
            .get(cache_key)
            .filter(|a| a.login == login)
            .cloned()
            .unwrap_or_default();
        (s.me.clone(), prev)
    };
    let mine = format!("{}.json", me.fingerprint);
    let mut files = api.list(&login, REPO, DEVICES_DIR)?;

    // 本机记录：内容变化、远端缺失或被改动、或超过一天时写入。
    let remote_own = files.iter().find(|f| f.name == mine).map(|f| f.sha.clone());
    let fresh = previous.own.as_ref().is_some_and(|(sha, rec)| {
        Some(sha) == remote_own.as_ref()
            && rec.same_content(&me)
            && unix_now().saturating_sub(rec.updated) < 86_400
    });
    let mut own = previous.own.clone();
    if !me.fingerprint.is_empty() && !fresh {
        let record = DeviceRecord {
            updated: unix_now(),
            ..me.clone()
        };
        let body = serde_json::to_vec_pretty(&record).unwrap_or_default();
        let message = format!("更新设备 {}", record.name);
        let path = own_path(&me.fingerprint);
        match api.write(&login, REPO, &path, &body, remote_own.as_deref(), &message) {
            Err(ProviderError::Conflict) => {
                // 远端在列出后被修改：取最新版本再写一次。
                let (_, sha) = api.read(&login, REPO, &path)?;
                api.write(&login, REPO, &path, &body, Some(&sha), &message)?;
            }
            other => other?,
        }
        files = api.list(&login, REPO, DEVICES_DIR)?;
        let sha = files
            .iter()
            .find(|f| f.name == mine)
            .map(|f| f.sha.clone())
            .unwrap_or_default();
        own = Some((sha, record));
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
        let (bytes, sha) = api.read(&login, REPO, &format!("{DEVICES_DIR}/{}", f.name))?;
        if let Ok(mut rec) = serde_json::from_slice::<DeviceRecord>(&bytes) {
            rec.fingerprint.make_ascii_lowercase();
            if rec.fingerprint == fp {
                rec.name = rec.name.chars().take(64).collect();
                rec.addrs.truncate(8);
                devices.insert(fp.to_owned(), (sha, rec));
            }
        }
    }

    let mut s = lock();
    s.cache.accounts.insert(
        cache_key.to_owned(),
        CachedAccount {
            login,
            source: source.to_owned(),
            devices,
            own,
        },
    );
    s.save_cache();
    Ok(())
}

fn forget(
    state: &Arc<Mutex<State>>,
    discover: &Discover,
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
    s.save_cache();
    s.save_settings();
    error
}

pub mod memory;

#[cfg(test)]
mod tests;
