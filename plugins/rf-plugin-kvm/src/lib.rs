//! 软件 KVM 插件（README §6）：一套键盘鼠标控制多台设备。
//!
//! - 控制端：全局捕获本机键鼠；双方的全部屏幕在排列视图中按实际摆放位置排好，鼠标移出与
//!   对方屏幕相邻的边缘时切换到对方，移回或按 Control+Option+Esc 回到本机；
//! - 被控端：监听加密连接，每次连接都需要本机用户核对对方指纹并同意，之后注入收到的键鼠；
//! - 连接为 TLS 1.3（rf-link）。控制端只需输入对方 IP：首次连接时两边显示同一个验证码供核对，
//!   之后按公钥指纹自动识别该设备；会话协议、输入序号、心跳、
//!   看门狗与按键释放由 rf-core / rf-input 保证，越边判断由 rf-kvm 完成。
//!
//! 平台能力通过 rf-platform 调用；目前 macOS 已实现，其他平台的后端尚未实现时页面会说明。

mod controller;
mod layout;
mod page;
mod probe;

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, Identity, LinkError, RelayService};
use rf_personal::{DeviceRecord, Personal};
use rf_platform::{CaptureVerdict, InputCapture, Os, PlatformBackend};
use rf_plugin::{
    ActionId, AppBus, Capability, CapabilitySet, FieldId, Manifest, Maturity, PageId, PageSpec,
    Plugin, View, Waker,
};

use crate::controller::ControllerCore;
use rf_session::{
    Agent, AgentOptions, AllowedControllers, Connecting, GitConnector, KnownPeers, Prefs,
    RelayTarget, RemoteSettingsHost, RemoteSettingsPatch, connect_in_background, connect_smart,
    format_host_port, local_screens, normalize_addr, prefs_path,
};

const SUPPORTED: bool = cfg!(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux"
));

const MANIFEST: Manifest = Manifest {
    id: "rustflows.kvm",
    name: "软件 KVM",
    summary: if SUPPORTED {
        "一套键鼠跨设备：越过屏幕边缘切换，经加密连接转发，被控端每次需本机同意。"
    } else {
        "一套键鼠跨设备、统一屏幕拓扑与越边切换（本平台的全局捕获与注入尚未实现）。"
    },
    maturity: if SUPPORTED {
        Maturity::Ready
    } else {
        Maturity::NotImplemented
    },
    capabilities: CapabilitySet::EMPTY.with(Capability::Input),
    platforms: &[Os::MacOs, Os::Windows, Os::Linux, Os::Android],
};

/// 设备主页（统一工作台）。
pub const PAGE: PageId = PageId("kvm");
/// 独立的键鼠共享多屏工作台页面。
pub const KVM_PAGE: PageId = PageId("kvm-share");
/// 对方地址。
pub const ADDR: FieldId = FieldId("addr");
/// 开启被控。
pub const START_SHARE: ActionId = ActionId("share");
/// 停止被控。
pub const STOP_SHARE: ActionId = ActionId("unshare");
/// 允许请求。
pub const ALLOW: ActionId = ActionId("allow");
/// 拒绝请求。
pub const DENY: ActionId = ActionId("deny");
/// 断开当前控制本机的设备。
pub const DROP_PEER: ActionId = ActionId("drop");
/// 连接对方。
pub const CONNECT: ActionId = ActionId("connect");
/// 断开对方。
pub const DISCONNECT: ActionId = ActionId("disconnect");
/// 对方身份变化后，重新核对验证码连接。
pub const REVERIFY: ActionId = ActionId("reverify");
/// 连接“我的设备”中的第 i 台（键鼠共享）。
pub const CONNECT_DEVICE: [ActionId; 8] = [
    ActionId("device-0"),
    ActionId("device-1"),
    ActionId("device-2"),
    ActionId("device-3"),
    ActionId("device-4"),
    ActionId("device-5"),
    ActionId("device-6"),
    ActionId("device-7"),
];
/// 一键启动第 i 台设备的远程桌面。
pub(crate) const LAUNCH_DESKTOP_DEVICE: [ActionId; 8] = [
    ActionId("kvm-desktop-0"),
    ActionId("kvm-desktop-1"),
    ActionId("kvm-desktop-2"),
    ActionId("kvm-desktop-3"),
    ActionId("kvm-desktop-4"),
    ActionId("kvm-desktop-5"),
    ActionId("kvm-desktop-6"),
    ActionId("kvm-desktop-7"),
];
/// 一键启动第 i 台设备的 SSH 终端。
pub(crate) const LAUNCH_SSH_DEVICE: [ActionId; 8] = [
    ActionId("kvm-ssh-0"),
    ActionId("kvm-ssh-1"),
    ActionId("kvm-ssh-2"),
    ActionId("kvm-ssh-3"),
    ActionId("kvm-ssh-4"),
    ActionId("kvm-ssh-5"),
    ActionId("kvm-ssh-6"),
    ActionId("kvm-ssh-7"),
];
pub(crate) const COPY_LOCAL_IP: ActionId = ActionId("kvm-copy-ip");
pub(crate) const COPY_LOCAL_FP: ActionId = ActionId("kvm-copy-fp");
pub(crate) const TOGGLE_SHARE_QUICK: ActionId = ActionId("kvm-share-quick");
pub(crate) const CONFIRM_STOP_SHARE: ActionId = ActionId("kvm-confirm-stop-share");
pub(crate) const CANCEL_STOP_SHARE: ActionId = ActionId("kvm-cancel-stop-share");
pub(crate) const TOGGLE_KVM_LOCK: ActionId = ActionId("kvm-toggle-lock");
pub(crate) const SNAP_LEFT: ActionId = ActionId("kvm-snap-left");
pub(crate) const SNAP_RIGHT: ActionId = ActionId("kvm-snap-right");
pub(crate) const SNAP_TOP: ActionId = ActionId("kvm-snap-top");
pub(crate) const SNAP_BOTTOM: ActionId = ActionId("kvm-snap-bottom");
pub(crate) const CYCLE_SCALE: ActionId = ActionId("kvm-cycle-scale");
pub(crate) const OPEN_KVM_PAGE: ActionId = ActionId("kvm-open-studio");
pub(crate) const TOGGLE_REMOTE_SETTINGS: ActionId = ActionId("kvm-remote-settings");
pub(crate) const RS_REFRESH: ActionId = ActionId("kvm-rs-refresh");
pub(crate) const RS_TOGGLE_CLIPBOARD: ActionId = ActionId("kvm-rs-clipboard");
pub(crate) const RS_TOGGLE_FILES: ActionId = ActionId("kvm-rs-files");
pub(crate) const RS_TOGGLE_SWAP: ActionId = ActionId("kvm-rs-swap");
pub(crate) const RS_TOGGLE_VIEW_ONLY: ActionId = ActionId("kvm-rs-view-only");
pub(crate) const RS_CYCLE_DWELL: ActionId = ActionId("kvm-rs-dwell");
pub(crate) const RS_TOGGLE_AUTO_ACCEPT: ActionId = ActionId("kvm-rs-auto-accept");
pub(crate) const RS_TOGGLE_AUTOSTART: ActionId = ActionId("kvm-rs-autostart");
pub(crate) const RS_TOGGLE_AUTOSTART_AGENT: ActionId = ActionId("kvm-rs-autostart-agent");
pub(crate) const RS_RELAY_FIELD: FieldId = FieldId("kvm-rs-relay");
pub(crate) const RS_SAVE_RELAY: ActionId = ActionId("kvm-rs-save-relay");
pub(crate) const SYNC_DEVICES: ActionId = ActionId("kvm-sync-devices");
const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
pub(crate) const LAUNCH_DESKTOP_ADDR: ActionId = ActionId("kvm-launch-desktop-addr");
pub(crate) const LAUNCH_SSH_ADDR: ActionId = ActionId("kvm-launch-ssh-addr");
pub(crate) const FILTER_ALL: ActionId = ActionId("kvm-filter-all");
pub(crate) const FILTER_OWN: ActionId = ActionId("kvm-filter-own");
pub(crate) const FILTER_SHARED: ActionId = ActionId("kvm-filter-shared");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DeviceFilter {
    #[default]
    All,
    Own,
    Shared,
}
/// 定期同步账号中的设备目录。
const ACCOUNT_SYNC: Duration = Duration::from_secs(5 * 60);
const MAX_FIELD: usize = 256;

/// 控制期间检查本机显示器变化的间隔（毫秒）。
const DISPLAY_POLL_MS: u64 = 2000;

struct KvmPlugin {
    data_dir: PathBuf,
    identity: Option<Arc<Identity>>,
    identity_error: Option<String>,
    waker: Option<Waker>,
    agent: Agent,
    addr: String,
    displays_polled: u64,
    connecting: Option<Connecting>,
    /// 已知设备（控制端）与曾允许过的控制端（被控端）。
    known: KnownPeers,
    allowed: AllowedControllers,
    /// 本次连接的地址，会话被对方同意后记住它对应的指纹。
    session_addr: Option<String>,
    /// 该地址上的设备身份与记住的不同，等待用户选择重新验证。
    mismatch: Option<String>,
    core: Option<Arc<Mutex<ControllerCore>>>,
    capture: Option<Box<dyn InputCapture>>,
    /// 本机收到的文件（最新的在后）。
    received: Vec<PathBuf>,
    ctl_message: Option<String>,
    /// 账号中的本人设备（同一 GitHub/Gitee 账号）。
    personal: Option<Personal>,
    /// 用户关闭了“允许其他设备连接本机”。
    share_off: bool,
    /// 启动后在第一次定时驱动时开始监听（此时界面已经设置好唤醒器）。
    auto_share: bool,
    /// 本人其他设备的在线探测。
    prober: probe::Prober,
    /// 上次更新探测目标的时间（毫秒）。
    probe_updated: Option<u64>,
    /// 设置页中输入的令牌（只在内存中，登录后清空）。
    token: String,
    /// 设置页中输入的自建 Git 实例地址。
    custom_git_url: String,
    /// 设置页中输入的跨账号共享仓库（如 `alice/rustflows-team`）。
    shared_repo: String,
    /// 设置页中编辑中的中继服务器地址与访问口令。
    relay_addr: String,
    relay_token: String,
    /// 设备列表筛选。
    device_filter: DeviceFilter,
    /// 跨插件总线（跨页发起远程桌面 / SSH 连接与 Toast 提示）。
    bus: AppBus,
    /// 二次确认防误触状态（5 秒内再次点击确认）。
    confirm: Option<(ActionId, Instant)>,
    /// 暂停本机键鼠共享的内联确认卡片。
    confirm_stop_share: bool,
    /// 控制远端时是否展开远程设备设置面板。
    remote_settings_open: bool,
}

struct KvmSettingsHost(Option<Personal>);

impl RemoteSettingsHost for KvmSettingsHost {
    fn device_name(&self) -> String {
        self.0
            .as_ref()
            .map(|p| p.me().name)
            .unwrap_or_else(|| rf_platform::device_profile().os_label)
    }

    fn auto_accept(&self) -> Option<bool> {
        self.0.as_ref().map(|p| p.view().auto_accept)
    }

    fn set_auto_accept(&self, on: bool) -> Result<(), String> {
        let Some(p) = &self.0 else {
            return Err("目标设备未启用 Git 账号".to_owned());
        };
        p.set_auto_accept(on);
        Ok(())
    }

    fn on_relay_updated(&self, relay: &str) {
        if let Some(p) = &self.0 {
            let trimmed = relay.trim();
            p.set_relay((!trimmed.is_empty()).then_some(trimmed));
        }
    }
}

/// 键鼠共享的默认监听端口。
pub(crate) const DEFAULT_PORT: u16 = 47801;

/// 键鼠共享服务：只授予键鼠。
const AGENT: AgentOptions = AgentOptions {
    grantable: CapabilitySet::EMPTY
        .with(Capability::Input)
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn),
    required: Capability::Input,
    thread_name: "rf-kvm-listen",
};

fn share_off_path(data_dir: &Path) -> PathBuf {
    data_dir.join("kvm").join("share-off")
}

/// 创建插件。设备身份保存在 `data_dir/identity` 下。`personal` 为本人设备目录：
/// 同一 GitHub/Gitee 账号的设备之间不需要验证码或确认即可直接控制。
pub fn plugin(data_dir: PathBuf, personal: Option<Personal>) -> Box<dyn Plugin> {
    plugin_with_bus(data_dir, personal, AppBus::new())
}

/// 创建插件并接入共享跨插件总线。
pub fn plugin_with_bus(
    data_dir: PathBuf,
    personal: Option<Personal>,
    bus: AppBus,
) -> Box<dyn Plugin> {
    let share_off = share_off_path(&data_dir).exists();
    let prefs = Prefs::load(&prefs_path(&data_dir));
    let settings_host = Arc::new(KvmSettingsHost(personal.clone()));
    Box::new(KvmPlugin {
        personal,
        share_off,
        auto_share: !share_off,
        prober: probe::Prober::default(),
        probe_updated: None,
        token: String::new(),
        custom_git_url: String::new(),
        shared_repo: String::new(),
        relay_addr: prefs.relay,
        relay_token: prefs.relay_token,
        device_filter: DeviceFilter::All,
        bus,
        confirm: None,
        confirm_stop_share: false,
        remote_settings_open: false,
        data_dir: data_dir.clone(),
        identity: None,
        identity_error: None,
        waker: None,
        agent: Agent::new(AGENT)
            .with_transfers(
                rf_session::prefs_path(&data_dir),
                rf_session::downloads_dir(&data_dir),
            )
            .with_remote_settings_host(settings_host),
        addr: String::new(),
        displays_polled: 0,
        connecting: None,
        known: KnownPeers::load(data_dir.join("devices").join("known.txt")),
        allowed: AllowedControllers::load(data_dir.join("devices").join("allowed.txt")),
        session_addr: None,
        mismatch: None,
        core: None,
        capture: None,
        received: Vec::new(),
        ctl_message: None,
    })
}

/// 本人的其他设备请求控制本机：本机允许时直接同意，不弹出确认。返回是否已直接同意。
/// 对方还不在本机缓存的目录中时先同步一次（可能是刚登录的新设备），期间照常显示确认请求。
fn accept_own_device(
    agent: &mut Agent,
    personal: &Personal,
    platform: &dyn PlatformBackend,
) -> bool {
    if let Some(conn) = &mut agent.conn {
        conn.same_account = personal.same_account(conn.peer_fingerprint()).is_some();
    }
    let Some(fp) = agent
        .conn
        .as_ref()
        .filter(|c| c.prompt.is_some())
        .map(|c| c.peer_fingerprint())
    else {
        return false;
    };
    match personal.auto_accept(fp) {
        Some(device) => {
            if let Some(conn) = &mut agent.conn {
                conn.trusted = Some(device.name);
                conn.same_account = true;
            }
            // 不需要用户处理，不打断当前操作。
            let _ = agent.take_attention();
            agent.decide(true, platform);
            true
        }
        None => {
            if personal.same_account(fp).is_none() {
                personal.sync_if_stale(Duration::from_secs(20));
            }
            false
        }
    }
}

fn platform() -> impl PlatformBackend {
    rf_platform::platform_backend()
}

/// 与某台设备的屏幕排列保存在 `data_dir/kvm/layout-<指纹>.txt`：对方屏幕组的位置。
fn layout_path(data_dir: &Path, peer: Fingerprint) -> PathBuf {
    let hex: String = peer.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    data_dir.join("kvm").join(format!("layout-{hex}.txt"))
}

fn load_layout(path: &Path) -> Option<(f64, f64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace().map(str::parse::<f64>);
    let (x, y) = (it.next()?.ok()?, it.next()?.ok()?);
    (x.is_finite() && y.is_finite() && x.abs() < 1.0e7 && y.abs() < 1.0e7).then_some((x, y))
}

fn save_layout(path: &Path, (x, y): (f64, f64)) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{x} {y}\n"))
}

impl KvmPlugin {
    fn identity(&mut self) -> Option<Arc<Identity>> {
        if self.identity.is_none() && self.identity_error.is_none() {
            match Identity::load_or_create(&self.data_dir.join("identity")) {
                Ok(id) => self.identity = Some(Arc::new(id)),
                Err(e) => self.identity_error = Some(e.to_string()),
            }
        }
        self.identity.clone()
    }

    fn wake(&self) {
        if let Some(w) = &self.waker {
            w();
        }
    }

    fn default_ssh_user() -> String {
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "root".to_owned())
    }

    /// 按完整 64 位指纹或 8 位以上短码前缀（忽略连字符与大小写）匹配设备目录中的目标。
    fn resolve_device_by_code(&self, raw: &str) -> Option<(usize, String)> {
        let hex: String = raw
            .chars()
            .filter(|c| !matches!(c, '-' | ' ' | '·'))
            .collect();
        if hex.len() < 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let lower = hex.to_ascii_lowercase();
        let mut matched: Option<(usize, String)> = None;
        for (i, d) in self.my_devices().into_iter().enumerate() {
            if d.fingerprint.to_ascii_lowercase().starts_with(&lower) {
                if matched.is_some() {
                    return None;
                }
                matched = Some((i, d.fingerprint));
            }
        }
        matched
    }

    fn launch_desktop_from_addr(&mut self) {
        let trimmed = self.addr.trim();
        if trimmed.is_empty() {
            self.bus.toast("请先输入对方 IP、设备短码或 64 位指纹");
            return;
        }
        if Fingerprint::parse(trimmed).is_ok() {
            self.bus.launch_desktop(Some(trimmed.to_owned()), None);
        } else if let Some((_, full_fp)) = self.resolve_device_by_code(trimmed) {
            self.bus.launch_desktop(Some(full_fp), None);
        } else {
            self.bus.launch_desktop(None, Some(trimmed.to_owned()));
        }
        self.wake();
    }

    fn launch_ssh_from_addr(&mut self) {
        let trimmed = self.addr.trim();
        if trimmed.is_empty() {
            self.bus.toast("请先输入主机地址，如 root@192.168.1.20");
            return;
        }
        let target = if trimmed.contains('@') {
            trimmed.to_owned()
        } else if Fingerprint::parse(trimmed).is_ok() {
            format!("{}@rf://{trimmed}", Self::default_ssh_user())
        } else if let Some((_, full_fp)) = self.resolve_device_by_code(trimmed) {
            format!("{}@rf://{full_fp}", Self::default_ssh_user())
        } else {
            format!("{}@{trimmed}", Self::default_ssh_user())
        };
        self.bus.launch_terminal(target);
        self.wake();
    }

    fn launch_desktop_device(&mut self, index: usize) {
        if let Some(device) = self.my_devices().into_iter().nth(index) {
            self.bus.launch_desktop(Some(device.fingerprint), None);
            self.wake();
        }
    }

    fn launch_ssh_device(&mut self, index: usize) {
        if let Some(device) = self.my_devices().into_iter().nth(index) {
            let user = Self::default_ssh_user();
            let target = if device.services.contains_key("terminal")
                || device.services.contains_key("ssh")
                || device.addrs.is_empty()
            {
                format!("{user}@rf://{}", device.fingerprint)
            } else if let Some(ip) = rf_personal::preferred_peer_addr(&device.addrs) {
                format!("{user}@{ip}")
            } else {
                format!("{user}@rf://{}", device.fingerprint)
            };
            self.bus.launch_terminal(target);
            self.wake();
        }
    }

    /// 连接对方。已知设备自动核对指纹；首次连接（或用户选择重新验证）时双方核对验证码。
    fn connect(&mut self, reverify: bool) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        let trimmed = self.addr.trim().to_owned();
        if !reverify
            && let Some((idx, _)) = self.resolve_device_by_code(&trimmed)
        {
            self.connect_device(idx);
            return;
        }
        let Some(identity) = self.identity() else {
            return;
        };
        let Some(addr) = normalize_addr(&self.addr, DEFAULT_PORT) else {
            self.ctl_message = Some("请输入对方地址，例如 192.168.1.20 或 64 位设备指纹".to_owned());
            return;
        };
        let expected = if reverify {
            None
        } else {
            self.known.get(&addr)
        };
        self.mismatch = None;
        match connect_in_background(
            vec![addr.clone()],
            identity,
            expected,
            self.waker.clone(),
            addr,
        ) {
            Ok(c) => {
                self.connecting = Some(c);
                self.ctl_message = None;
            }
            Err(e) => self.ctl_message = Some(e.to_string()),
        }
    }

    /// 开始允许其他设备连接本机。默认端口被占用时（例如同一台机器上的第二个实例）改用随机端口，
    /// 端口通过账号设备目录告知本人的其他设备。
    fn start_sharing(&mut self) {
        // 系统不允许注入键鼠的设备（手机、头显等）不监听，避免对方连上后才被拒绝。
        if !page::can_share() {
            return;
        }
        let Some(id) = self.identity() else {
            return;
        };
        self.agent.start(&id, self.waker.clone(), DEFAULT_PORT);
        let fell_back_ephemeral = if self.agent.listening().is_none() {
            self.agent.message = None;
            self.agent.start(&id, self.waker.clone(), 0);
            true
        } else {
            false
        };
        if let Some(addr) = self.agent.listening() {
            self.sync_relay(&id);
            if let Some(p) = &self.personal {
                // 默认端口已被同机主实例占用（非独立测试目录）时，不覆盖主实例在账号目录中的默认端口。
                let publish_port =
                    !fell_back_ephemeral || std::env::var_os("RUSTFLOWS_DATA_DIR").is_some();
                if publish_port {
                    let rx = p.register_issue_listener("kvm", id.clone(), self.waker.clone());
                    self.agent.set_external_incoming(Some(rx));
                    p.set_service("kvm", Some(addr.port()));
                }
            }
            if self.share_off {
                self.share_off = false;
                let _ = std::fs::remove_file(share_off_path(&self.data_dir));
            }
        }
    }

    fn sync_relay(&mut self, id: &Arc<Identity>) {
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let relay = prefs.relay_addr();
        let token = prefs.relay_secret();
        if let Some(p) = &self.personal {
            p.set_relay(relay.as_deref());
        }
        if self.agent.listening().is_some() {
            self.agent.sync_relay(
                id.clone(),
                self.waker.clone(),
                RelayService::Kvm,
                relay,
                token,
            );
        }
    }

    fn stop_sharing(&mut self) {
        self.agent.stop();
        if let Some(p) = &self.personal {
            p.unregister_issue_listener("kvm");
            p.set_service("kvm", None);
        }
        self.share_off = true;
        let path = share_off_path(&self.data_dir);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, b"");
    }

    /// 同一账号中的其他设备（最多 [`CONNECT_DEVICE`] 台）。
    fn my_devices(&self) -> Vec<DeviceRecord> {
        let mut devices = self
            .personal
            .as_ref()
            .map(|p| p.view().devices)
            .unwrap_or_default();
        devices.truncate(CONNECT_DEVICE.len());
        devices
    }

    /// 更新在线探测的目标：本人其他设备的键鼠共享地址。
    fn update_probe(&mut self, now_ms: u64) {
        if self
            .probe_updated
            .is_some_and(|t| now_ms.saturating_sub(t) < 3000)
        {
            return;
        }
        self.probe_updated = Some(now_ms);
        let targets = self
            .my_devices()
            .into_iter()
            .filter_map(|d| {
                let port = *d.services.get("kvm")?;
                let addrs: Vec<std::net::SocketAddr> = rf_personal::sort_peer_addrs(&d.addrs)
                    .into_iter()
                    .filter_map(|a| a.parse::<std::net::IpAddr>().ok())
                    .map(|ip| std::net::SocketAddr::new(ip, port))
                    .collect();
                (!addrs.is_empty()).then_some((d.fingerprint, addrs))
            })
            .collect();
        self.prober.set_targets(targets);
    }

    /// 连接账号或共享仓库中的某台设备：
    /// 按公钥指纹核对身份；优先局域网/公网 IPv6 直连 → Git Issue STUN+UDP P2P 打洞 → 可选中继 → Git 密文通道兜底。
    fn connect_device(&mut self, index: usize) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let local_relay = prefs.relay_addr();
        let Some(device) = self
            .my_devices()
            .into_iter()
            .nth(index)
            .filter(|d| d.services.contains_key("kvm"))
        else {
            return;
        };
        let (Some(identity), Ok(fp)) = (self.identity(), Fingerprint::parse(&device.fingerprint))
        else {
            return;
        };
        let port = device.services.get("kvm").copied().unwrap_or(DEFAULT_PORT);
        let targets: Vec<String> = rf_personal::sort_peer_addrs(&device.addrs)
            .into_iter()
            .filter_map(|a| format_host_port(&a, port))
            .collect();
        let relay = device
            .relay
            .as_deref()
            .and_then(|r| normalize_addr(r, rf_link::DEFAULT_RELAY_PORT))
            .or(local_relay)
            .map(|addr| RelayTarget {
                addr,
                service: RelayService::Kvm,
                token: prefs.relay_secret(),
            });
        let git_connector: Option<GitConnector> = self.personal.clone().map(|personal| {
            Box::new(
                move |id: Arc<Identity>,
                      target: Fingerprint,
                      waker: Option<Waker>,
                      relay_opt: Option<RelayTarget>| {
                    let relay_cb = relay_opt.map(|r| {
                        let id2 = id.clone();
                        let w2 = waker.clone();
                        move || {
                            rf_link::connect_via_relay(
                                &r.addr,
                                target,
                                r.service,
                                r.token.as_deref(),
                                &id2,
                                w2,
                            )
                        }
                    });
                    personal.connect_via_git("kvm", target, &id, waker, relay_cb)
                },
            ) as GitConnector
        });
        match connect_smart(
            targets,
            relay,
            git_connector,
            identity,
            Some(fp),
            self.waker.clone(),
            String::new(),
        ) {
            Ok(c) => {
                self.connecting = Some(c);
                self.ctl_message = None;
            }
            Err(e) => self.ctl_message = Some(e.to_string()),
        }
    }

    pub(crate) fn is_armed(&self, action: ActionId) -> bool {
        self.confirm
            .is_some_and(|(a, at)| a == action && at.elapsed() <= CONFIRM_WINDOW)
    }

    fn arm_or_confirm(&mut self, action: ActionId, prompt: &str) -> bool {
        if self.is_armed(action) {
            self.confirm = None;
            true
        } else {
            self.confirm = Some((action, Instant::now()));
            self.bus.toast(prompt);
            false
        }
    }

    /// 先停止全局捕获（不能持有控制端锁），再断开。
    fn disconnect(&mut self) {
        self.remote_settings_open = false;
        self.capture = None;
        if let Some(core) = self.core.take()
            && let Ok(mut c) = core.lock()
        {
            c.disconnect(&platform());
        }
        self.connecting = None;
    }

    fn controller_tick(&mut self, now_ms: u64) {
        if let Some(pending) = &self.connecting {
            match pending.rx.try_recv() {
                Ok(Ok(link)) => {
                    self.session_addr = Some(pending.addr.clone()).filter(|a| !a.is_empty());
                    self.connecting = None;
                    let local = local_screens(&platform());
                    let saved = load_layout(&layout_path(&self.data_dir, link.peer_fingerprint()));
                    match (local.is_empty(), self.identity.clone()) {
                        (false, Some(id)) => {
                            match ControllerCore::new(
                                Arc::new(link),
                                local,
                                id.fingerprint(),
                                saved,
                            ) {
                                Some(mut core) => {
                                    let prefs =
                                        rf_session::Prefs::load(&rf_session::prefs_path(&self.data_dir));
                                    core.swap_keys = prefs.swap_shortcut_keys;
                                    core.set_dwell_ms(u64::from(prefs.kvm_edge_dwell_ms));
                                    core.set_pointer_scale_pct(prefs.kvm_pointer_scale);
                                    self.core = Some(Arc::new(Mutex::new(core)));
                                }
                                None => self.ctl_message = Some("无法建立屏幕拓扑".to_owned()),
                            }
                        }
                        _ => self.ctl_message = Some("无法获取本机显示器".to_owned()),
                    }
                }
                Ok(Err(LinkError::FingerprintMismatch)) if pending.addr.is_empty() => {
                    self.connecting = None;
                    self.ctl_message =
                        Some("该地址上现在是另一台设备，请等它的网络信息更新后再试".to_owned());
                }
                Ok(Err(LinkError::FingerprintMismatch)) => {
                    self.mismatch = Some(pending.addr.clone());
                    self.connecting = None;
                    self.ctl_message = None;
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    self.ctl_message = Some(e.to_string());
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        let Some(core) = self.core.clone() else {
            return;
        };
        let (active, closed, peer) = {
            let Ok(mut c) = core.lock() else {
                return;
            };
            let p = platform();
            while let Some(event) = c.link().try_recv() {
                c.on_link(event, &p);
            }
            c.tick(&p);
            if now_ms.saturating_sub(self.displays_polled) >= DISPLAY_POLL_MS {
                self.displays_polled = now_ms;
                c.set_local(local_screens(&p));
            }
            if let Some((_, msg)) = c.remote_settings_feedback.take() {
                self.bus.toast(msg);
            }
            (c.active, c.closed.clone(), c.link().peer_fingerprint())
        };
        // 对方同意后记住这个地址上的设备，以后连接自动核对。
        if active
            && let Some(addr) = self.session_addr.take()
            && let Err(e) = self.known.remember(&addr, peer)
        {
            self.ctl_message = Some(format!("无法保存已知设备：{e}"));
        }
        if let Some(reason) = closed {
            self.capture = None;
            self.core = None;
            self.ctl_message = None;
            self.bus.toast(reason);
            return;
        }
        if active && self.capture.is_none() {
            let shared = core.clone();
            let handler = Box::new(move |input| match shared.lock() {
                Ok(mut c) => c.on_input(input, &platform()),
                Err(_) => CaptureVerdict::Pass,
            });
            match platform().capture_input(handler) {
                Ok(capture) => self.capture = Some(capture),
                Err(e) => {
                    self.ctl_message = Some(format!("无法捕获本机键鼠：{e}"));
                    self.disconnect();
                }
            }
        }
    }

    fn cycle_edge_dwell(&mut self) {
        let path = prefs_path(&self.data_dir);
        let mut prefs = Prefs::load(&path);
        prefs.kvm_edge_dwell_ms = match prefs.kvm_edge_dwell_ms {
            0 => 120,
            1..=160 => 250,
            _ => 0,
        };
        if prefs.save(&path).is_ok() {
            if let Some(core) = &self.core
                && let Ok(mut c) = core.lock()
            {
                c.set_dwell_ms(u64::from(prefs.kvm_edge_dwell_ms));
            }
            let label = match prefs.kvm_edge_dwell_ms {
                0 => "即时切换（0ms）",
                1..=160 => "推荐防误触（120ms）",
                _ => "强防误触（250ms）",
            };
            self.bus.toast(format!("键鼠越边防误触已设为：{label}"));
        }
    }

    fn cycle_pointer_scale(&mut self) {
        let path = prefs_path(&self.data_dir);
        let mut prefs = Prefs::load(&path);
        prefs.kvm_pointer_scale = match prefs.kvm_pointer_scale {
            0..=70 => 80,
            71..=90 => 100,
            91..=115 => 125,
            116..=140 => 150,
            _ => 60,
        };
        if prefs.save(&path).is_ok() {
            if let Some(core) = &self.core
                && let Ok(mut c) = core.lock()
            {
                c.set_pointer_scale_pct(prefs.kvm_pointer_scale);
            }
            let mult = f64::from(prefs.kvm_pointer_scale) / 100.0;
            self.bus
                .toast(format!("远端鼠标灵敏度已设为：{mult:.2}×"));
        }
    }
}

impl Plugin for KvmPlugin {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn pages(&self) -> Vec<PageSpec> {
        vec![
            PageSpec {
                id: PAGE,
                title: "设备".to_owned(),
                order: 0,
                icon: rf_plugin::PageIcon::Devices,
            },
            PageSpec {
                id: KVM_PAGE,
                title: "键鼠共享".to_owned(),
                order: 15,
                icon: rf_plugin::PageIcon::Kvm,
            },
        ]
    }

    fn start(&mut self) -> std::io::Result<()> {
        let _ = self.identity();
        Ok(())
    }

    fn view(&mut self, page: PageId) -> View {
        if page == KVM_PAGE {
            self.kvm_studio()
        } else {
            self.home()
        }
    }

    fn act(&mut self, _page: PageId, action: ActionId) {
        let p = platform();
        match action {
            START_SHARE => self.start_sharing(),
            STOP_SHARE => self.stop_sharing(),

            ALLOW => {
                if let Some(fp) = self.agent.conn.as_ref().map(|c| c.peer_fingerprint())
                    && let Err(e) = self.allowed.insert(fp)
                {
                    self.agent.message = Some(format!("无法保存允许记录：{e}"));
                }
                self.agent.decide(true, &p);
            }
            DENY => self.agent.decide(false, &p),
            DROP_PEER => {
                if self.arm_or_confirm(DROP_PEER, "防误触：再次点击「确认断开对方?」") {
                    self.agent.disconnect();
                }
            }
            CONNECT => {
                self.connect(false);
                if self.connecting.is_some() || self.core.is_some() {
                    self.bus.select_page(KVM_PAGE);
                }
            }
            REVERIFY => self.connect(true),
            OPEN_KVM_PAGE => self.bus.select_page(KVM_PAGE),
            CYCLE_SCALE => self.cycle_pointer_scale(),
            crate::page::CYCLE_DWELL => self.cycle_edge_dwell(),
            DISCONNECT => {
                let is_active = self
                    .core
                    .as_ref()
                    .and_then(|c| c.lock().ok().map(|c| c.active))
                    .unwrap_or(false);
                if !is_active
                    || self.arm_or_confirm(DISCONNECT, "防误触：再次点击「确认断开 KVM?」")
                {
                    self.disconnect();
                }
            }
            TOGGLE_KVM_LOCK => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                {
                    let next = !c.is_locked();
                    c.set_locked(next, &p);
                    self.bus.toast(if next {
                        "已锁定在本机（暂停屏幕越边，防误触）"
                    } else {
                        "已恢复屏幕边缘自动切换"
                    });
                }
            }
            SNAP_LEFT | SNAP_RIGHT | SNAP_TOP | SNAP_BOTTOM => {
                let (side, label) = match action {
                    SNAP_LEFT => (crate::layout::SnapSide::Left, "左侧"),
                    SNAP_RIGHT => (crate::layout::SnapSide::Right, "右侧"),
                    SNAP_TOP => (crate::layout::SnapSide::Top, "上方"),
                    _ => (crate::layout::SnapSide::Bottom, "下方"),
                };
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(offset) = c.snap_side(side)
                {
                    let peer = c.link().peer_fingerprint();
                    let _ = save_layout(&layout_path(&self.data_dir, peer), offset);
                    self.bus.toast(format!("已将对方屏幕快速放到本机{label}"));
                }
            }
            TOGGLE_REMOTE_SETTINGS => {
                self.remote_settings_open = !self.remote_settings_open;
                if self.remote_settings_open
                    && let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                {
                    c.request_remote_settings();
                }
            }
            RS_REFRESH => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                {
                    c.request_remote_settings();
                }
            }
            RS_TOGGLE_CLIPBOARD => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.clipboard)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        clipboard: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_FILES => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.receive_files)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        receive_files: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_SWAP => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.swap_shortcut_keys)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        swap_shortcut_keys: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_VIEW_ONLY => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.default_view_only)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        default_view_only: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_CYCLE_DWELL => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.kvm_edge_dwell_ms)
                {
                    let next = match cur {
                        0 => 120,
                        1..=160 => 250,
                        _ => 0,
                    };
                    c.update_remote_settings(RemoteSettingsPatch {
                        kvm_edge_dwell_ms: Some(next),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_AUTO_ACCEPT => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().and_then(|s| s.auto_accept)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        auto_accept: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_AUTOSTART => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.autostart_enabled)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        autostart_enabled: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_AUTOSTART_AGENT => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c.remote_settings.as_ref().map(|s| s.autostart_agent)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        autostart_agent: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_SAVE_RELAY => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                {
                    let relay = c.remote_settings_relay.trim().to_owned();
                    c.update_remote_settings(RemoteSettingsPatch {
                        relay: Some(relay),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            LAUNCH_DESKTOP_ADDR => self.launch_desktop_from_addr(),
            LAUNCH_SSH_ADDR => self.launch_ssh_from_addr(),
            COPY_LOCAL_IP => {
                if let Some(ip) = rf_personal::lan_addresses().into_iter().next() {
                    self.bus.copy_text(&ip, "本机 IP");
                } else {
                    self.bus.toast("当前未检测到局域网 IP");
                }
            }
            COPY_LOCAL_FP => {
                if let Some(id) = self.identity() {
                    let hex = rf_personal::fingerprint_hex(id.fingerprint());
                    self.bus.copy_text(&hex, "本机 64 位设备指纹");
                }
            }
            TOGGLE_SHARE_QUICK => {
                if self.agent.listening().is_some() {
                    self.confirm_stop_share = true;
                } else {
                    self.confirm_stop_share = false;
                    self.start_sharing();
                    self.bus.toast("已开启本机键鼠共享");
                }
            }
            CONFIRM_STOP_SHARE => {
                self.confirm_stop_share = false;
                self.stop_sharing();
                self.bus.toast("已暂停本机键鼠共享");
            }
            CANCEL_STOP_SHARE => {
                self.confirm_stop_share = false;
            }
            SYNC_DEVICES => {
                if let Some(p) = &self.personal {
                    p.sync();
                    self.bus.toast("正在同步 Git 设备目录…");
                } else {
                    self.bus.toast("请前往「设置 → 账号与协作」登录 Git 账号");
                }
            }
            FILTER_ALL => self.device_filter = DeviceFilter::All,
            FILTER_OWN => self.device_filter = DeviceFilter::Own,
            FILTER_SHARED => self.device_filter = DeviceFilter::Shared,
            other => {
                if let Some(i) = CONNECT_DEVICE.iter().position(|a| *a == other) {
                    self.connect_device(i);
                    if self.connecting.is_some() || self.core.is_some() {
                        self.bus.select_page(KVM_PAGE);
                    }
                } else if let Some(i) = LAUNCH_DESKTOP_DEVICE.iter().position(|a| *a == other) {
                    self.launch_desktop_device(i);
                } else if let Some(i) = LAUNCH_SSH_DEVICE.iter().position(|a| *a == other) {
                    self.launch_ssh_device(i);
                }
            }
        }
    }

    fn field_changed(&mut self, _page: PageId, field: FieldId, value: String) {
        let value: String = value.chars().take(MAX_FIELD).collect();
        if field == ADDR {
            self.addr = value;
            self.mismatch = None;
        } else if field == RS_RELAY_FIELD
            && let Some(core) = &self.core
            && let Ok(mut c) = core.lock()
        {
            c.remote_settings_relay = value;
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if std::mem::take(&mut self.auto_share) {
            self.start_sharing();
        }
        if let Some(id) = self.identity.clone() {
            self.sync_relay(&id);
        }
        if let Some(p) = &self.personal {
            p.sync_if_stale(ACCOUNT_SYNC);
        }
        self.agent.tick(&platform());
        if let Some(rx) = self.agent.conn.as_mut().and_then(|c| c.files.as_mut()) {
            self.received.append(&mut rx.saved);
        }
        if let Some(p) = &self.personal {
            accept_own_device(&mut self.agent, p, &platform());
        }
        if self
            .confirm
            .is_some_and(|(_, at)| at.elapsed() > CONFIRM_WINDOW)
        {
            self.confirm = None;
        }
        self.update_probe(now_ms);
        self.controller_tick(now_ms);
    }

    fn set_waker(&mut self, waker: Waker) {
        if let Some(p) = &self.personal {
            p.set_waker(waker.clone());
        }
        self.prober.set_waker(waker.clone());
        self.waker = Some(waker);
    }

    fn arrange_drag(&mut self, _page: PageId, group: u32, dx: f64, dy: f64) {
        if group == 1
            && let Some(core) = &self.core
            && let Ok(mut c) = core.lock()
        {
            c.drag(dx, dy);
        }
    }

    fn arrange_drop(&mut self, _page: PageId, group: u32) {
        if group != 1 {
            return;
        }
        let Some(core) = self.core.clone() else {
            return;
        };
        let (offset, peer) = match core.lock() {
            Ok(mut c) => (c.drop_arrangement(), c.link().peer_fingerprint()),
            Err(_) => return,
        };
        if let Some(offset) = offset
            && let Err(e) = save_layout(&layout_path(&self.data_dir, peer), offset)
        {
            self.ctl_message = Some(format!("无法保存屏幕排列：{e}"));
        }
    }

    fn files_dropped(&mut self, _page: PageId, paths: Vec<PathBuf>) {
        let Some(core) = self.core.clone() else {
            self.ctl_message = Some("连接到对方后，把文件拖到窗口中即可发送".to_owned());
            return;
        };
        let Ok(mut c) = core.lock() else {
            return;
        };
        for p in paths {
            if let Err(e) = c.send_file(&p) {
                self.ctl_message = Some(format!("无法发送 {}：{e}", p.display()));
            }
        }
    }

    fn wants_attention(&mut self) -> bool {
        self.agent.take_attention()
    }

    fn settings_sections(&mut self) -> Vec<(String, View)> {
        self.settings_sections_view()
    }

    fn settings_act(&mut self, action: ActionId) {
        use crate::page::{
            ADD_SHARED_REPO, CYCLE_DWELL, FORGET_CUSTOM, FORGET_GITEE, FORGET_GITHUB,
            FORGET_GITLAB, REMOVE_SHARED_REPO, SAVE_RELAY, TOGGLE_ACCOUNT, TOGGLE_AUTO,
            TOGGLE_SHARE, TOGGLE_SWAP, USE_CUSTOM_GITEA, USE_CUSTOM_GITLAB, USE_GITEE, USE_GITHUB,
            USE_GITLAB,
        };
        use rf_personal::AccountProvider;
        if let Some(idx) = REMOVE_SHARED_REPO.iter().position(|a| *a == action) {
            let sr = self
                .personal
                .as_ref()
                .and_then(|p| p.view().shared_repos.get(idx).cloned());
            if let Some(sr) = sr
                && self.arm_or_confirm(
                    action,
                    &format!(
                        "防误触：再次点击「确认移除?」撤销共享仓库 {}/{}",
                        sr.owner, sr.repo
                    ),
                )
                && let Some(p) = &self.personal
            {
                p.remove_shared_repo(&sr.owner, &sr.repo);
                self.bus
                    .toast(format!("已移除共享仓库 {}/{}", sr.owner, sr.repo));
            }
            return;
        }
        match action {
            ADD_SHARED_REPO => {
                if let Some(p) = &self.personal {
                    match p.add_shared_repo(&self.shared_repo) {
                        Ok(()) => {
                            let added = self.shared_repo.clone();
                            self.shared_repo.clear();
                            self.ctl_message = None;
                            self.bus.toast(format!("已添加共享仓库 {added}"));
                        }
                        Err(e) => self.ctl_message = Some(e),
                    }
                }
            }
            TOGGLE_SHARE => {
                if self.agent.listening().is_some() {
                    self.stop_sharing();
                    self.bus.toast("已暂停键鼠共享");
                } else {
                    self.start_sharing();
                    self.bus.toast("已开启键鼠共享");
                }
            }
            TOGGLE_SWAP => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.swap_shortcut_keys = !prefs.swap_shortcut_keys;
                if let Err(e) = prefs.save(&path) {
                    self.ctl_message = Some(format!("无法保存设置：{e}"));
                }
            }
            CYCLE_DWELL => self.cycle_edge_dwell(),
            CYCLE_SCALE => self.cycle_pointer_scale(),
            SAVE_RELAY => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.relay = self.relay_addr.trim().to_owned();
                prefs.relay_token = self.relay_token.trim().to_owned();
                match prefs.save(&path) {
                    Ok(()) => {
                        if let Some(id) = self.identity() {
                            self.sync_relay(&id);
                        }
                        if prefs.relay.is_empty() {
                            self.bus
                                .toast("已切换为零服务器模式（直连 / P2P 打洞 / Git 兜底）");
                        } else {
                            self.bus.toast(format!("已保存中继服务器 {}", prefs.relay));
                        }
                    }
                    Err(e) => self.ctl_message = Some(format!("无法保存中继设置：{e}")),
                }
            }
            TOGGLE_AUTO => {
                if let Some(p) = &self.personal {
                    p.set_auto_accept(!p.view().auto_accept);
                }
            }
            TOGGLE_ACCOUNT => {
                if let Some(p) = &self.personal {
                    p.set_enabled(!p.view().enabled);
                }
            }
            USE_GITHUB | USE_GITEE | USE_GITLAB => {
                let provider = if action == USE_GITHUB {
                    AccountProvider::GitHub
                } else if action == USE_GITEE {
                    AccountProvider::Gitee
                } else {
                    AccountProvider::GitLab
                };
                if let Some(p) = &self.personal {
                    p.use_token(provider, &std::mem::take(&mut self.token));
                }
            }
            USE_CUSTOM_GITEA | USE_CUSTOM_GITLAB => {
                let provider = if action == USE_CUSTOM_GITEA {
                    AccountProvider::Gitea
                } else {
                    AccountProvider::GitLab
                };
                if let Some(p) = &self.personal {
                    p.use_custom_token(
                        provider,
                        &self.custom_git_url,
                        &std::mem::take(&mut self.token),
                    );
                }
            }
            FORGET_GITHUB | FORGET_GITEE | FORGET_GITLAB => {
                if !self.arm_or_confirm(action, "防误触：再次点击「确认退出?」移除此 Git 账号登录") {
                    return;
                }
                let provider = if action == FORGET_GITHUB {
                    AccountProvider::GitHub
                } else if action == FORGET_GITEE {
                    AccountProvider::Gitee
                } else {
                    AccountProvider::GitLab
                };
                if let Some(p) = &self.personal {
                    p.forget(provider);
                    self.bus.toast("已退出该 Git 账号");
                }
            }
            FORGET_CUSTOM => {
                if !self.arm_or_confirm(action, "防误触：再次点击「确认退出?」移除自建 Git 账号") {
                    return;
                }
                if let Some(p) = &self.personal {
                    p.forget_custom();
                    self.bus.toast("已退出自建 Git 账号");
                }
            }
            _ => {}
        }
    }

    fn settings_field(&mut self, field: FieldId, value: String) {
        let trimmed: String = value.trim().chars().take(MAX_FIELD).collect();
        match field {
            f if f == crate::page::TOKEN => self.token = trimmed,
            f if f == crate::page::CUSTOM_GIT_URL => self.custom_git_url = trimmed,
            f if f == crate::page::SHARED_REPO => self.shared_repo = trimmed,
            f if f == crate::page::RELAY_ADDR => self.relay_addr = trimmed,
            f if f == crate::page::RELAY_TOKEN => self.relay_token = trimmed,
            _ => {}
        }
    }

    fn commands(&self) -> Vec<rf_plugin::CommandSpec> {
        vec![rf_plugin::CommandSpec {
            name: "kvm-id",
            summary: "显示本机设备指纹（供对方核对或填写）",
        }]
    }

    fn run_command(
        &mut self,
        _name: &str,
        _args: &[String],
        out: &mut dyn std::io::Write,
    ) -> std::io::Result<rf_plugin::CommandOutcome> {
        match self.identity() {
            Some(id) => {
                writeln!(out, "{}", id.fingerprint())?;
                Ok(rf_plugin::CommandOutcome::Success)
            }
            None => {
                writeln!(out, "{}", self.identity_error.clone().unwrap_or_default())?;
                Ok(rf_plugin::CommandOutcome::Failure)
            }
        }
    }

    fn stop(&mut self) {
        self.disconnect();
        self.agent.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use rf_platform::{
        BackendInfo, CaptureVerdict, CapturedInput, DisplayDesc, InputInjector, Permission,
        PermissionState, PlatformBackend, PlatformError, ScreenRect,
    };

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Injected {
        Abs(u32, u16, u16),
        Rel(i32, i32),
        Button(u8, bool),
        Wheel(i32, i32),
        Key(u16, bool),
    }

    /// 模拟平台：记录注入、光标移动与冻结，不触碰真实输入。
    #[derive(Clone, Default)]
    struct Mock {
        injected: Arc<Mutex<Vec<Injected>>>,
        frozen: Arc<Mutex<bool>>,
        warps: Arc<Mutex<Vec<(f64, f64)>>>,
        board: Arc<Mutex<(u64, String)>>,
    }

    struct MockInjector(Arc<Mutex<Vec<Injected>>>);

    impl InputInjector for MockInjector {
        fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
            self.0.lock().unwrap().push(Injected::Abs(display, x, y));
        }
        fn pointer_relative(&mut self, dx: i32, dy: i32) {
            self.0.lock().unwrap().push(Injected::Rel(dx, dy));
        }
        fn button(&mut self, button: u8, pressed: bool) {
            self.0
                .lock()
                .unwrap()
                .push(Injected::Button(button, pressed));
        }
        fn wheel(&mut self, dx: i32, dy: i32) {
            self.0.lock().unwrap().push(Injected::Wheel(dx, dy));
        }
        fn key(&mut self, usage: u16, pressed: bool) {
            self.0.lock().unwrap().push(Injected::Key(usage, pressed));
        }
    }

    impl PlatformBackend for Mock {
        fn info(&self) -> BackendInfo {
            BackendInfo::unimplemented("mock")
        }
        fn permission(&self, _p: Permission) -> PermissionState {
            PermissionState::Granted
        }
        /// 主屏 1000×800，左侧另有一块 800×600 的屏幕（编号 7）。
        fn displays(&self) -> Vec<DisplayDesc> {
            let d = |id, x, width, height, primary| DisplayDesc {
                id,
                rect: ScreenRect {
                    x,
                    y: 0.0,
                    width,
                    height,
                },
                primary,
            };
            vec![
                d(1, 0.0, 1000.0, 800.0, true),
                d(7, -800.0, 800.0, 600.0, false),
            ]
        }
        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            Ok(Box::new(MockInjector(self.injected.clone())))
        }
        fn warp_pointer(&self, x: f64, y: f64) -> Result<(), PlatformError> {
            self.warps.lock().unwrap().push((x, y));
            Ok(())
        }
        fn freeze_pointer(&self, frozen: bool) -> Result<(), PlatformError> {
            *self.frozen.lock().unwrap() = frozen;
            Ok(())
        }
        fn clipboard_change_count(&self) -> Option<u64> {
            Some(self.board.lock().unwrap().0)
        }
        fn clipboard_text(&self) -> Option<String> {
            Some(self.board.lock().unwrap().1.clone())
        }
        fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
            let mut b = self.board.lock().unwrap();
            b.0 += 1;
            b.1 = text.to_owned();
            Ok(())
        }
    }

    fn pump(
        agent: &mut Agent,
        core: &mut ControllerCore,
        mock: &Mock,
        done: impl Fn(&Agent, &ControllerCore) -> bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            agent.tick(mock);
            while let Some(ev) = core.link().try_recv() {
                core.on_link(ev, mock);
            }
            core.tick(mock);
            if done(agent, core) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn mv(x: f64, dx: i32) -> CapturedInput {
        mv_xy(x, 400.0, dx, 0)
    }

    fn mv_xy(x: f64, y: f64, dx: i32, dy: i32) -> CapturedInput {
        CapturedInput::PointerMove { x, y, dx, dy }
    }

    fn key(usage: u16, pressed: bool) -> CapturedInput {
        CapturedInput::Key { usage, pressed }
    }

    fn injected(mock: &Mock) -> Vec<Injected> {
        mock.injected.lock().unwrap().clone()
    }

    fn personal(
        dir: &std::path::Path,
        hub: &rf_personal::memory::MemoryHub,
        logged_in: bool,
    ) -> Personal {
        let hub = hub.clone();
        Personal::with_backend(
            dir,
            "macOS",
            Box::new(move |p| {
                (logged_in && p == rf_personal::AccountProvider::GitHub).then(|| "alice".to_owned())
            }),
            Box::new(move |_, token| hub.repo(token)),
        )
    }

    fn synced(p: &Personal) {
        p.sync();
        std::thread::sleep(Duration::from_millis(30));
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.view().busy && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect_to(agent: &Agent, dir: &std::path::Path, mock: &Mock) -> ControllerCore {
        let id = Identity::load_or_create(&dir.join("identity")).unwrap();
        let port = agent.listening().unwrap().port();
        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &id, None, None).unwrap();
        ControllerCore::new(Arc::new(link), local_screens(mock), id.fingerprint(), None).unwrap()
    }

    /// 同一账号的设备直接获得控制权；账号外的设备仍需本机同意；本机可以关闭直接控制。
    #[test]
    fn own_devices_are_accepted_directly_and_others_still_asked() {
        let base = std::env::temp_dir().join(format!("rf-kvm-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let hub = rf_personal::memory::MemoryHub::default();
        let (da, db, dc) = (base.join("a"), base.join("b"), base.join("c"));
        let a = personal(&da, &hub, true);
        let b = personal(&db, &hub, true);
        let _c = personal(&dc, &hub, false);
        synced(&a);
        synced(&b);
        synced(&a);

        let mock = Mock::default();
        let mut agent = Agent::new(AGENT);
        let a_id = Identity::load_or_create(&da.join("identity")).unwrap();
        agent.start(&a_id, None, 0);

        // 本人的设备：没有确认请求，直接进入控制。
        let mut core = connect_to(&agent, &db, &mock);
        assert!(pump(&mut agent, &mut core, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        assert!(accept_own_device(&mut agent, &a, &mock));
        assert!(!agent.take_attention(), "直接允许时不应打断用户");
        assert!(
            pump(&mut agent, &mut core, &mock, |_, c| c.active),
            "本人设备应直接获得控制"
        );
        assert_eq!(
            agent.conn.as_ref().and_then(|c| c.trusted.clone()),
            Some(b.me().name)
        );
        core.disconnect(&mock);
        assert!(pump(&mut agent, &mut core, &mock, |a, _| a.conn.is_none()));

        // 账号外的设备：仍然需要确认。
        let mut stranger = connect_to(&agent, &dc, &mock);
        assert!(pump(&mut agent, &mut stranger, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        assert!(!accept_own_device(&mut agent, &a, &mock));
        assert!(agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()));
        assert!(!stranger.active);
        agent.decide(false, &mock);
        assert!(pump(&mut agent, &mut stranger, &mock, |a, _| a
            .conn
            .is_none()));

        // 本机关闭直接控制后，本人的设备也需要确认。
        a.set_auto_accept(false);
        let mut core = connect_to(&agent, &db, &mock);
        assert!(pump(&mut agent, &mut core, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        assert!(!accept_own_device(&mut agent, &a, &mock));
        agent.stop();
        let _ = std::fs::remove_dir_all(base);
    }

    /// 键鼠共享时两台电脑之间可以直接复制粘贴（两端各自的剪贴板）。
    #[test]
    fn clipboard_is_shared_while_sharing_keyboard_and_mouse() {
        let dir = std::env::temp_dir().join(format!("rf-kvm-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (am, cm) = (Mock::default(), Mock::default());
        let mut agent =
            Agent::new(AGENT).with_transfers(rf_session::prefs_path(&dir), dir.join("received"));
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();
        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut core = ControllerCore::new(
            Arc::new(link),
            local_screens(&cm),
            ctl_id.fingerprint(),
            None,
        )
        .unwrap();
        let step = |agent: &mut Agent, core: &mut ControllerCore| {
            agent.tick(&am);
            while let Some(ev) = core.link().try_recv() {
                core.on_link(ev, &cm);
            }
            core.tick(&cm);
            std::thread::sleep(Duration::from_millis(5));
        };
        let wait = |agent: &mut Agent,
                    core: &mut ControllerCore,
                    f: &dyn Fn(&Agent, &ControllerCore) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                step(agent, core);
                if f(agent, core) {
                    return true;
                }
            }
            false
        };
        assert!(wait(&mut agent, &mut core, &|a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        agent.decide(true, &am);
        assert!(wait(&mut agent, &mut core, &|_, c| c.active
            && c.can_send_files()));
        cm.set_clipboard_text("在控制端复制").unwrap();
        assert!(wait(&mut agent, &mut core, &|_, _| am
            .clipboard_text()
            .as_deref()
            == Some("在控制端复制")));
        am.set_clipboard_text("在被控端复制").unwrap();
        assert!(wait(&mut agent, &mut core, &|_, _| cm
            .clipboard_text()
            .as_deref()
            == Some("在被控端复制")));
        core.disconnect(&cm);
        agent.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 被控端与控制端经真实的 TLS 连接通信，平台层为模拟对象。
    #[test]
    fn kvm_end_to_end_over_tls_with_mock_platform() {
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let mock = Mock::default();
        let mut agent = Agent::new(AGENT);
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();
        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut core = ControllerCore::new(
            Arc::new(link),
            local_screens(&mock),
            ctl_id.fingerprint(),
            None,
        )
        .unwrap();

        // 1. 被控端收到同意请求，显示的是控制端的真实指纹。
        assert!(
            pump(&mut agent, &mut core, &mock, |a, _| a
                .conn
                .as_ref()
                .is_some_and(|c| c.prompt.is_some())),
            "没有出现同意请求"
        );
        assert!(agent.take_attention(), "同意请求应要求界面关注");
        // 被控端看到的是控制端的真实身份，双方验证码一致。
        let conn = agent.conn.as_ref().unwrap();
        assert_eq!(conn.peer_fingerprint(), ctl_id.fingerprint());
        assert_eq!(conn.code(), core.link().verification_code());
        // 同意之前，控制端的输入不会生效。
        assert_eq!(core.on_input(mv(999.0, 8), &mock), CaptureVerdict::Pass);

        agent.decide(true, &mock);
        assert!(
            pump(&mut agent, &mut core, &mock, |_, c| c.active
                && c.arrangement().is_some()),
            "会话未激活或没有收到对方屏幕"
        );
        // 默认排列：对方两块屏幕整体放在本机右侧，对方的左屏（编号 7）贴着本机主屏右边。
        let placed = core.arrangement().unwrap().placed_remote();
        let left = placed.iter().find(|s| s.id == 7).unwrap();
        assert_eq!((left.x, left.y), (1000.0, 0.0));
        let view = core.arrange_view().unwrap();
        assert_eq!(view.screens.len(), 4);
        assert_eq!(view.screens.iter().filter(|s| s.movable).count(), 2);

        // 2. 光标在本机时输入照常交给本机；在本机两块屏幕之间移动不会切换。
        assert_eq!(core.on_input(mv(500.0, 0), &mock), CaptureVerdict::Pass);
        assert_eq!(core.on_input(mv(0.0, -8), &mock), CaptureVerdict::Pass);
        assert_eq!(core.on_input(mv(-400.0, -8), &mock), CaptureVerdict::Pass);
        // 本机左屏的左边缘没有邻居：顶住也不会切换。
        assert_eq!(core.on_input(mv(-800.0, -8), &mock), CaptureVerdict::Pass);
        assert!(!core.remote_active());
        // 回到主屏，顶到右边缘再右移时切换到对方的屏幕 7。
        assert_eq!(core.on_input(mv(999.0, 0), &mock), CaptureVerdict::Pass);
        assert!(!core.remote_active());
        assert_eq!(core.on_input(mv(999.0, 8), &mock), CaptureVerdict::Swallow);
        assert!(core.remote_active(), "应切换到对方");
        assert!(*mock.frozen.lock().unwrap(), "本机光标应冻结");

        // 3. 在对方输入：本机拦截，对方按序注入。
        assert_eq!(
            core.on_input(key(0x04, true), &mock),
            CaptureVerdict::Swallow
        );
        assert_eq!(
            core.on_input(key(0x04, false), &mock),
            CaptureVerdict::Swallow
        );
        assert!(pump(&mut agent, &mut core, &mock, |_, _| injected(&mock)
            .contains(&Injected::Key(0x04, false))));
        let log = injected(&mock);
        assert!(
            matches!(log[0], Injected::Abs(7, ..)),
            "进入对方时先把指针定位到对方的屏幕 7：{log:?}"
        );
        let a_down = log
            .iter()
            .position(|e| *e == Injected::Key(0x04, true))
            .unwrap();
        let a_up = log
            .iter()
            .position(|e| *e == Injected::Key(0x04, false))
            .unwrap();
        assert!(a_down < a_up);

        // 4. Control+Option+Esc 回到本机：Esc 不发给对方，修饰键在对方释放，本机光标复位。
        core.on_input(key(0xE0, true), &mock);
        core.on_input(key(0xE2, true), &mock);
        assert_eq!(
            core.on_input(key(0x29, true), &mock),
            CaptureVerdict::Swallow
        );
        assert!(!core.remote_active(), "退出热键应回到本机");
        assert!(!*mock.frozen.lock().unwrap());
        assert!(!mock.warps.lock().unwrap().is_empty());
        for u in [0x29, 0xE2, 0xE0] {
            assert_eq!(core.on_input(key(u, false), &mock), CaptureVerdict::Pass);
        }
        assert!(pump(&mut agent, &mut core, &mock, |_, _| {
            let log = injected(&mock);
            log.contains(&Injected::Key(0xE0, false)) && log.contains(&Injected::Key(0xE2, false))
        }));
        assert!(
            !injected(&mock)
                .iter()
                .any(|e| matches!(e, Injected::Key(0x29, _)))
        );

        // 5. 把对方屏幕拖到本机主屏上方（略有重叠）后松手：吸附到主屏上边，之后从主屏
        //    上边缘移出进入对方的主屏（编号 1）。
        core.drag(-1800.0, -790.0);
        assert!(core.drop_arrangement().is_some());
        let placed = core.arrangement().unwrap().placed_remote();
        let top = placed.iter().find(|s| s.id == 1).unwrap();
        assert_eq!((top.x, top.y + top.h), (0.0, 0.0));
        assert_eq!(core.on_input(mv(999.0, 8), &mock), CaptureVerdict::Pass);
        assert!(!core.remote_active(), "右侧已经没有对方屏幕");
        assert_eq!(
            core.on_input(mv_xy(500.0, 0.0, 0, -8), &mock),
            CaptureVerdict::Swallow
        );
        assert!(core.remote_active(), "应从上边缘进入对方");
        assert!(pump(&mut agent, &mut core, &mock, |_, _| injected(&mock)
            .iter()
            .any(|e| matches!(e, Injected::Abs(1, ..)))));

        // 6. 在对方按住 B，然后断开：对方必须收到 B 的松开。
        core.on_input(key(0x05, true), &mock);
        assert!(pump(&mut agent, &mut core, &mock, |_, _| injected(&mock)
            .contains(&Injected::Key(0x05, true))));
        core.disconnect(&mock);
        assert!(
            pump(&mut agent, &mut core, &mock, |a, _| a.conn.is_none()),
            "被控端应结束会话"
        );
        let log = injected(&mock);
        assert!(
            log.contains(&Injected::Key(0x05, false)),
            "B 没有被释放：{log:?}"
        );
        // 每个按下都有对应的松开。
        for e in &log {
            if let Injected::Key(u, true) = e {
                assert!(log.contains(&Injected::Key(*u, false)), "{u:#x} 未释放");
            }
        }
        agent.stop();
    }
}
