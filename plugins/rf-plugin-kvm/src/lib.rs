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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, Identity, LinkError, PathKind, RelayService};
use rf_personal::{DeviceRecord, Personal};
use rf_platform::{InputCapture, PlatformBackend};
use rf_plugin::{
    ActionId, AppBus, Capability, CapabilitySet, FieldId, Manifest, Maturity, PageId, PageSpec,
    Plugin, VideoInput, VideoSurface, View, Waker,
};

use crate::controller::{CaptureDispatch, ControllerCore};
use rf_session::{
    Agent, AgentOptions, AgentWorker, AllowedControllers, CapsLockMode, Connecting, GitConnector,
    KeymapConfig, KeymapProfile, KnownPeers, LocalKeyStyle, Prefs, RelayTarget, RemoteSettingsHost,
    RemoteSettingsPatch, connect_in_background, connect_smart, format_host_port, local_screens,
    normalize_addr, prefs_path,
};

const SUPPORTED: bool = cfg!(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    target_os = "android"
));

const MANIFEST: Manifest = Manifest {
    id: "rustflows.kvm",
    name: "软件 KVM",
    summary: if SUPPORTED {
        "一套键鼠跨设备：电脑越边切换、手机/Quest 无线触控板与完整被控，经加密连接零延迟转发。"
    } else {
        "一套键鼠跨设备、统一屏幕拓扑与无线触控板。"
    },
    maturity: if SUPPORTED {
        Maturity::Ready
    } else {
        Maturity::NotImplemented
    },
    capabilities: CapabilitySet::EMPTY.with(Capability::Input),
    platforms: rf_plugin::ALL_PLATFORMS,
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
/// 单页最多展示的设备数（配合搜索、筛选、紧凑列表与分页支持 256 台以上设备）。
pub(crate) const PAGE_SIZE: usize = 24;
/// 连接当前页中的第 i 台设备（键鼠共享）。
pub const CONNECT_DEVICE: [ActionId; PAGE_SIZE] = [
    ActionId("device-0"),
    ActionId("device-1"),
    ActionId("device-2"),
    ActionId("device-3"),
    ActionId("device-4"),
    ActionId("device-5"),
    ActionId("device-6"),
    ActionId("device-7"),
    ActionId("device-8"),
    ActionId("device-9"),
    ActionId("device-10"),
    ActionId("device-11"),
    ActionId("device-12"),
    ActionId("device-13"),
    ActionId("device-14"),
    ActionId("device-15"),
    ActionId("device-16"),
    ActionId("device-17"),
    ActionId("device-18"),
    ActionId("device-19"),
    ActionId("device-20"),
    ActionId("device-21"),
    ActionId("device-22"),
    ActionId("device-23"),
];
/// 一键启动当前页第 i 台设备的远程桌面。
pub(crate) const LAUNCH_DESKTOP_DEVICE: [ActionId; PAGE_SIZE] = [
    ActionId("kvm-desktop-0"),
    ActionId("kvm-desktop-1"),
    ActionId("kvm-desktop-2"),
    ActionId("kvm-desktop-3"),
    ActionId("kvm-desktop-4"),
    ActionId("kvm-desktop-5"),
    ActionId("kvm-desktop-6"),
    ActionId("kvm-desktop-7"),
    ActionId("kvm-desktop-8"),
    ActionId("kvm-desktop-9"),
    ActionId("kvm-desktop-10"),
    ActionId("kvm-desktop-11"),
    ActionId("kvm-desktop-12"),
    ActionId("kvm-desktop-13"),
    ActionId("kvm-desktop-14"),
    ActionId("kvm-desktop-15"),
    ActionId("kvm-desktop-16"),
    ActionId("kvm-desktop-17"),
    ActionId("kvm-desktop-18"),
    ActionId("kvm-desktop-19"),
    ActionId("kvm-desktop-20"),
    ActionId("kvm-desktop-21"),
    ActionId("kvm-desktop-22"),
    ActionId("kvm-desktop-23"),
];
/// 一键启动当前页第 i 台设备的 SSH 终端。
pub(crate) const LAUNCH_SSH_DEVICE: [ActionId; PAGE_SIZE] = [
    ActionId("kvm-ssh-0"),
    ActionId("kvm-ssh-1"),
    ActionId("kvm-ssh-2"),
    ActionId("kvm-ssh-3"),
    ActionId("kvm-ssh-4"),
    ActionId("kvm-ssh-5"),
    ActionId("kvm-ssh-6"),
    ActionId("kvm-ssh-7"),
    ActionId("kvm-ssh-8"),
    ActionId("kvm-ssh-9"),
    ActionId("kvm-ssh-10"),
    ActionId("kvm-ssh-11"),
    ActionId("kvm-ssh-12"),
    ActionId("kvm-ssh-13"),
    ActionId("kvm-ssh-14"),
    ActionId("kvm-ssh-15"),
    ActionId("kvm-ssh-16"),
    ActionId("kvm-ssh-17"),
    ActionId("kvm-ssh-18"),
    ActionId("kvm-ssh-19"),
    ActionId("kvm-ssh-20"),
    ActionId("kvm-ssh-21"),
    ActionId("kvm-ssh-22"),
    ActionId("kvm-ssh-23"),
];
pub(crate) const DEVICE_SEARCH: FieldId = FieldId("kvm-device-search");
pub(crate) const CLEAR_SEARCH: ActionId = ActionId("kvm-clear-search");
pub(crate) const TOGGLE_VIEW_MODE: ActionId = ActionId("kvm-toggle-view-mode");
pub(crate) const PAGE_PREV: ActionId = ActionId("kvm-page-prev");
pub(crate) const PAGE_NEXT: ActionId = ActionId("kvm-page-next");
pub(crate) const KVM_PAGE_PREV: ActionId = ActionId("kvm-studio-page-prev");
pub(crate) const KVM_PAGE_NEXT: ActionId = ActionId("kvm-studio-page-next");
pub(crate) const RETRY_RECONNECT_NOW: ActionId = ActionId("kvm-reconnect-now");
pub(crate) const CANCEL_RECONNECT: ActionId = ActionId("kvm-reconnect-cancel");
pub(crate) const RECONNECT_MAX_ATTEMPTS: u32 = 8;

#[derive(Debug, Clone)]
pub(crate) struct ReconnectTarget {
    pub(crate) fp: Option<Fingerprint>,
    pub(crate) addr: Option<String>,
    pub(crate) label: String,
    pub(crate) locked: bool,
    pub(crate) attempt: u32,
    pub(crate) next_at: Instant,
}

/// 正在进行中的 Git 平台登录向导状态（浏览器预填令牌引导或 GitHub 设备授权）。
pub(crate) enum GitLoginFlow {
    BrowserGuided {
        provider: rf_personal::AccountProvider,
        base_url: Option<String>,
        url: String,
        platform_name: String,
        guide: String,
    },
    GithubDevice {
        user_code: String,
        verification_uri: String,
        rx: mpsc::Receiver<Result<String, String>>,
        cancel: Arc<AtomicBool>,
    },
}
pub(crate) const COPY_LOCAL_IP: ActionId = ActionId("kvm-copy-ip");
pub(crate) const COPY_LOCAL_FP: ActionId = ActionId("kvm-copy-fp");
pub(crate) const TOGGLE_SHARE_QUICK: ActionId = ActionId("kvm-share-quick");
pub(crate) const CONFIRM_STOP_SHARE: ActionId = ActionId("kvm-confirm-stop-share");
pub(crate) const CANCEL_STOP_SHARE: ActionId = ActionId("kvm-cancel-stop-share");
pub(crate) const TOGGLE_KVM_LOCK: ActionId = ActionId("kvm-toggle-lock");
pub(crate) const TOGGLE_REMOTE_SCREEN: ActionId = ActionId("kvm-toggle-remote-screen");
pub(crate) const TOGGLE_PRIVACY_SCREEN: ActionId = ActionId("kvm-privacy-screen");
pub(crate) const TOGGLE_SLEEP_ON_DISCONNECT: ActionId = ActionId("kvm-sleep-on-disconnect");
pub(crate) const SNAP_LEFT: ActionId = ActionId("kvm-snap-left");
pub(crate) const SNAP_RIGHT: ActionId = ActionId("kvm-snap-right");
pub(crate) const SNAP_TOP: ActionId = ActionId("kvm-snap-top");
pub(crate) const SNAP_BOTTOM: ActionId = ActionId("kvm-snap-bottom");
pub(crate) const CYCLE_SCALE: ActionId = ActionId("kvm-cycle-scale");
pub(crate) const OPEN_KVM_PAGE: ActionId = ActionId("kvm-open-studio");
pub(crate) const OPEN_AX_SETTINGS: ActionId = ActionId("kvm-open-ax-settings");
pub(crate) const TOGGLE_TOUCHPAD_MODE: ActionId = ActionId("kvm-toggle-touchpad-mode");
pub(crate) const SEND_RIGHT_CLICK: ActionId = ActionId("kvm-send-right-click");
pub(crate) const OPEN_UPDATE_PAGE: ActionId = ActionId("kvm-open-update");
pub(crate) const OPEN_KEYMAP_PAGE: ActionId = ActionId("kvm-open-keymap");
pub(crate) const TOGGLE_REMOTE_SETTINGS: ActionId = ActionId("kvm-remote-settings");
pub(crate) const RS_REFRESH: ActionId = ActionId("kvm-rs-refresh");
pub(crate) const RS_TOGGLE_CLIPBOARD: ActionId = ActionId("kvm-rs-clipboard");
pub(crate) const RS_TOGGLE_FILES: ActionId = ActionId("kvm-rs-files");
pub(crate) const RS_TOGGLE_SWAP: ActionId = ActionId("kvm-rs-swap");
pub(crate) const RS_TOGGLE_VIEW_ONLY: ActionId = ActionId("kvm-rs-view-only");
pub(crate) const RS_TOGGLE_PRIVACY_DEFAULT: ActionId = ActionId("kvm-rs-privacy-default");
pub(crate) const RS_TOGGLE_SLEEP_ON_END: ActionId = ActionId("kvm-rs-sleep-on-end");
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
pub(crate) const FILTER_ONLINE: ActionId = ActionId("kvm-filter-online");
pub(crate) const FILTER_OWN: ActionId = ActionId("kvm-filter-own");
pub(crate) const FILTER_SHARED: ActionId = ActionId("kvm-filter-shared");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DeviceFilter {
    #[default]
    All,
    Online,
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
    agent: AgentWorker,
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
    /// 当前连接对端的指纹十六进制缓存：列表渲染与筛选无需反复抢占 `core.lock()`，降低与全局键鼠钩子的锁竞争。
    connected_peer_hex: Option<String>,
    /// 控制端剪贴板同步器（放在 `core` 锁之外，避免系统剪贴板阻塞全局键盘钩子）。
    clipboard: Option<rf_session::ClipboardSync>,
    /// 控制端无缝切屏画面解码器（独占于界面线程，完全在 `core` 锁之外，绝不阻塞全局键鼠钩子）。
    pub(crate) video_decoder: controller::KvmVideoDecoder,
    /// 手机 / 平板 / Quest 无线键鼠触控板模式下，是否使用相对触控板（`true`）或直触/射线（`false`）。
    pub(crate) touchpad_mode: bool,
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
    /// 已同步到 `AppBus` 的探测结果版本号（避免无变化时克隆 Map）。
    probe_version: u64,
    /// 已观测到的 `rf_link::dock` 局域网反向驻留表修订号（变更时立即触发在线探测）。
    dock_revision: u64,
    /// 上次更新探测目标的时间（毫秒）。
    probe_updated: Option<u64>,
    /// 上次同步中继偏好与缓存 KVM 界面的时间（毫秒），避免每次网络唤醒都读磁盘。
    relay_synced_ms: Option<u64>,
    /// 上次刷新网卡地址与本地屏幕列表的时间（毫秒），避免 `view()` 内触发系统调用。
    env_synced_ms: Option<u64>,
    pub(crate) cached_lan_addrs: Vec<String>,
    pub(crate) cached_local_screens: Vec<rf_session::Screen>,
    pub(crate) cached_ax_granted: bool,
    pub(crate) cached_keymap: KeymapConfig,
    local_keymap_init: bool,
    pub(crate) local_keymap_error: Option<String>,
    pub(crate) cached_dwell_ms: u32,
    pub(crate) cached_pointer_scale: u16,
    pub(crate) cached_remote_screen: bool,
    /// 设置页中输入的令牌（只在内存中，登录后清空）。
    token: String,
    /// 设置页中输入的备份账号备注（如 `"备用GitHub"` / `"公司Gitea"`）。
    backup_label: String,
    /// 设置页中输入的自建 Git 实例地址。
    custom_git_url: String,
    /// 设置页中是否展开「添加备用账号 / 备用平台」表单。
    add_account_open: bool,
    /// 设置页中是否展开配对二维码。
    pair_qr_open: bool,
    /// 缓存的配对二维码像素画面（BGRA，白底黑码，像素级清晰）。
    pair_qr_surface: VideoSurface,
    /// 设置页中输入的跨账号共享仓库（如 `alice/rustflows-team`）。
    shared_repo: String,
    /// 设置页中编辑中的中继服务器地址与访问口令。
    relay_addr: String,
    relay_token: String,
    /// 设备列表筛选与搜索。
    device_filter: DeviceFilter,
    device_search: String,
    device_page: usize,
    kvm_page_idx: usize,
    /// 设备列表布局：None 时 9 台及以上自动切换为紧凑列表，Some(bool) 为用户手动锁定。
    compact_list: Option<bool>,
    /// 跨插件总线（跨页发起远程桌面 / SSH 连接与 Toast 提示）。
    bus: AppBus,
    /// 二次确认防误触状态（5 秒内再次点击确认）。
    confirm: Option<(ActionId, Instant)>,
    /// 暂停本机键鼠共享的内联确认卡片。
    confirm_stop_share: bool,
    /// 控制远端时是否展开远程设备设置面板。
    remote_settings_open: bool,
    /// 自动更新重启后的恢复检查标记与断线自动重连状态。
    restore_checked: bool,
    pending_locked_restore: bool,
    reconnect: Option<ReconnectTarget>,
    /// 刚完成 TCP/TLS 重连但尚未通过协议握手的重连上下文：若对端仍在重启收尾阶段关闭握手，则继续重试。
    handshake_reconnect: Option<ReconnectTarget>,
    /// 最近一次观测到的被控端已注入事件计数与时间戳（用于判断远端是否正积极键鼠操控）。
    last_agent_injected: u64,
    last_agent_input_at: Option<Instant>,
    /// 正在进行的 Git 平台登录向导与快捷令牌输入。
    pub(crate) git_login: Option<GitLoginFlow>,
    pub(crate) quick_login_token: String,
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

/// 键鼠共享服务：必需键鼠控制能力；支持按需画面推流供控制端「远程无缝切屏模式」使用。
const AGENT: AgentOptions = AgentOptions {
    grantable: CapabilitySet::EMPTY
        .with(Capability::Input)
        .with(Capability::View)
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn)
        .with(Capability::Terminal)
        .with(Capability::DeviceAdmin),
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
    let mut agent_opts = AGENT;
    let can_capture = platform().info().capabilities.capture;
    if !can_capture {
        agent_opts.grantable = agent_opts.grantable.without(Capability::View);
    }
    let mut agent = Agent::new(agent_opts)
        .with_transfers(
            rf_session::prefs_path(&data_dir),
            rf_session::downloads_dir(&data_dir),
        )
        .with_remote_settings_host(settings_host);
    if can_capture {
        agent = agent.with_view(Box::new(|link, displays| {
            rf_session::video::start_stream(link, displays, rf_session::video::local_media(), true)
        }));
    }
    Box::new(KvmPlugin {
        personal,
        share_off,
        auto_share: !share_off,
        prober: probe::Prober::default(),
        probe_version: 0,
        dock_revision: 0,
        probe_updated: None,
        relay_synced_ms: None,
        env_synced_ms: None,
        cached_lan_addrs: rf_personal::lan_addresses(),
        cached_local_screens: rf_session::local_screens(&platform()),
        cached_ax_granted: platform().permission(rf_platform::Permission::Accessibility)
            == rf_platform::PermissionState::Granted,
        cached_keymap: prefs.keymap,
        local_keymap_init: false,
        local_keymap_error: None,
        cached_dwell_ms: prefs.kvm_edge_dwell_ms,
        cached_pointer_scale: prefs.kvm_pointer_scale,
        cached_remote_screen: prefs.kvm_remote_screen,
        token: String::new(),
        backup_label: String::new(),
        custom_git_url: String::new(),
        add_account_open: false,
        pair_qr_open: false,
        pair_qr_surface: VideoSurface::new(),
        shared_repo: String::new(),
        relay_addr: prefs.relay,
        relay_token: prefs.relay_token,
        device_filter: DeviceFilter::All,
        device_search: String::new(),
        device_page: 0,
        kvm_page_idx: 0,
        compact_list: None,
        bus,
        confirm: None,
        confirm_stop_share: false,
        remote_settings_open: false,
        restore_checked: false,
        pending_locked_restore: false,
        reconnect: None,
        handshake_reconnect: None,
        last_agent_injected: 0,
        last_agent_input_at: None,
        git_login: None,
        quick_login_token: String::new(),
        data_dir: data_dir.clone(),
        identity: None,
        identity_error: None,
        waker: None,
        agent: AgentWorker::new(agent),
        addr: String::new(),
        displays_polled: 0,
        connecting: None,
        known: KnownPeers::load(data_dir.join("devices").join("known.txt")),
        allowed: AllowedControllers::load(data_dir.join("devices").join("allowed.txt")),
        session_addr: None,
        mismatch: None,
        core: None,
        connected_peer_hex: None,
        clipboard: None,
        video_decoder: controller::KvmVideoDecoder::new(),
        touchpad_mode: !matches!(
            rf_platform::device_profile().form,
            rf_platform::FormFactor::Headset
        ),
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
            match rf_session::load_device_identity(&self.data_dir.join("identity")) {
                Ok((id, _)) => self.identity = Some(Arc::new(id)),
                Err(e) => self.identity_error = Some(e.to_string()),
            }
        }
        self.identity.clone()
    }

    fn current_pairing_uri(&mut self) -> Option<String> {
        let id = self.identity()?;
        let addrs: Vec<String> = rf_personal::lan_ipv4_addresses()
            .into_iter()
            .take(2)
            .map(|ip| format!("{ip}:47802"))
            .collect();
        Some(rf_link::pairing_uri(id.fingerprint(), &addrs))
    }

    fn refresh_pair_qr(&mut self) {
        let Some(uri) = self.current_pairing_uri() else {
            return;
        };
        let Ok((width, modules)) = rf_link::qr_matrix(&uri) else {
            return;
        };
        if width == 0 || modules.len() < width * width {
            return;
        }
        let quiet = 4usize;
        let scale = 6usize;
        let total = (width + quiet * 2) * scale;
        let mut pixels = vec![255u8; total * total * 4];
        for my in 0..width {
            for mx in 0..width {
                if !modules[my * width + mx] {
                    continue;
                }
                let base_y = (my + quiet) * scale;
                let base_x = (mx + quiet) * scale;
                for dy in 0..scale {
                    let row = (base_y + dy) * total;
                    for dx in 0..scale {
                        let off = (row + base_x + dx) * 4;
                        pixels[off] = 0;
                        pixels[off + 1] = 0;
                        pixels[off + 2] = 0;
                        pixels[off + 3] = 255;
                    }
                }
            }
        }
        let mut buf = self.pair_qr_surface.lock();
        buf.width = total as u32;
        buf.height = total as u32;
        buf.pixels = pixels;
        buf.dirty = None;
        buf.seq = buf.seq.wrapping_add(1);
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

    /// 按完整 64 位指纹或 8 位以上短码前缀（忽略连字符与大小写）匹配设备目录中的目标（全量 256 台范围，不受分页限制）。
    fn resolve_device_by_code(&self, raw: &str) -> Option<DeviceRecord> {
        let hex: String = raw
            .chars()
            .filter(|c| !matches!(c, '-' | ' ' | '·'))
            .collect();
        if hex.len() < 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let lower = hex.to_ascii_lowercase();
        let mut matched: Option<DeviceRecord> = None;
        for d in self.all_devices() {
            if d.fingerprint.to_ascii_lowercase().starts_with(&lower) {
                if matched.is_some() {
                    return None;
                }
                matched = Some(d);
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
        } else if let Some(dev) = self.resolve_device_by_code(trimmed) {
            self.bus.launch_desktop(Some(dev.fingerprint), None);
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
        let target = if trimmed.contains('@')
            || trimmed.starts_with("pty://")
            || trimmed.starts_with("shell://")
        {
            trimmed.to_owned()
        } else if Fingerprint::parse(trimmed).is_ok() {
            format!("pty://{trimmed}")
        } else if let Some(dev) = self.resolve_device_by_code(trimmed) {
            if dev.services.contains_key("desktop") && !dev.services.contains_key("terminal") {
                format!("pty://{}", dev.fingerprint)
            } else {
                format!("{}@rf://{}", Self::default_ssh_user(), dev.fingerprint)
            }
        } else {
            format!("{}@{trimmed}", Self::default_ssh_user())
        };
        self.bus.launch_terminal(target);
        self.wake();
    }

    fn launch_desktop_device_record(&mut self, device: DeviceRecord) {
        self.bus.launch_desktop(Some(device.fingerprint), None);
        self.wake();
    }

    fn launch_ssh_device_record(&mut self, device: DeviceRecord) {
        let user = Self::default_ssh_user();
        let target = if device.services.contains_key("terminal")
            || device.services.contains_key("ssh")
        {
            format!("{user}@rf://{}", device.fingerprint)
        } else if device.services.contains_key("desktop") {
            // 桌面设备（Windows/macOS/Linux）直接走内置 RFSH PTY，无需对方安装 SSH 服务端。
            format!("pty://{}", device.fingerprint)
        } else if let Some(ip) = rf_personal::preferred_peer_addr(&device.addrs) {
            format!("{user}@{ip}")
        } else {
            format!("{user}@rf://{}", device.fingerprint)
        };
        self.bus.launch_terminal(target);
        self.wake();
    }

    /// 连接对方。已知设备自动核对指纹；首次连接（或用户选择重新验证）时双方核对验证码。
    fn connect(&mut self, reverify: bool) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        let trimmed = self.addr.trim().to_owned();
        if !reverify
            && let Some(dev) = self.resolve_device_by_code(&trimmed)
        {
            self.connect_device_record(dev);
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

    fn agent_waker(&self) -> Option<Waker> {
        Some(self.agent.waker())
    }

    fn ensure_agent_driver(&mut self) {
        if self.waker.is_none() || self.agent.is_running() {
            return;
        }
        let personal = self.personal.clone();
        self.agent.start_driver("rf-kvm-agent", move |agent, platform| {
            if let Some(p) = &personal {
                accept_own_device(agent, p, platform);
            }
        });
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
        let agent_waker = self.agent_waker();
        let publish_port = self.agent.with(|agent| {
            rf_session::restore::start_agent_resilient(
                agent,
                &id,
                agent_waker.clone(),
                DEFAULT_PORT,
            )
        });
        if let Some(addr) = self.agent.listening() {
            self.ensure_agent_driver();
            self.sync_relay(&id);
            if let Some(p) = &self.personal
                && publish_port
            {
                let rx = p.register_issue_listener("kvm", id.clone(), agent_waker);
                self.agent.with(|agent| agent.set_external_incoming(Some(rx)));
                p.set_service("kvm", Some(addr.port()));
            }
            self.agent.notify();
            if self.share_off {
                self.share_off = false;
                let _ = std::fs::remove_file(share_off_path(&self.data_dir));
            }
        }
    }

    fn refresh_env(&mut self) {
        self.cached_lan_addrs = rf_personal::lan_addresses();
        let p = platform();
        self.cached_local_screens = rf_session::local_screens(&p);
        self.cached_ax_granted =
            p.permission(rf_platform::Permission::Accessibility) == rf_platform::PermissionState::Granted;
    }

    fn apply_local_keymap(&mut self) {
        // 仅在真实交互进程（已挂载 waker）中修改操作系统本机键位，离屏截图与单元测试绝不改动宿主键盘。
        if self.waker.is_none() {
            return;
        }
        let spec = self.cached_keymap.local_spec_for(rf_platform::Os::current());
        match platform().set_local_keymap(spec) {
            Ok(()) => self.local_keymap_error = None,
            Err(rf_platform::PlatformError::Unsupported) => {
                if !spec.is_native() {
                    self.local_keymap_error = Some(
                        "当前系统或图形会话不支持改写本机全局键位（如 Wayland 或移动端）；跨设备控制键位仍正常生效。"
                            .to_owned(),
                    );
                } else {
                    self.local_keymap_error = None;
                }
            }
            Err(e) => {
                self.local_keymap_error = Some(format!("应用本机键位失败：{e}"));
            }
        }
    }

    fn update_keymap(&mut self, mutate: impl FnOnce(&mut KeymapConfig), reapply_local: bool, toast: &str) {
        let path = prefs_path(&self.data_dir);
        let mut prefs = Prefs::load(&path);
        mutate(&mut prefs.keymap);
        prefs.swap_shortcut_keys = prefs.keymap.profile != KeymapProfile::Native;
        match prefs.save(&path) {
            Ok(()) => {
                self.cached_keymap = prefs.keymap;
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                {
                    c.set_keymap(prefs.keymap);
                }
                if reapply_local {
                    self.apply_local_keymap();
                }
                if let Some(err) = &self.local_keymap_error {
                    self.bus.toast(err.clone());
                } else {
                    self.bus.toast(toast);
                }
            }
            Err(e) => self.ctl_message = Some(format!("无法保存键位设置：{e}")),
        }
    }

    fn sync_relay(&mut self, id: &Arc<Identity>) {
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        if self.cached_keymap != prefs.keymap {
            let local_changed = self.cached_keymap.local_spec_for(rf_platform::Os::current())
                != prefs.keymap.local_spec_for(rf_platform::Os::current());
            self.cached_keymap = prefs.keymap;
            if let Some(core) = &self.core
                && let Ok(mut c) = core.lock()
            {
                c.set_keymap(prefs.keymap);
            }
            if local_changed {
                self.apply_local_keymap();
            }
        }
        self.cached_dwell_ms = prefs.kvm_edge_dwell_ms;
        self.cached_pointer_scale = prefs.kvm_pointer_scale;
        self.cached_remote_screen = prefs.kvm_remote_screen;
        let relay = prefs.relay_addr();
        let token = prefs.relay_secret();
        if let Some(p) = &self.personal {
            p.set_relay(relay.as_deref());
        }
        if self.agent.listening().is_some() {
            let agent_waker = self.agent_waker();
            self.agent.with(|agent| {
                agent.sync_relay(
                    id.clone(),
                    agent_waker,
                    RelayService::Kvm,
                    relay,
                    token,
                );
            });
            self.agent.notify();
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

    /// 全量设备目录（最多 256 台，不截断）：按 正在 KVM 控制 → 在线 → 探测中 → 离线 → 本人设备优先 → 名称 排序。
    pub(crate) fn all_devices(&self) -> Vec<DeviceRecord> {
        let mut devices = self
            .personal
            .as_ref()
            .map(|p| p.visible_peers())
            .unwrap_or_default();
        let connected_to = self.connected_peer_hex.as_deref();
        devices.sort_by(|a, b| {
            let rank = |d: &DeviceRecord| -> (u8, u8, u8) {
                let active = u8::from(connected_to != Some(d.fingerprint.as_str()));
                let online = match self.prober.online(&d.fingerprint) {
                    Some(true) => 0,
                    None => 1,
                    Some(false) => 2,
                };
                let shared = u8::from(self.is_shared_device(&d.fingerprint));
                (active, online, shared)
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
        });
        devices
    }

    pub(crate) fn device_matches_search(d: &DeviceRecord, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        if d.name.to_ascii_lowercase().contains(&q)
            || d.os.to_ascii_lowercase().contains(&q)
            || d.fingerprint.to_ascii_lowercase().contains(&q)
            || d.owner
                .as_deref()
                .is_some_and(|o| o.to_ascii_lowercase().contains(&q))
            || d.addrs
                .iter()
                .any(|a| a.to_ascii_lowercase().contains(&q))
        {
            return true;
        }
        let q_hex: String = q.chars().filter(|c| !matches!(c, '-' | ' ' | '·')).collect();
        !q_hex.is_empty() && d.fingerprint.to_ascii_lowercase().starts_with(&q_hex)
    }

    pub(crate) fn is_device_online_now(&self, fp_str: &str, connected_to: Option<&str>) -> bool {
        if connected_to == Some(fp_str) || self.prober.online(fp_str) == Some(true) {
            return true;
        }
        Fingerprint::parse(fp_str)
            .ok()
            .and_then(rf_session::usb_adb::local_addr_for)
            .is_some()
    }

    /// 经标签筛选与搜索词过滤后的全量设备列表。
    pub(crate) fn filtered_devices(&self) -> Vec<DeviceRecord> {
        let connected_to = self.connected_peer_hex.as_deref();
        self.all_devices()
            .into_iter()
            .filter(|d| {
                let is_shared = self.is_shared_device(&d.fingerprint);
                let is_online = self.is_device_online_now(&d.fingerprint, connected_to);
                match self.device_filter {
                    DeviceFilter::All => true,
                    DeviceFilter::Online => is_online,
                    DeviceFilter::Own => !is_shared,
                    DeviceFilter::Shared => is_shared,
                }
            })
            .filter(|d| Self::device_matches_search(d, &self.device_search))
            .collect()
    }

    pub(crate) fn paginate(
        items: Vec<DeviceRecord>,
        requested_page: usize,
    ) -> (Vec<DeviceRecord>, usize, usize, usize) {
        let total = items.len();
        let total_pages = total.div_ceil(PAGE_SIZE).max(1);
        let page = requested_page.min(total_pages - 1);
        let start = page * PAGE_SIZE;
        let slice = items.into_iter().skip(start).take(PAGE_SIZE).collect();
        (slice, page, total_pages, total)
    }

    /// 当前「设备」页展示的分页切片：`(当前页设备, 当前页码0-based, 总页数, 筛选后总数)`。
    pub(crate) fn paged_devices(&self) -> (Vec<DeviceRecord>, usize, usize, usize) {
        Self::paginate(self.filtered_devices(), self.device_page)
    }

    pub(crate) fn device_has_desktop(d: &DeviceRecord) -> bool {
        if d.services.contains_key("desktop") {
            return true;
        }
        Fingerprint::parse(&d.fingerprint).is_ok_and(|fp| {
            rf_session::usb_adb::local_addr_for(fp).is_some() || rf_link::dock::is_docked(fp)
        })
    }

    pub(crate) fn device_has_kvm(d: &DeviceRecord) -> bool {
        if d.services.contains_key("kvm") || d.services.contains_key("desktop") {
            return true;
        }
        Fingerprint::parse(&d.fingerprint).is_ok_and(|fp| {
            rf_session::usb_adb::local_addr_for(fp).is_some() || rf_link::dock::is_docked(fp)
        })
    }

    /// 当前「键鼠共享」页展示的分页切片（含开放 kvm 服务或已通过 USB/反连在线的设备）。
    pub(crate) fn kvm_paged_devices(&self) -> (Vec<DeviceRecord>, usize, usize, usize) {
        let list: Vec<DeviceRecord> = self
            .all_devices()
            .into_iter()
            .filter(Self::device_has_kvm)
            .filter(|d| Self::device_matches_search(d, &self.device_search))
            .collect();
        Self::paginate(list, self.kvm_page_idx)
    }

    pub(crate) fn use_compact_list(&self, filtered_len: usize) -> bool {
        self.compact_list.unwrap_or(filtered_len >= 9)
    }

    /// 更新在线探测的目标：覆盖全量设备（不截断），优先探测 USB 直连、局域网反向驻留（RFLR）与 KVM / 桌面 / 终端监听端口。
    fn update_probe(&mut self, now_ms: u64) {
        let dock_rev = rf_link::dock::revision();
        let dock_changed = dock_rev != self.dock_revision;
        if !dock_changed
            && self
                .probe_updated
                .is_some_and(|t| now_ms.saturating_sub(t) < 3000)
        {
            return;
        }
        self.dock_revision = dock_rev;
        self.probe_updated = Some(now_ms);
        if self.waker.is_some() {
            rf_session::usb_adb::ensure_started();
        }
        let local_ips: Vec<std::net::IpAddr> = self
            .cached_lan_addrs
            .iter()
            .filter_map(|a| a.parse::<std::net::IpAddr>().ok())
            .collect();
        let targets = self
            .all_devices()
            .into_iter()
            .filter_map(|d| {
                let fp = Fingerprint::parse(&d.fingerprint).ok()?;
                let mut addrs: Vec<std::net::SocketAddr> = Vec::new();
                if let Some(usb) = rf_session::usb_adb::local_addr_for(fp) {
                    addrs.push(usb);
                }
                if let Some(port) = d
                    .services
                    .get("kvm")
                    .or_else(|| d.services.get("desktop"))
                    .or_else(|| d.services.get("terminal"))
                    .copied()
                {
                    for ip in rf_personal::sort_peer_addrs(&d.addrs)
                        .into_iter()
                        .filter_map(|a| a.parse::<std::net::IpAddr>().ok())
                        .filter(|ip| probe::is_probeable_ip(*ip, &local_ips))
                    {
                        addrs.push(std::net::SocketAddr::new(ip, port));
                    }
                }
                let docked = rf_link::dock::is_docked(fp);
                (!addrs.is_empty() || docked).then_some((d.fingerprint, fp, addrs))
            })
            .collect();
        self.prober.set_targets(targets);
        if dock_changed {
            self.prober.trigger_now();
        }
    }

    /// 连接账号或共享仓库中的某台设备：
    /// 按公钥指纹核对身份；优先局域网/公网 IPv6 直连 → Git Issue STUN+UDP P2P 打洞 → 可选中继 → Git 密文通道兜底。
    fn connect_device_record(&mut self, device: DeviceRecord) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        if !Self::device_has_kvm(&device) {
            return;
        }
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let local_relay = prefs.relay_addr();
        let (Some(identity), Ok(fp)) = (self.identity(), Fingerprint::parse(&device.fingerprint))
        else {
            return;
        };
        let port = device
            .services
            .get("kvm")
            .or_else(|| device.services.get("desktop"))
            .copied()
            .unwrap_or(DEFAULT_PORT);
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

    fn reconnect_delay(attempt: u32) -> Duration {
        match attempt {
            0 => Duration::from_secs(2),
            1 => Duration::from_secs(3),
            2 => Duration::from_secs(4),
            _ => Duration::from_secs(5),
        }
    }

    fn peer_label(&self, fp: Fingerprint, fallback_ip: String) -> String {
        self.personal
            .as_ref()
            .and_then(|p| p.same_account(fp).or_else(|| p.shared_peer(fp)))
            .map_or(fallback_ip, |d| d.name)
    }

    fn dial_reconnect_target(&mut self, fp: Option<Fingerprint>, addr: Option<String>) {
        if self.core.is_some() || self.connecting.is_some() {
            return;
        }
        if let Some(target_fp) = fp {
            if let Some(dev) = self
                .all_devices()
                .into_iter()
                .find(|d| Fingerprint::parse(&d.fingerprint).ok() == Some(target_fp))
                && Self::device_has_kvm(&dev)
            {
                self.connect_device_record(dev);
                return;
            }
            if addr.as_deref().is_none_or(str::is_empty)
                && let Some(identity) = self.identity()
                && let Some(personal) = self.personal.clone()
            {
                let prefs = Prefs::load(&prefs_path(&self.data_dir));
                let relay = prefs.relay_addr().map(|r| RelayTarget {
                    addr: r,
                    service: RelayService::Kvm,
                    token: prefs.relay_secret(),
                });
                let git_connector: Option<GitConnector> = Some(Box::new(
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
                ) as GitConnector);
                if let Ok(c) = connect_smart(
                    Vec::new(),
                    relay,
                    git_connector,
                    identity,
                    Some(target_fp),
                    self.waker.clone(),
                    String::new(),
                ) {
                    self.connecting = Some(c);
                    self.ctl_message = None;
                }
                return;
            }
        }
        if let Some(raw) = addr.filter(|a| !a.is_empty())
            && let Some(identity) = self.identity()
            && let Some(norm) = normalize_addr(&raw, DEFAULT_PORT)
            && let Ok(c) = connect_in_background(
                vec![norm.clone()],
                identity,
                fp,
                self.waker.clone(),
                norm,
            )
        {
            self.connecting = Some(c);
            self.ctl_message = None;
        }
    }

    fn save_update_restore_state(&self) {
        let mut lines = Vec::new();
        if let Some(core) = &self.core
            && let Ok(c) = core.lock()
        {
            let fp_hex = rf_personal::fingerprint_hex(c.link().peer_fingerprint());
            let remote = c.link().remote_addr();
            let addr = if c.link().path_kind() == PathKind::Direct
                && !remote.ip().is_unspecified()
                && remote.port() != 0
            {
                format_host_port(&remote.ip().to_string(), remote.port()).unwrap_or_default()
            } else {
                String::new()
            };
            lines.push(format!("locked={}", u8::from(c.is_locked())));
            lines.push(format!("peer={fp_hex}|{addr}"));
        } else if let Some(r) = &self.reconnect {
            let fp_hex = r
                .fp
                .map(rf_personal::fingerprint_hex)
                .unwrap_or_default();
            let addr = r.addr.clone().unwrap_or_default();
            if !fp_hex.is_empty() || !addr.is_empty() {
                lines.push(format!("locked={}", u8::from(r.locked)));
                lines.push(format!("peer={fp_hex}|{addr}"));
            }
        }
        if lines.iter().any(|l| l.starts_with("peer=")) {
            rf_session::restore::save_lines(&self.data_dir, "kvm", &lines);
        }
    }

    fn load_update_restore_state(&mut self) {
        let Some(lines) = rf_session::restore::take_lines(&self.data_dir, "kvm") else {
            return;
        };
        let mut locked = false;
        let mut peer: Option<(Option<Fingerprint>, Option<String>)> = None;
        for line in lines {
            if line == "locked=1" {
                locked = true;
            } else if let Some(rest) = line.strip_prefix("peer=") {
                let (fp_s, addr_s) = rest.split_once('|').unwrap_or((rest, ""));
                let fp = (!fp_s.is_empty())
                    .then(|| Fingerprint::parse(fp_s).ok())
                    .flatten();
                let addr = (!addr_s.is_empty()).then(|| addr_s.to_owned());
                if fp.is_some() || addr.is_some() {
                    peer = Some((fp, addr));
                }
            }
        }
        if let Some((fp, addr)) = peer {
            let label = fp
                .map(|f| self.peer_label(f, addr.clone().unwrap_or_else(|| "远程设备".to_owned())))
                .or_else(|| addr.clone())
                .unwrap_or_else(|| "远程设备".to_owned());
            self.reconnect = Some(ReconnectTarget {
                fp,
                addr,
                label,
                locked,
                attempt: 0,
                next_at: Instant::now() + Duration::from_millis(400),
            });
        }
    }

    /// 先停止全局捕获（不能持有控制端锁），再断开。
    fn disconnect(&mut self) {
        self.reconnect = None;
        self.handshake_reconnect = None;
        self.pending_locked_restore = false;
        self.remote_settings_open = false;
        self.clipboard = None;
        self.video_decoder.release_memory();
        self.capture = None;
        self.connected_peer_hex = None;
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
                    let reconnected = self.reconnect.take();
                    if let Some(r) = &reconnected {
                        self.pending_locked_restore = r.locked;
                    }
                    self.handshake_reconnect = reconnected.clone();
                    let peer_fp = link.peer_fingerprint();
                    let peer_label = self.peer_label(peer_fp, link.remote_addr().ip().to_string());
                    let local = local_screens(&platform());
                    let saved = load_layout(&layout_path(&self.data_dir, peer_fp));
                    match (local.is_empty(), self.identity.clone()) {
                        (false, Some(id)) => {
                            match ControllerCore::with_h264_decoder(
                                Arc::new(link),
                                local,
                                id.fingerprint(),
                                saved,
                                self.video_decoder.has_h264(),
                            ) {
                                Some(mut core) => {
                                    let prefs =
                                        rf_session::Prefs::load(&rf_session::prefs_path(&self.data_dir));
                                    self.cached_keymap = prefs.keymap;
                                    self.cached_dwell_ms = prefs.kvm_edge_dwell_ms;
                                    self.cached_pointer_scale = prefs.kvm_pointer_scale;
                                    self.cached_remote_screen = prefs.kvm_remote_screen;
                                    core.set_keymap(prefs.keymap);
                                    core.set_dwell_ms(u64::from(prefs.kvm_edge_dwell_ms));
                                    core.set_pointer_scale_pct(prefs.kvm_pointer_scale);
                                    core.set_waker(self.waker.clone());
                                    core.set_remote_screen_mode(prefs.kvm_remote_screen);
                                    if !page::can_global_capture() {
                                        core.set_direct_control_mode(true);
                                    }
                                    if std::mem::take(&mut self.pending_locked_restore) {
                                        core.set_locked(true, &platform());
                                    }
                                    self.video_decoder.release_memory();
                                    self.connected_peer_hex =
                                        Some(rf_personal::fingerprint_hex(peer_fp));
                                    self.core = Some(Arc::new(Mutex::new(core)));
                                    self.clipboard = None;
                                    if reconnected.is_some() {
                                        self.bus.toast(format!("已自动恢复键鼠共享「{peer_label}」"));
                                    }
                                }
                                None => self.ctl_message = Some("无法建立屏幕拓扑".to_owned()),
                            }
                        }
                        _ => self.ctl_message = Some("无法获取本机显示器".to_owned()),
                    }
                }
                Ok(Err(LinkError::FingerprintMismatch)) if pending.addr.is_empty() => {
                    self.connecting = None;
                    self.reconnect = None;
                    self.ctl_message =
                        Some("该地址上现在是另一台设备，请等它的网络信息更新后再试".to_owned());
                }
                Ok(Err(LinkError::FingerprintMismatch)) => {
                    self.mismatch = Some(pending.addr.clone());
                    self.connecting = None;
                    self.reconnect = None;
                    self.ctl_message = None;
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    if let Some(r) = &mut self.reconnect {
                        if r.attempt < RECONNECT_MAX_ATTEMPTS {
                            r.next_at = Instant::now() + Self::reconnect_delay(r.attempt);
                            self.ctl_message = None;
                        } else {
                            self.reconnect = None;
                            self.ctl_message = Some(format!("自动重连键鼠共享失败：{e}"));
                        }
                    } else {
                        self.ctl_message = Some(e.to_string());
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        let Some(core) = self.core.clone() else {
            return;
        };
        let p = platform();
        // 先在锁外轮询显示器列表与网络收包，把重耗时的视频解码彻底移出 `core.lock()`，
        // 确保 Windows/macOS 全局键鼠钩子拿锁耗时恒在微秒级。
        let polled_local = if now_ms.saturating_sub(self.displays_polled) >= DISPLAY_POLL_MS {
            self.displays_polled = now_ms;
            Some(local_screens(&p))
        } else {
            None
        };
        let Some(link) = core.lock().ok().map(|c| c.link_arc()) else {
            return;
        };
        let mut control_events = Vec::new();
        let mut video_frames = Vec::new();
        while let Some(event) = link.try_recv() {
            match event {
                rf_link::LinkEvent::Frame {
                    kind: rf_link::ChannelKind::Video,
                    payload,
                } => video_frames.push(payload),
                other => control_events.push(other),
            }
        }
        let (active, ever_active, locked, closed, peer, remote_addr, path_kind, clip_work, video_dir) = {
            let Ok(mut c) = core.lock() else {
                return;
            };
            c.drain_pending_inputs(&p);
            for event in control_events {
                c.on_link(event, &p);
            }
            c.tick();
            // 协议层 Close 帧或心跳超时不会触发 LinkEvent::Closed，必须在此主动归还本机指针与键鼠捕获。
            if c.closed.is_some() {
                c.return_local(&p);
            }
            if let Some(screens) = polled_local {
                c.set_local(screens);
            }
            if let Some((_, msg)) = c.remote_settings_feedback.take() {
                self.bus.toast(msg);
            }
            if let Some(err) = c.take_capture_error_toast() {
                self.bus.toast(err);
            }
            if let Some(msg) = c.take_privacy_toast() {
                self.bus.toast(msg);
            }
            let clip_work = c.take_clipboard_work();
            let video_dir = c.take_video_directive();
            (
                c.active,
                c.ever_active,
                c.is_locked(),
                c.closed.clone(),
                c.link().peer_fingerprint(),
                c.link().remote_addr(),
                c.link().path_kind(),
                clip_work,
                video_dir,
            )
        };
        // 锁外执行双向剪贴板同步与无缝切屏视频解码，彻底杜绝阻塞全局键鼠钩子。
        rf_plugin::set_hang_breadcrumb(30);
        if let Some((clip_link, granted, incoming)) = clip_work {
            controller::sync_clipboard(&mut self.clipboard, &clip_link, granted, incoming, &p);
        }
        rf_plugin::set_hang_breadcrumb(31);
        if video_dir.release_memory {
            self.video_decoder.release_memory();
        } else {
            self.video_decoder.sync_reset(video_dir.reset_gen);
            if video_dir.want_video {
                let decode_started = Instant::now();
                let mut decoded_any = false;
                let mut truncated = false;
                for payload in video_frames {
                    if decoded_any && decode_started.elapsed() >= Duration::from_millis(60) {
                        truncated = true;
                        break;
                    }
                    self.video_decoder.on_video_frame(&payload, &link);
                    decoded_any = true;
                }
                if truncated {
                    let _ = link.send(
                        rf_link::ChannelKind::Data,
                        rf_session::video::encode_keyframe_request(),
                    );
                }
            }
        }
        if active {
            self.handshake_reconnect = None;
        }
        // 对方同意后记住这个地址上的设备，以后连接自动核对。
        if active
            && let Some(addr) = self.session_addr.take()
            && let Err(e) = self.known.remember(&addr, peer)
        {
            self.ctl_message = Some(format!("无法保存已知设备：{e}"));
        }
        if let Some(reason) = closed {
            self.capture = None;
            self.clipboard = None;
            self.video_decoder.release_memory();
            self.connected_peer_hex = None;
            self.core = None;
            self.ctl_message = None;
            let prior_reconnect = self.handshake_reconnect.take();
            let can_retry = rf_session::restore::should_auto_reconnect(&reason);
            if ever_active && can_retry && self.reconnect.is_none() {
                let direct_addr = if path_kind == PathKind::Direct
                    && !remote_addr.ip().is_unspecified()
                    && remote_addr.port() != 0
                {
                    format_host_port(&remote_addr.ip().to_string(), remote_addr.port())
                } else {
                    None
                };
                let label = self.peer_label(peer, remote_addr.ip().to_string());
                self.reconnect = Some(ReconnectTarget {
                    fp: Some(peer),
                    addr: direct_addr,
                    label: label.clone(),
                    locked,
                    attempt: 0,
                    next_at: Instant::now() + Self::reconnect_delay(0),
                });
                self.bus.toast(format!(
                    "键鼠共享「{label}」中断（可能正在更新重启），2 秒后自动重连…"
                ));
            } else if can_retry
                && self.reconnect.is_none()
                && let Some(mut prev) = prior_reconnect
                && prev.attempt < RECONNECT_MAX_ATTEMPTS
            {
                prev.next_at = Instant::now() + Self::reconnect_delay(prev.attempt);
                self.reconnect = Some(prev);
            } else {
                self.bus.toast(reason);
            }
            return;
        }
        if active && self.capture.is_none() && page::can_global_capture() {
            rf_plugin::set_hang_breadcrumb(32);
            let mut dispatch = CaptureDispatch::new(core.clone(), self.waker.clone());
            let handler = Box::new(move |input| dispatch.handle(input, &platform()));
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
            self.cached_dwell_ms = prefs.kvm_edge_dwell_ms;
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
            self.cached_pointer_scale = prefs.kvm_pointer_scale;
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

    fn cancel_git_login(&mut self) {
        if let Some(GitLoginFlow::GithubDevice { cancel, .. }) = self.git_login.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        self.quick_login_token.clear();
    }

    fn start_browser_guided_login(
        &mut self,
        provider: rf_personal::AccountProvider,
        base_url: Option<String>,
        platform_name: String,
    ) {
        self.cancel_git_login();
        let url = provider.token_create_url(base_url.as_deref());
        let guide = provider.token_scope_guide().to_owned();
        let opened = platform()
            .open_url(&url)
            .map_err(|e| e.to_string())
            .or_else(|_| rf_personal::open_browser(&url));
        self.git_login = Some(GitLoginFlow::BrowserGuided {
            provider,
            base_url,
            url: url.clone(),
            platform_name: platform_name.clone(),
            guide,
        });
        match opened {
            Ok(()) => self.bus.toast(format!(
                "已打开 {platform_name} 登录授权页，复制令牌后点「从剪贴板一键登录」"
            )),
            Err(_) => {
                let _ = platform().set_clipboard_text(&url);
                self.bus.toast(format!(
                    "已复制 {platform_name} 授权网址，请在浏览器打开并生成令牌"
                ));
            }
        }
    }

    fn start_github_login(&mut self) {
        if let Some(client_id) = rf_personal::github_client_id() {
            match rf_personal::github_device_start(&client_id) {
                Ok(code) => {
                    self.cancel_git_login();
                    let _ = platform().set_clipboard_text(&code.user_code);
                    let _ = platform()
                        .open_url(&code.verification_uri)
                        .map_err(|e| e.to_string())
                        .or_else(|_| rf_personal::open_browser(&code.verification_uri));
                    let (tx, rx) = mpsc::channel();
                    let cancel = Arc::new(AtomicBool::new(false));
                    let cancel_bg = cancel.clone();
                    let waker = self.waker.clone();
                    let device_code = code.device_code.clone();
                    let mut interval = Duration::from_secs(code.interval.max(3));
                    let deadline = Instant::now() + Duration::from_secs(code.expires_in);
                    let _ = thread::Builder::new()
                        .name("rf-gh-device-login".to_owned())
                        .spawn(move || {
                            while !cancel_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
                                let step = Duration::from_millis(250);
                                let mut slept = Duration::ZERO;
                                while slept < interval {
                                    if cancel_bg.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    let chunk = (interval - slept).min(step);
                                    thread::sleep(chunk);
                                    slept += chunk;
                                }
                                match rf_personal::github_device_poll(&client_id, &device_code) {
                                    Ok(rf_personal::DevicePoll::Pending) => {}
                                    Ok(rf_personal::DevicePoll::SlowDown) => {
                                        interval = (interval + Duration::from_secs(5))
                                            .min(Duration::from_secs(30));
                                    }
                                    Ok(rf_personal::DevicePoll::Token(tok)) => {
                                        let _ = tx.send(Ok(tok));
                                        if let Some(w) = &waker {
                                            w();
                                        }
                                        return;
                                    }
                                    Err(e) => {
                                        let _ = tx.send(Err(e.to_string()));
                                        if let Some(w) = &waker {
                                            w();
                                        }
                                        return;
                                    }
                                }
                            }
                            if !cancel_bg.load(Ordering::SeqCst) {
                                let _ = tx.send(Err("授权码已过期，请重新登录".to_owned()));
                                if let Some(w) = &waker {
                                    w();
                                }
                            }
                        });
                    self.git_login = Some(GitLoginFlow::GithubDevice {
                        user_code: code.user_code.clone(),
                        verification_uri: code.verification_uri,
                        rx,
                        cancel,
                    });
                    self.bus.toast(format!(
                        "已打开 GitHub 授权页并复制授权码 {}，确认后自动登录",
                        code.user_code
                    ));
                    return;
                }
                Err(_) => {
                    // 设备授权暂时不可用时自动降级到浏览器预填令牌页，不卡住用户。
                }
            }
        }
        self.start_browser_guided_login(
            rf_personal::AccountProvider::GitHub,
            None,
            "GitHub".to_owned(),
        );
    }

    fn poll_git_login(&mut self) {
        let outcome = match &self.git_login {
            Some(GitLoginFlow::GithubDevice { rx, .. }) => rx.try_recv().ok(),
            _ => None,
        };
        let Some(res) = outcome else {
            return;
        };
        self.git_login = None;
        match res {
            Ok(token) => {
                let label = std::mem::take(&mut self.backup_label);
                self.add_account_open = false;
                if let Some(p) = &self.personal {
                    p.add_backup_account(
                        rf_personal::AccountProvider::GitHub,
                        None,
                        &token,
                        (!label.is_empty()).then_some(label.as_str()),
                    );
                    self.bus.toast("GitHub 浏览器授权登录成功，正在同步设备…");
                }
            }
            Err(err) => {
                self.bus.toast(format!("GitHub 授权未完成：{err}"));
            }
        }
    }

    fn finish_guided_or_smart_token(&mut self, raw_token: &str) {
        let token = raw_token.trim();
        if token.is_empty() || token.chars().any(char::is_whitespace) {
            self.bus.toast("令牌格式无效：请先在浏览器复制完整的个人访问令牌");
            return;
        }
        let target = match &self.git_login {
            Some(GitLoginFlow::BrowserGuided {
                provider,
                base_url,
                platform_name,
                ..
            }) => Some((*provider, base_url.clone(), platform_name.clone())),
            _ => rf_personal::detect_provider_from_token(token)
                .map(|p| (p, None, p.label().to_owned())),
        };
        let Some((provider, base_url, platform_name)) = target else {
            self.bus.toast(
                "无法自动识别该令牌所属平台，请点击下方对应平台按钮（+ GitHub / + Gitee / + GitLab / + Codeberg）",
            );
            return;
        };
        let label = std::mem::take(&mut self.backup_label);
        self.token.clear();
        self.quick_login_token.clear();
        if base_url.is_some() {
            self.custom_git_url.clear();
        }
        self.add_account_open = false;
        self.cancel_git_login();
        if let Some(p) = &self.personal {
            p.add_backup_account(
                provider,
                base_url.as_deref(),
                token,
                (!label.is_empty()).then_some(label.as_str()),
            );
            self.bus
                .toast(format!("正在验证 {platform_name} 令牌并同步设备…"));
        }
    }

    /// 处理首页与设置页共用的 Git 平台登录动作；已处理返回 `true`。
    fn handle_git_login_action(&mut self, action: ActionId) -> bool {
        use crate::page::{
            LOGIN_CANCEL, LOGIN_CODEBERG, LOGIN_COPY_URL, LOGIN_CUSTOM_GITEA,
            LOGIN_CUSTOM_GITLAB, LOGIN_DETECT_LOCAL, LOGIN_GITEE, LOGIN_GITHUB, LOGIN_GITLAB,
            LOGIN_OPEN_BROWSER, LOGIN_PASTE_CLIPBOARD, LOGIN_SUBMIT_TOKEN, LOGIN_SWITCH_PAT,
        };
        use rf_personal::AccountProvider;
        match action {
            LOGIN_GITHUB => self.start_github_login(),
            LOGIN_GITEE => {
                self.start_browser_guided_login(AccountProvider::Gitee, None, "Gitee".to_owned());
            }
            LOGIN_GITLAB => {
                self.start_browser_guided_login(AccountProvider::GitLab, None, "GitLab".to_owned());
            }
            LOGIN_CODEBERG => {
                self.start_browser_guided_login(
                    AccountProvider::Gitea,
                    None,
                    "Codeberg".to_owned(),
                );
            }
            LOGIN_CUSTOM_GITEA | LOGIN_CUSTOM_GITLAB => {
                let url = self.custom_git_url.trim().to_owned();
                if url.is_empty() {
                    self.bus.toast("请先填写自建 Git 实例地址（如 https://git.example.com）");
                    return true;
                }
                let (provider, name) = if action == LOGIN_CUSTOM_GITEA {
                    (AccountProvider::Gitea, format!("自建 Gitea ({url})"))
                } else {
                    (AccountProvider::GitLab, format!("自建 GitLab ({url})"))
                };
                self.start_browser_guided_login(provider, Some(url), name);
            }
            LOGIN_DETECT_LOCAL => {
                if let Some(p) = &self.personal {
                    p.rediscover_local();
                    self.bus.toast("正在检测本机 git / gh / glab 登录凭据并同步…");
                }
            }
            LOGIN_PASTE_CLIPBOARD => {
                let clip = platform().clipboard_text().unwrap_or_default();
                let trimmed = clip.trim().to_owned();
                if trimmed.is_empty() {
                    self.bus.toast("剪贴板为空，请先在浏览器页面复制生成的访问令牌");
                } else {
                    self.finish_guided_or_smart_token(&trimmed);
                }
            }
            LOGIN_SUBMIT_TOKEN => {
                let tok = if !self.quick_login_token.trim().is_empty() {
                    self.quick_login_token.clone()
                } else {
                    self.token.clone()
                };
                self.finish_guided_or_smart_token(&tok);
            }
            LOGIN_OPEN_BROWSER => {
                let url = match &self.git_login {
                    Some(GitLoginFlow::BrowserGuided { url, .. }) => Some(url.clone()),
                    Some(GitLoginFlow::GithubDevice {
                        verification_uri, ..
                    }) => Some(verification_uri.clone()),
                    None => None,
                };
                if let Some(url) = url {
                    let opened = platform()
                        .open_url(&url)
                        .map_err(|e| e.to_string())
                        .or_else(|_| rf_personal::open_browser(&url));
                    match opened {
                        Ok(()) => self.bus.toast("已重新在浏览器中打开登录授权页"),
                        Err(_) => {
                            let _ = platform().set_clipboard_text(&url);
                            self.bus.toast("已复制登录网址，请在浏览器粘贴打开");
                        }
                    }
                }
            }
            LOGIN_COPY_URL => match &self.git_login {
                Some(GitLoginFlow::BrowserGuided { url, .. })
                    if platform().set_clipboard_text(url).is_ok() =>
                {
                    self.bus.toast("已复制授权网址到剪贴板");
                }
                Some(GitLoginFlow::GithubDevice { user_code, .. })
                    if platform().set_clipboard_text(user_code).is_ok() =>
                {
                    self.bus.toast(format!("已复制授权码 {user_code}"));
                }
                _ => {}
            },
            LOGIN_SWITCH_PAT => {
                self.start_browser_guided_login(
                    AccountProvider::GitHub,
                    None,
                    "GitHub".to_owned(),
                );
            }
            LOGIN_CANCEL => {
                self.cancel_git_login();
                self.bus.toast("已取消登录向导");
            }
            _ => return false,
        }
        true
    }

    fn toggle_remote_screen(&mut self) {
        let path = prefs_path(&self.data_dir);
        let mut prefs = Prefs::load(&path);
        prefs.kvm_remote_screen = !prefs.kvm_remote_screen;
        if prefs.save(&path).is_ok() {
            self.cached_remote_screen = prefs.kvm_remote_screen;
            let mut peer_supports = true;
            if let Some(core) = &self.core
                && let Ok(mut c) = core.lock()
            {
                c.set_remote_screen_mode(prefs.kvm_remote_screen);
                peer_supports = c.supports_remote_screen();
            }
            if !prefs.kvm_remote_screen {
                self.video_decoder.release_memory();
            }
            if prefs.kvm_remote_screen {
                if peer_supports {
                    self.bus.toast(
                        "已切换至「远程无缝切屏模式」：鼠标越边即全屏弹出对方画面，穿回边缘无缝返回本机",
                    );
                } else {
                    self.bus.toast(
                        "已开启「远程无缝切屏模式」，待对方更新至 v0.3.3 后自动启用画面切屏",
                    );
                }
            } else {
                self.bus
                    .toast("已切换至「本地多屏直控模式」：鼠标越边直接控制身边电脑");
            }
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

    fn act(&mut self, page: PageId, action: ActionId) {
        let p = platform();
        match action {
            START_SHARE => self.start_sharing(),
            STOP_SHARE => self.stop_sharing(),

            ALLOW => {
                let fp = self
                    .agent
                    .read(|a| a.conn.as_ref().map(|c| c.peer_fingerprint()));
                let save_err = fp.and_then(|fp| self.allowed.insert(fp).err());
                self.agent.with(|agent| {
                    if let Some(e) = save_err {
                        agent.message = Some(format!("无法保存允许记录：{e}"));
                    }
                    agent.decide(true, &p);
                });
                self.agent.notify();
            }
            DENY => {
                self.agent.with(|agent| agent.decide(false, &p));
                self.agent.notify();
            }
            DROP_PEER => {
                if self.arm_or_confirm(DROP_PEER, "防误触：再次点击「确认断开对方?」") {
                    self.agent.with(Agent::disconnect);
                    self.agent.notify();
                }
            }
            CONNECT => {
                self.reconnect = None;
                self.connect(false);
                if self.connecting.is_some() || self.core.is_some() {
                    self.bus.select_page(KVM_PAGE);
                }
            }
            REVERIFY => {
                self.reconnect = None;
                self.connect(true);
            }
            OPEN_KVM_PAGE => self.bus.select_page(KVM_PAGE),
            OPEN_AX_SETTINGS => {
                let _ = p.request_permission(rf_platform::Permission::Accessibility);
            }
            TOGGLE_TOUCHPAD_MODE => {
                self.touchpad_mode = !self.touchpad_mode;
                self.bus.toast(if self.touchpad_mode {
                    "已切回相对触控板：单指滑动移光标 · 轻点左键 · 双指滚轮/右键"
                } else {
                    "已切到直接触控/射线：点哪按哪 · 长按或双指右键"
                });
            }
            SEND_RIGHT_CLICK => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                {
                    c.on_touchpad_input(VideoInput::Button {
                        button: 2,
                        pressed: true,
                    });
                    c.on_touchpad_input(VideoInput::Button {
                        button: 2,
                        pressed: false,
                    });
                }
            }
            OPEN_UPDATE_PAGE => self.bus.open_update_page(),
            OPEN_KEYMAP_PAGE => self.bus.open_settings_tab("键位"),
            CYCLE_SCALE => self.cycle_pointer_scale(),
            TOGGLE_REMOTE_SCREEN => self.toggle_remote_screen(),
            TOGGLE_PRIVACY_SCREEN => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && c.active
                {
                    let next = match c.peer_privacy_pending {
                        Some((want, _)) => !want,
                        None => !c.peer_privacy_active,
                    };
                    c.set_peer_privacy(next);
                }
            }
            TOGGLE_SLEEP_ON_DISCONNECT => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && c.active
                {
                    let next = !c.peer_sleep_on_disconnect;
                    c.set_peer_sleep_on_disconnect(next);
                    self.bus.toast(if next {
                        "已开启：断开控制后自动熄灭远端屏幕"
                    } else {
                        "已关闭：断开控制后不自动熄灭远端屏幕"
                    });
                }
            }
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
            RS_TOGGLE_PRIVACY_DEFAULT => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c
                        .remote_settings
                        .as_ref()
                        .map(|s| s.privacy_screen_on_remote)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        privacy_screen_on_remote: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_SLEEP_ON_END => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && let Some(cur) = c
                        .remote_settings
                        .as_ref()
                        .map(|s| s.sleep_display_on_disconnect)
                {
                    c.update_remote_settings(RemoteSettingsPatch {
                        sleep_display_on_disconnect: Some(!cur),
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
                    self.bus.toast("请前往「设置 → 账号」登录 Git 账号");
                }
            }
            FILTER_ALL => {
                self.device_filter = DeviceFilter::All;
                self.device_page = 0;
            }
            FILTER_ONLINE => {
                self.device_filter = DeviceFilter::Online;
                self.device_page = 0;
            }
            FILTER_OWN => {
                self.device_filter = DeviceFilter::Own;
                self.device_page = 0;
            }
            FILTER_SHARED => {
                self.device_filter = DeviceFilter::Shared;
                self.device_page = 0;
            }
            CLEAR_SEARCH => {
                self.device_search.clear();
                self.device_page = 0;
                self.kvm_page_idx = 0;
            }
            TOGGLE_VIEW_MODE => {
                let len = self.filtered_devices().len();
                let next = !self.use_compact_list(len);
                self.compact_list = Some(next);
            }
            PAGE_PREV => {
                self.device_page = self.device_page.saturating_sub(1);
            }
            PAGE_NEXT => {
                let (_, cur, total_pages, _) = self.paged_devices();
                if cur + 1 < total_pages {
                    self.device_page = cur + 1;
                }
            }
            KVM_PAGE_PREV => {
                self.kvm_page_idx = self.kvm_page_idx.saturating_sub(1);
            }
            KVM_PAGE_NEXT => {
                let (_, cur, total_pages, _) = self.kvm_paged_devices();
                if cur + 1 < total_pages {
                    self.kvm_page_idx = cur + 1;
                }
            }
            RETRY_RECONNECT_NOW => {
                if let Some(r) = &mut self.reconnect {
                    r.next_at = Instant::now();
                }
            }
            CANCEL_RECONNECT => {
                self.reconnect = None;
                self.connecting = None;
                self.bus.toast("已取消自动重连");
            }
            other if self.handle_git_login_action(other) => {}
            other => {
                if let Some(i) = CONNECT_DEVICE.iter().position(|a| *a == other) {
                    let dev = if page == KVM_PAGE {
                        self.kvm_paged_devices().0.into_iter().nth(i)
                    } else {
                        self.paged_devices().0.into_iter().nth(i)
                    };
                    if let Some(dev) = dev {
                        self.reconnect = None;
                        self.connect_device_record(dev);
                        if self.connecting.is_some() || self.core.is_some() {
                            self.bus.select_page(KVM_PAGE);
                        }
                    }
                } else if let Some(i) = LAUNCH_DESKTOP_DEVICE.iter().position(|a| *a == other) {
                    if let Some(dev) = self.paged_devices().0.into_iter().nth(i) {
                        self.launch_desktop_device_record(dev);
                    }
                } else if let Some(i) = LAUNCH_SSH_DEVICE.iter().position(|a| *a == other)
                    && let Some(dev) = self.paged_devices().0.into_iter().nth(i)
                {
                    self.launch_ssh_device_record(dev);
                }
            }
        }
    }

    fn field_changed(&mut self, _page: PageId, field: FieldId, value: String) {
        let value: String = value.chars().take(MAX_FIELD).collect();
        if field == ADDR {
            self.addr = value;
            self.mismatch = None;
        } else if field == DEVICE_SEARCH {
            self.device_search = value;
            self.device_page = 0;
            self.kvm_page_idx = 0;
        } else if field == crate::page::QUICK_LOGIN_TOKEN {
            self.quick_login_token = value.trim().to_owned();
        } else if field == RS_RELAY_FIELD
            && let Some(core) = &self.core
            && let Ok(mut c) = core.lock()
        {
            c.remote_settings_relay = value;
        }
    }

    fn tick(&mut self, now_ms: u64) {
        rf_plugin::set_hang_breadcrumb(21);
        if std::mem::take(&mut self.auto_share) {
            self.start_sharing();
        }
        if !self.restore_checked && self.waker.is_some() {
            self.restore_checked = true;
            self.load_update_restore_state();
        }
        if !self.local_keymap_init && self.waker.is_some() {
            self.local_keymap_init = true;
            if !self
                .cached_keymap
                .local_spec_for(rf_platform::Os::current())
                .is_native()
            {
                self.apply_local_keymap();
            }
        }
        rf_plugin::set_hang_breadcrumb(22);
        if self
            .env_synced_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= 4_000)
        {
            self.env_synced_ms = Some(now_ms);
            self.refresh_env();
        }
        if let Some(snap) = self.prober.snapshot_if_changed(&mut self.probe_version) {
            self.bus.set_device_online_map(snap);
        }
        rf_plugin::set_hang_breadcrumb(23);
        if self
            .relay_synced_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= DISPLAY_POLL_MS)
            && let Some(id) = self.identity.clone()
        {
            self.relay_synced_ms = Some(now_ms);
            self.sync_relay(&id);
        }
        rf_plugin::set_hang_breadcrumb(24);
        if let Some(p) = &self.personal {
            p.sync_if_stale(ACCOUNT_SYNC);
        }
        rf_plugin::set_hang_breadcrumb(25);
        if self.core.is_none()
            && self.connecting.is_none()
            && let Some((fp, addr)) = self.reconnect.as_mut().and_then(|r| {
                if Instant::now() >= r.next_at {
                    r.attempt = r.attempt.saturating_add(1);
                    r.next_at = Instant::now() + Duration::from_secs(60);
                    Some((r.fp, r.addr.clone()))
                } else {
                    None
                }
            })
        {
            self.dial_reconnect_target(fp, addr);
        }
        self.poll_git_login();
        rf_plugin::set_hang_breadcrumb(26);
        if !self.agent.is_running() {
            let personal = self.personal.clone();
            self.agent.with(|agent| {
                agent.tick(&platform());
                if let Some(p) = &personal {
                    accept_own_device(agent, p, &platform());
                }
            });
        }
        let agent_injected = self.agent.with(|agent| {
            if let Some(rx) = agent.conn.as_mut().and_then(|c| c.files.as_mut()) {
                self.received.append(&mut rx.saved);
            }
            agent.conn.as_ref().filter(|c| c.active).map(|c| c.injected)
        });
        rf_plugin::set_hang_breadcrumb(27);
        if self
            .confirm
            .is_some_and(|(_, at)| at.elapsed() > CONFIRM_WINDOW)
        {
            self.confirm = None;
        }
        rf_plugin::set_hang_breadcrumb(28);
        self.update_probe(now_ms);
        rf_plugin::set_hang_breadcrumb(29);
        self.controller_tick(now_ms);
        let kvm_controlling = self
            .core
            .as_ref()
            .is_some_and(|core| core.lock().ok().is_some_and(|c| c.active && c.remote_active()));
        self.bus
            .set_remote_busy(rf_plugin::BUSY_KVM_CONTROL, kvm_controlling);
        let agent_busy = match agent_injected {
            Some(count) => {
                if count != self.last_agent_injected {
                    self.last_agent_injected = count;
                    self.last_agent_input_at = Some(Instant::now());
                }
                self.last_agent_input_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(8))
            }
            None => {
                self.last_agent_injected = 0;
                self.last_agent_input_at = None;
                false
            }
        };
        self.bus
            .set_remote_busy(rf_plugin::BUSY_KVM_AGENT, agent_busy);
    }

    fn set_waker(&mut self, waker: Waker) {
        if let Some(p) = &self.personal {
            p.set_waker(waker.clone());
        }
        self.prober.set_waker(waker.clone());
        rf_link::dock::register_change_waker(waker.clone());
        if let Some(core) = &self.core
            && let Ok(mut c) = core.lock()
        {
            c.set_waker(Some(waker.clone()));
        }
        self.agent.set_ui_waker(Some(waker.clone()));
        self.waker = Some(waker);
        if self.agent.listening().is_some() {
            self.ensure_agent_driver();
        }
    }

    fn remote_overlay(&mut self) -> Option<rf_plugin::RemoteOverlay> {
        let meta = self
            .core
            .as_ref()
            .and_then(|core| core.lock().ok().and_then(|c| c.remote_overlay_meta()))?;
        let (peer, ip, edge_hint, privacy_active, cursor_norm) = meta;
        let name = self.peer_label(peer, ip);
        Some(self.video_decoder.overlay(
            ControllerCore::format_overlay_banner(&name, edge_hint, privacy_active),
            cursor_norm,
        ))
    }

    fn video_input(&mut self, page: PageId, input: VideoInput) {
        if page != KVM_PAGE {
            return;
        }
        if let Some(core) = &self.core
            && let Ok(mut c) = core.lock()
        {
            c.on_touchpad_input(input);
        }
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
        self.agent.with(Agent::take_attention)
    }

    fn settings_sections(&mut self) -> Vec<(String, View)> {
        self.settings_sections_view()
    }

    fn settings_act(&mut self, action: ActionId) {
        use crate::page::{
            ADD_SHARED_REPO, COPY_PAIR_URI, CYCLE_DWELL, FORGET_CUSTOM, FORGET_GITEE,
            FORGET_GITHUB, FORGET_GITLAB, KM_CAPS_CTRL, KM_CAPS_ESC, KM_CAPS_NATIVE,
            KM_INVERT_WHEEL, KM_LOCAL_EXTRAS, KM_LOCAL_MAC_ALT, KM_LOCAL_MAC_GUI,
            KM_LOCAL_NATIVE, KM_LOCAL_WIN, KM_PROFILE_AUTO, KM_PROFILE_MAC, KM_PROFILE_NATIVE,
            KM_PROFILE_WIN, KM_SWAP_ALT_GUI, PRUNE_SHADOW_DEVICES, REMOVE_ACCOUNT,
            REMOVE_ACCOUNT_DEVICE, REMOVE_SHARED_REPO, ROTATE_IDENTITY,
            SAVE_RELAY, TOGGLE_ACCOUNT, TOGGLE_ADD_ACCOUNT, TOGGLE_AUTO, TOGGLE_PAIR_QR,
            TOGGLE_SHARE, TOGGLE_SWAP, USE_CODEBERG, USE_CUSTOM_GITEA, USE_CUSTOM_GITLAB,
            USE_GITEE, USE_GITHUB, USE_GITLAB,
        };
        use rf_personal::AccountProvider;
        if let Some(idx) = REMOVE_ACCOUNT.iter().position(|a| *a == action) {
            let acc = self
                .personal
                .as_ref()
                .and_then(|p| p.view().accounts.get(idx).cloned());
            if let Some(acc) = acc {
                let who = if !acc.login.is_empty() {
                    format!("{} ({})", acc.login, acc.provider.label())
                } else {
                    acc.label
                        .clone()
                        .unwrap_or_else(|| acc.provider.label().to_owned())
                };
                if self.arm_or_confirm(
                    action,
                    &format!("防误触：再次点击「确认移除?」解除绑定 {who}"),
                ) && let Some(p) = &self.personal
                {
                    p.remove_account(&acc.key);
                    self.bus.toast(format!("已移除 Git 通道 {who}"));
                }
            }
            return;
        }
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
        if let Some(idx) = REMOVE_ACCOUNT_DEVICE.iter().position(|a| *a == action) {
            let dev = self
                .personal
                .as_ref()
                .and_then(|p| p.own_devices().get(idx).cloned());
            if let Some(dev) = dev
                && self.arm_or_confirm(
                    action,
                    &format!("防误触：再次点击「确认移除?」从账号目录永久删除「{}」", dev.name),
                )
                && let Some(p) = &self.personal
            {
                match p.remove_device(&dev.fingerprint) {
                    Ok(_) => self.bus.toast(format!("已从账号目录移除设备「{}」", dev.name)),
                    Err(e) => self.bus.toast(format!("移除设备失败：{e}")),
                }
            }
            return;
        }
        if action == PRUNE_SHADOW_DEVICES {
            let shadows = self
                .personal
                .as_ref()
                .map(|p| p.stale_shadow_devices())
                .unwrap_or_default();
            if shadows.is_empty() {
                self.bus.toast("当前没有可清理的旧/重复设备记录");
                return;
            }
            if self.arm_or_confirm(
                action,
                &format!(
                    "防误触：再次点击「确认一键清理?」从全部 Git 账号删除 {} 条旧/重复记录",
                    shadows.len()
                ),
            ) && let Some(p) = &self.personal
            {
                let mut ok = 0usize;
                for (dev, _) in shadows {
                    if p.remove_device(&dev.fingerprint).is_ok() {
                        ok += 1;
                    }
                }
                self.bus.toast(format!("正在清理 {ok} 条旧/重复设备记录…"));
            }
            return;
        }
        if self.handle_git_login_action(action) {
            return;
        }
        match action {
            TOGGLE_ADD_ACCOUNT => {
                self.add_account_open = !self.add_account_open;
            }
            TOGGLE_PAIR_QR => {
                self.pair_qr_open = !self.pair_qr_open;
                if self.pair_qr_open {
                    self.refresh_pair_qr();
                } else {
                    self.pair_qr_surface.clear();
                }
            }
            COPY_LOCAL_FP => {
                if let Some(id) = self.identity() {
                    let hex = rf_personal::fingerprint_hex(id.fingerprint());
                    self.bus.copy_text(&hex, "本机 64 位设备指纹");
                } else {
                    self.bus.toast("尚未加载本机设备指纹");
                }
            }
            COPY_PAIR_URI => {
                if let Some(uri) = self.current_pairing_uri() {
                    self.bus.copy_text(&uri, "配对链接");
                } else {
                    self.bus.toast("尚未加载本机设备指纹");
                }
            }
            ROTATE_IDENTITY => {
                if self.arm_or_confirm(
                    ROTATE_IDENTITY,
                    "防误触：再次点击「确认轮换?」生成全新设备密钥（需重启应用生效）",
                ) {
                    match Identity::rotate(&self.data_dir.join("identity")) {
                        Ok((new_id, _)) => {
                            let fp = new_id.fingerprint().to_string();
                            self.identity = Some(Arc::new(new_id));
                            self.identity_error = None;
                            if self.pair_qr_open {
                                self.refresh_pair_qr();
                            } else {
                                self.pair_qr_surface.clear();
                            }
                            self.bus.toast(format!(
                                "已轮换设备密钥（新指纹 {}…），请重启应用同步账号",
                                &fp[..fp.len().min(14)]
                            ));
                        }
                        Err(e) => self.bus.toast(format!("轮换设备密钥失败：{e}")),
                    }
                }
            }
            SYNC_DEVICES => {
                if let Some(p) = &self.personal {
                    p.sync();
                    self.bus.toast("正在并行同步全部 Git 备份通道…");
                }
            }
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
                let next = if self.cached_keymap.profile == KeymapProfile::Native {
                    KeymapProfile::Auto
                } else {
                    KeymapProfile::Native
                };
                self.update_keymap(
                    |k| k.profile = next,
                    false,
                    if next == KeymapProfile::Auto {
                        "已切换为跨系统智能适配键位"
                    } else {
                        "已切换为原生直通键位"
                    },
                );
            }
            KM_PROFILE_AUTO => self.update_keymap(|k| k.profile = KeymapProfile::Auto, false, "跨设备键位：智能适配"),
            KM_PROFILE_MAC => self.update_keymap(|k| k.profile = KeymapProfile::Mac, false, "跨设备键位：统一 Mac 风格"),
            KM_PROFILE_WIN => self.update_keymap(|k| k.profile = KeymapProfile::Windows, false, "跨设备键位：统一 Win 风格"),
            KM_PROFILE_NATIVE => self.update_keymap(|k| k.profile = KeymapProfile::Native, false, "跨设备键位：原生直通"),
            KM_SWAP_ALT_GUI => {
                let next = !self.cached_keymap.swap_alt_gui;
                let extras = self.cached_keymap.local_apply_extras;
                self.update_keymap(
                    |k| k.swap_alt_gui = next,
                    extras,
                    if next {
                        "已开启 Alt/Option 与 Win/⌘ 互换"
                    } else {
                        "已关闭 Alt/Option 与 Win/⌘ 互换"
                    },
                );
            }
            KM_INVERT_WHEEL => {
                let next = !self.cached_keymap.invert_wheel;
                self.update_keymap(
                    |k| k.invert_wheel = next,
                    false,
                    if next {
                        "已开启远端滚轮方向反转"
                    } else {
                        "已恢复远端滚轮原生方向"
                    },
                );
            }
            KM_CAPS_NATIVE => {
                let extras = self.cached_keymap.local_apply_extras;
                self.update_keymap(|k| k.caps_lock = CapsLockMode::Native, extras, "Caps Lock：原生");
            }
            KM_CAPS_CTRL => {
                let extras = self.cached_keymap.local_apply_extras;
                self.update_keymap(|k| k.caps_lock = CapsLockMode::Ctrl, extras, "Caps Lock：映射为 Ctrl");
            }
            KM_CAPS_ESC => {
                let extras = self.cached_keymap.local_apply_extras;
                self.update_keymap(|k| k.caps_lock = CapsLockMode::Escape, extras, "Caps Lock：映射为 Escape");
            }
            KM_LOCAL_NATIVE => self.update_keymap(|k| k.local_style = LocalKeyStyle::Native, true, "本机键位已还原为系统原生"),
            KM_LOCAL_WIN => self.update_keymap(|k| k.local_style = LocalKeyStyle::Windows, true, "本机键位已切换为 Windows 风格"),
            KM_LOCAL_MAC_ALT => self.update_keymap(|k| k.local_style = LocalKeyStyle::MacAlt, true, "本机键位已切换为 Mac 风格（Ctrl↔Alt）"),
            KM_LOCAL_MAC_GUI => self.update_keymap(|k| k.local_style = LocalKeyStyle::MacGui, true, "本机键位已切换为 Mac 风格（Ctrl↔Win）"),
            KM_LOCAL_EXTRAS => {
                let next = !self.cached_keymap.local_apply_extras;
                self.update_keymap(
                    |k| k.local_apply_extras = next,
                    true,
                    if next {
                        "已将 Alt/⌘ 与 Caps Lock 同步应用到本机"
                    } else {
                        "已停止将 Alt/⌘ 与 Caps Lock 应用到本机"
                    },
                );
            }
            TOGGLE_REMOTE_SCREEN => self.toggle_remote_screen(),
            TOGGLE_PRIVACY_SCREEN => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && c.active
                {
                    let next = match c.peer_privacy_pending {
                        Some((want, _)) => !want,
                        None => !c.peer_privacy_active,
                    };
                    c.set_peer_privacy(next);
                }
            }
            TOGGLE_SLEEP_ON_DISCONNECT => {
                if let Some(core) = &self.core
                    && let Ok(mut c) = core.lock()
                    && c.active
                {
                    let next = !c.peer_sleep_on_disconnect;
                    c.set_peer_sleep_on_disconnect(next);
                    self.bus.toast(if next {
                        "已开启：断开控制后自动熄灭远端屏幕"
                    } else {
                        "已关闭：断开控制后不自动熄灭远端屏幕"
                    });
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
            USE_GITHUB | USE_GITEE | USE_GITLAB | USE_CODEBERG => {
                let token = self.token.trim().to_owned();
                if token.is_empty() {
                    self.bus.toast("请先粘贴个人访问令牌 (PAT)");
                    return;
                }
                let provider = if action == USE_GITHUB {
                    AccountProvider::GitHub
                } else if action == USE_GITEE {
                    AccountProvider::Gitee
                } else if action == USE_GITLAB {
                    AccountProvider::GitLab
                } else {
                    AccountProvider::Gitea
                };
                let label = std::mem::take(&mut self.backup_label);
                self.token.clear();
                self.add_account_open = false;
                if let Some(p) = &self.personal {
                    p.add_backup_account(
                        provider,
                        None,
                        &token,
                        (!label.is_empty()).then_some(label.as_str()),
                    );
                    self.bus.toast(format!(
                        "正在添加 {} 备份通道并并行同步…",
                        if action == USE_CODEBERG {
                            "Codeberg"
                        } else {
                            provider.label()
                        }
                    ));
                }
            }
            USE_CUSTOM_GITEA | USE_CUSTOM_GITLAB => {
                let url = self.custom_git_url.trim().to_owned();
                let token = self.token.trim().to_owned();
                if url.is_empty() || token.is_empty() {
                    self.bus.toast("请填写自建 Git 实例地址与个人访问令牌");
                    return;
                }
                let provider = if action == USE_CUSTOM_GITEA {
                    AccountProvider::Gitea
                } else {
                    AccountProvider::GitLab
                };
                let label = std::mem::take(&mut self.backup_label);
                self.token.clear();
                self.custom_git_url.clear();
                self.add_account_open = false;
                if let Some(p) = &self.personal {
                    p.add_backup_account(
                        provider,
                        Some(&url),
                        &token,
                        (!label.is_empty()).then_some(label.as_str()),
                    );
                    self.bus.toast(format!("正在接入自建实例 {url} 并行同步…"));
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
            f if f == crate::page::QUICK_LOGIN_TOKEN => self.quick_login_token = trimmed,
            f if f == crate::page::BACKUP_LABEL => self.backup_label = trimmed,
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
        self.bus.set_remote_busy(rf_plugin::BUSY_KVM_CONTROL, false);
        self.bus.set_remote_busy(rf_plugin::BUSY_KVM_AGENT, false);
        if self.bus.is_update_restarting() {
            self.save_update_restore_state();
        }
        // 退出时自动还原由本程序应用过的系统级键位映射（若从未改动过则为空操作）。
        let _ = platform().set_local_keymap(rf_platform::LocalKeymapSpec::default());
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

    /// 模拟平台：记录注入、光标移动、冻结与隐私黑屏状态，不触碰真实输入。
    #[derive(Clone, Default)]
    struct Mock {
        injected: Arc<Mutex<Vec<Injected>>>,
        frozen: Arc<Mutex<bool>>,
        warps: Arc<Mutex<Vec<(f64, f64)>>>,
        board: Arc<Mutex<(u64, String)>>,
        privacy_supported: bool,
        privacy_active: Arc<AtomicBool>,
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
            let mut info = BackendInfo::unimplemented("mock");
            info.capabilities.privacy_screen = self.privacy_supported;
            info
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
        fn set_privacy_screen(&self, enabled: bool) -> Result<(), PlatformError> {
            if !self.privacy_supported {
                return Err(PlatformError::Unsupported);
            }
            self.privacy_active.store(enabled, Ordering::SeqCst);
            Ok(())
        }
        fn privacy_screen_active(&self) -> bool {
            self.privacy_active.load(Ordering::SeqCst)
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
            core.tick();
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
        let mut clip_sync = None;
        let mut step = |agent: &mut Agent, core: &mut ControllerCore| {
            agent.tick(&am);
            while let Some(ev) = core.link().try_recv() {
                core.on_link(ev, &cm);
            }
            core.tick();
            if let Some((link, granted, incoming)) = core.take_clipboard_work() {
                controller::sync_clipboard(&mut clip_sync, &link, granted, incoming, &cm);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut wait = |agent: &mut Agent,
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

    #[test]
    fn device_hub_paginates_searches_and_auto_compacts_fifty_devices() {
        let base = std::env::temp_dir().join(format!("rf-kvm-scale50-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let hub = rf_personal::memory::MemoryHub::default();
        {
            let mut files = hub.files.lock().unwrap();
            for i in 0..50u32 {
                let fp_hex = format!("{i:064x}");
                let os = if i % 2 == 0 { "Linux" } else { "Windows" };
                let json = format!(
                    r#"{{"fingerprint":"{fp_hex}","owner":"alice","name":"Cluster-Node-{i:02}","os":"{os}","addrs":["10.88.0.{ip}"],"services":{{"kvm":47801,"desktop":47802}},"updated":{ts}}}"#,
                    ip = i + 1,
                    ts = 1_700_000_000 + u64::from(i),
                );
                files.insert(
                    format!(
                        "alice/{}/{}/{fp_hex}.json",
                        rf_personal::REPO,
                        rf_personal::DEVICES_DIR
                    ),
                    (json.into_bytes(), format!("sha-{i}")),
                );
            }
        }
        let p = personal(&base, &hub, true);
        synced(&p);

        let mut plug = KvmPlugin {
            personal: Some(p),
            share_off: true,
            auto_share: false,
            prober: probe::Prober::default(),
            probe_version: 0,
            dock_revision: 0,
            probe_updated: None,
            relay_synced_ms: None,
            env_synced_ms: None,
            cached_lan_addrs: Vec::new(),
            cached_local_screens: Vec::new(),
            cached_ax_granted: true,
            cached_keymap: KeymapConfig::default(),
            local_keymap_init: false,
            local_keymap_error: None,
            cached_dwell_ms: 0,
            cached_pointer_scale: 100,
            cached_remote_screen: false,
            token: String::new(),
            backup_label: String::new(),
            custom_git_url: String::new(),
            add_account_open: false,
            pair_qr_open: false,
            pair_qr_surface: VideoSurface::new(),
            shared_repo: String::new(),
            relay_addr: String::new(),
            relay_token: String::new(),
            device_filter: DeviceFilter::All,
            device_search: String::new(),
            device_page: 0,
            kvm_page_idx: 0,
            compact_list: None,
            bus: AppBus::new(),
            confirm: None,
            confirm_stop_share: false,
            remote_settings_open: false,
            restore_checked: false,
            pending_locked_restore: false,
            reconnect: None,
            handshake_reconnect: None,
            last_agent_injected: 0,
            last_agent_input_at: None,
            git_login: None,
            quick_login_token: String::new(),
            data_dir: base.clone(),
            identity: None,
            identity_error: None,
            waker: None,
            agent: AgentWorker::new(Agent::new(AGENT)),
            addr: String::new(),
            displays_polled: 0,
            connecting: None,
            known: KnownPeers::load(base.join("known.txt")),
            allowed: AllowedControllers::load(base.join("allowed.txt")),
            session_addr: None,
            mismatch: None,
            core: None,
        connected_peer_hex: None,
            clipboard: None,
            video_decoder: controller::KvmVideoDecoder::new(),
            touchpad_mode: true,
            capture: None,
            received: Vec::new(),
            ctl_message: None,
        };

        assert_eq!(plug.all_devices().len(), 50);
        assert!(plug.use_compact_list(50), "50 台设备应自动启用紧凑列表");

        let (p0, idx0, pages, total) = plug.paged_devices();
        assert_eq!((p0.len(), idx0, pages, total), (24, 0, 3, 50));

        plug.act(PAGE, PAGE_NEXT);
        let (p1, idx1, _, _) = plug.paged_devices();
        assert_eq!((p1.len(), idx1), (24, 1));

        plug.act(PAGE, PAGE_NEXT);
        let (p2, idx2, _, _) = plug.paged_devices();
        assert_eq!((p2.len(), idx2), (2, 2));

        // 跨分页搜索第 49 台设备，自动回到第 1 页并精确定位。
        plug.field_changed(PAGE, DEVICE_SEARCH, "Node-48".to_owned());
        let (found, idx_f, pages_f, total_f) = plug.paged_devices();
        assert_eq!((found.len(), idx_f, pages_f, total_f), (1, 0, 1, 1));
        assert_eq!(found[0].name, "Cluster-Node-48");

        // 短码快速解析同样穿透全量 50 台。
        let code49 = format!("{:064x}", 49u32);
        let resolved = plug
            .resolve_device_by_code(&code49)
            .expect("应跨分页按指纹匹配到第 50 台设备");
        assert_eq!(resolved.name, "Cluster-Node-49");

        let _ = std::fs::remove_dir_all(base);
    }

    /// 远程无缝切屏模式端到端验证：把对方排列在上方，鼠标穿过顶部边缘进入对方底部时立即弹出远端实时画面
    /// 并提示「移回下边缘」，穿回本机时叠加层瞬间隐藏并暂停推流。
    #[test]
    fn remote_screen_mode_streams_overlay_on_top_edge_cross_and_hides_on_return() {
        use rf_platform::{ScreenFrame, ScreenStream};

        struct FakeStream {
            sent: bool,
        }
        impl ScreenStream for FakeStream {
            fn latest(&mut self) -> Option<ScreenFrame> {
                if self.sent {
                    return None;
                }
                self.sent = true;
                Some(ScreenFrame {
                    width: 64,
                    height: 64,
                    stride: 64 * 4,
                    data: vec![0x42; 64 * 64 * 4],
                })
            }
        }

        let mock = Mock::default();
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let media = rf_session::video::Media {
            capture: Arc::new(|_, _| Ok(Box::new(FakeStream { sent: false }))),
            encoder: None,
            decoder: None,
        };
        let mut agent = Agent::new(AGENT).with_view(Box::new(move |link, displays| {
            rf_session::video::start_stream(link, displays, media.clone(), true)
        }));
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
        core.set_remote_screen_mode(true);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            agent.tick(&mock);
            while let Some(ev) = core.link().try_recv() {
                core.on_link(ev, &mock);
            }
            core.tick();
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &mock);
            }
            if core.active && core.arrangement().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.active);
        assert!(core.supports_remote_screen(), "被控端应授予按需画面能力");
        let mut decoder = controller::KvmVideoDecoder::new();
        // 把对方屏幕排列在本机上方，此时光标仍在本机，不应弹出叠加层。
        assert!(core.snap_side(crate::layout::SnapSide::Top).is_some());
        assert!(core.remote_overlay_meta().is_none());

        // 鼠标穿过本机顶部边缘（y = 0 继续上推 dy = -12）进入上方远端电脑底部。
        let verdict = core.on_input(
            rf_platform::CapturedInput::PointerMove {
                x: 400.0,
                y: 0.0,
                dx: 0,
                dy: -12,
            },
            &mock,
        );
        assert_eq!(verdict, CaptureVerdict::Swallow);
        assert!(core.remote_active());
        let (_, _, edge_hint, privacy_on, cursor_norm) = core
            .remote_overlay_meta()
            .expect("越边进入上方电脑时应立即弹出无缝切屏叠加层");
        assert!(cursor_norm.is_none());
        let banner = ControllerCore::format_overlay_banner("StudioMac", edge_hint, privacy_on);
        assert!(banner.contains("移回下边缘"), "banner={banner}");

        // 等待远端按需推流送达首帧真实画面（64x64），由锁外 `KvmVideoDecoder` 独立解码。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_frame = false;
        while Instant::now() < deadline {
            agent.tick(&mock);
            let link = core.link_arc();
            let mut video_frames = Vec::new();
            while let Some(ev) = link.try_recv() {
                match ev {
                    rf_link::LinkEvent::Frame {
                        kind: rf_link::ChannelKind::Video,
                        payload,
                    } => video_frames.push(payload),
                    other => core.on_link(other, &mock),
                }
            }
            core.tick();
            let dir = core.take_video_directive();
            decoder.sync_reset(dir.reset_gen);
            if dir.want_video {
                for payload in video_frames {
                    decoder.on_video_frame(&payload, &link);
                }
            }
            if let Some((_, _, hint, priv_on, cursor_norm)) = core.remote_overlay_meta() {
                let ov = decoder.overlay(
                    ControllerCore::format_overlay_banner("StudioMac", hint, priv_on),
                    cursor_norm,
                );
                if ov.width == 64 && ov.height == 64 {
                    got_frame = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(got_frame, "无缝切屏激活后应立刻收到远端实时画面帧");

        // 鼠标穿回下边缘回到本机：叠加层瞬间消失。
        core.return_local(&mock);
        assert!(!core.remote_active());
        assert!(core.remote_overlay_meta().is_none());

        core.disconnect(&mock);
        agent.stop();
    }

    /// 锁争用隔离验证：当 UI 线程短暂持有 `ControllerCore` 互斥锁时，`CaptureDispatch` 绝不阻塞，
    /// 本地态立即 `Pass`，远端态立即 `Swallow` 并将按键按 FIFO 暂存，待锁释放后完整转发不丢键。
    #[test]
    fn capture_dispatch_never_blocks_and_isolates_contended_remote_input() {
        let mock = Mock::default();
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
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
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            agent.tick(&mock);
            while let Some(ev) = core.link().try_recv() {
                core.on_link(ev, &mock);
            }
            core.tick();
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &mock);
            }
            if core.active && core.arrangement().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.active);
        assert!(core.snap_side(crate::layout::SnapSide::Right).is_some());

        let shared = Arc::new(Mutex::new(core));
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_clone = wakes.clone();
        let mut dispatch = CaptureDispatch::new(
            shared.clone(),
            Some(Arc::new(move || {
                wakes_clone.fetch_add(1, Ordering::Relaxed);
            })),
        );

        // 1. 本地态锁争用：直接 Pass，不阻塞也不入队。
        {
            let _guard = shared.lock().unwrap();
            let v = dispatch.handle(
                rf_platform::CapturedInput::Key {
                    usage: 0x04,
                    pressed: true,
                },
                &mock,
            );
            assert_eq!(v, CaptureVerdict::Pass);
            assert_eq!(wakes.load(Ordering::Relaxed), 0);
        }

        // 2. 越过右边缘切换到远端（Mock 主屏 1000×800）。
        let v = dispatch.handle(
            rf_platform::CapturedInput::PointerMove {
                x: 999.0,
                y: 300.0,
                dx: 20,
                dy: 0,
            },
            &mock,
        );
        assert_eq!(v, CaptureVerdict::Swallow);
        let forwarded_before = shared.lock().unwrap().forwarded;

        // 3. 远端态锁争用：立刻 Swallow 并入队（不泄漏给本机），同时唤醒 UI。
        {
            let _guard = shared.lock().unwrap();
            assert_eq!(
                dispatch.handle(
                    rf_platform::CapturedInput::Key {
                        usage: 0x04,
                        pressed: true,
                    },
                    &mock,
                ),
                CaptureVerdict::Swallow
            );
            assert_eq!(
                dispatch.handle(
                    rf_platform::CapturedInput::Key {
                        usage: 0x04,
                        pressed: false,
                    },
                    &mock,
                ),
                CaptureVerdict::Swallow
            );
        }
        assert!(wakes.load(Ordering::Relaxed) >= 2);

        // 4. 释放锁后下一次回调自动按 FIFO 冲刷之前暂存的 2 个按键 + 本次按键（共 3 次转发）。
        assert_eq!(
            dispatch.handle(
                rf_platform::CapturedInput::Key {
                    usage: 0x05,
                    pressed: true,
                },
                &mock,
            ),
            CaptureVerdict::Swallow
        );
        let forwarded_after = shared.lock().unwrap().forwarded;
        assert!(
            forwarded_after >= forwarded_before + 3,
            "before={forwarded_before}, after={forwarded_after}"
        );

        // 5. 返回本机后锁争用恢复 Pass，绝不误吞本机输入。
        shared.lock().unwrap().return_local(&mock);
        {
            let _guard = shared.lock().unwrap();
            assert_eq!(
                dispatch.handle(
                    rf_platform::CapturedInput::Button {
                        button: 1,
                        pressed: true,
                    },
                    &mock,
                ),
                CaptureVerdict::Pass
            );
        }

        // 6. 模拟对端更新重启（优雅关闭）：即使 active 变为 false，ever_active 仍保持 true 供自动重连，
        //    且原子 remote_active 标志立即清零、锁争用时绝不再吞本机输入。
        {
            let mut c = shared.lock().unwrap();
            assert!(c.ever_active);
            let _ = c.on_input(
                rf_platform::CapturedInput::PointerMove {
                    x: 999.0,
                    y: 300.0,
                    dx: 20,
                    dy: 0,
                },
                &mock,
            );
            assert!(c.remote_active());
        }
        agent.stop();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut closed = false;
        while Instant::now() < deadline {
            let link = shared.lock().unwrap().link_arc();
            while let Some(ev) = link.try_recv() {
                shared.lock().unwrap().on_link(ev, &mock);
            }
            shared.lock().unwrap().tick();
            if shared.lock().unwrap().closed.is_some() {
                shared.lock().unwrap().return_local(&mock);
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(closed, "对端关闭后控制端应收到关闭事件");
        {
            let c = shared.lock().unwrap();
            assert!(!c.active);
            assert!(c.ever_active);
            assert_eq!(
                dispatch.handle(
                    rf_platform::CapturedInput::Key {
                        usage: 0x04,
                        pressed: true,
                    },
                    &mock,
                ),
                CaptureVerdict::Pass
            );
        }
    }

    #[test]
    fn kvm_privacy_toggle_waits_for_confirmation_and_reports_unsupported_cleanly() {
        let make_pair = |mock: &Mock| -> (Agent, ControllerCore) {
            let mut agent = Agent::new(AGENT);
            let a_id = Identity::generate().unwrap();
            let c_id = Identity::generate().unwrap();
            agent.start(&a_id, None, 0);
            let port = agent.listening().unwrap().port();
            let link = rf_link::connect(&format!("127.0.0.1:{port}"), &c_id, None, None).unwrap();
            let mut core =
                ControllerCore::new(Arc::new(link), local_screens(mock), c_id.fingerprint(), None)
                    .unwrap();
            assert!(pump(&mut agent, &mut core, mock, |a, _| {
                a.conn.as_ref().is_some_and(|c| c.prompt.is_some())
            }));
            agent.decide(true, mock);
            assert!(pump(&mut agent, &mut core, mock, |_, c| c.active));
            (agent, core)
        };

        // 1. 支持隐私黑屏的对端：请求进入 pending 态，不乐观乱跳，收到对端确认后同步状态与无缝切屏提示。
        let mock_ok = Mock {
            privacy_supported: true,
            ..Mock::default()
        };
        let (mut agent, mut core) = make_pair(&mock_ok);
        core.set_remote_screen_mode(true);
        assert!(!core.peer_privacy_active);
        assert!(core.peer_privacy_pending.is_none());

        core.set_peer_privacy(true);
        assert!(
            !core.peer_privacy_active,
            "收到被控端确认前绝不可乐观翻转开关状态"
        );
        assert!(matches!(core.peer_privacy_pending, Some((true, _))));
        // 快速连点相同请求应防抖去重，不引发乒乓。
        core.set_peer_privacy(true);

        assert!(pump(&mut agent, &mut core, &mock_ok, |_, c| {
            c.peer_privacy_active && c.peer_privacy_pending.is_none()
        }));
        assert!(mock_ok.privacy_screen_active());
        assert!(
            core.take_privacy_toast()
                .is_some_and(|m| m.contains("已开启远端隐私黑屏防窥"))
        );
        let banner = ControllerCore::format_overlay_banner("MSI2024", "移回下边缘", true);
        assert!(banner.contains("防窥中"), "banner={banner}");

        // 关闭隐私黑屏：同样等待确认后同步。
        core.set_peer_privacy(false);
        assert!(matches!(core.peer_privacy_pending, Some((false, _))));
        assert!(pump(&mut agent, &mut core, &mock_ok, |_, c| {
            !c.peer_privacy_active && c.peer_privacy_pending.is_none()
        }));
        assert!(!mock_ok.privacy_screen_active());
        assert!(
            core.take_privacy_toast()
                .is_some_and(|m| m.contains("已解除远端隐私黑屏"))
        );
        core.disconnect(&mock_ok);
        agent.stop();

        // 2. 不支持隐私黑屏的对端：不会先显示“已开启”再弹回，直接明确提示“暂不支持”。
        let mock_no = Mock {
            privacy_supported: false,
            ..Mock::default()
        };
        let (mut agent2, mut core2) = make_pair(&mock_no);
        core2.set_peer_privacy(true);
        assert!(pump(&mut agent2, &mut core2, &mock_no, |_, c| {
            c.peer_privacy_pending.is_none()
        }));
        assert!(!core2.peer_privacy_active);
        assert!(
            core2
                .take_privacy_toast()
                .is_some_and(|m| m.contains("暂不支持"))
        );
        core2.disconnect(&mock_no);
        agent2.stop();
    }
}
