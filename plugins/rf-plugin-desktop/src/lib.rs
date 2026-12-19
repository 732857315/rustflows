//! 远程桌面插件（README §5）。
//!
//! - 观看端：在所有平台上可用（包括手机和 Meta Quest），解码对方画面并把画面上的鼠标、键盘
//!   转发给对方；
//! - 被控端：在能采集屏幕的平台上（目前为 macOS）默认开启，按图块编码推送画面，可以注入键鼠；
//! - 同一 GitHub/Gitee 账号的设备之间直接连接；其他设备只需输入 IP，首次核对验证码，被控端
//!   每次需要本机同意（连接、同意与信任由 rf-session 与 rf-personal 提供）。

mod stream;
mod viewer;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, Identity, LinkError, PathKind, RelayService};
use rf_personal::{DeviceRecord, Personal, lan_addresses};
use rf_platform::{FormFactor, PlatformBackend, SystemAction};
use rf_plugin::{
    ActionId, AppBus, Badge, Capability, CapabilitySet, DeviceKind, FieldId, ListRow, Manifest,
    Maturity, PageIcon, PageId, PageSpec, Plugin, TOGGLE_FULLSCREEN, TabItem, Tile, Tone,
    ToolbarAction, VideoGridTile, VideoInput, View, Waker,
};
use rf_session::{
    Agent, AgentOptions, AgentWorker, AllowedControllers, Connecting, GitConnector, KnownPeers,
    Prefs, RelayTarget, RemoteSettingsHost, RemoteSettingsPatch, connect_in_background,
    connect_smart, downloads_dir, format_host_port, format_size, join_remote_path, normalize_addr,
    prefs_path,
};

use crate::stream::{DecoderFactory, Media};
use crate::viewer::Viewer;

const MANIFEST: Manifest = Manifest {
    id: "rustflows.desktop",
    name: "远程桌面",
    summary: "查看并操作其他设备的屏幕：多显示器切换、图块编码、远程键鼠；本人设备直接连接。",
    maturity: Maturity::Ready,
    capabilities: CapabilitySet::EMPTY
        .with(Capability::View)
        .with(Capability::Input),
    platforms: rf_plugin::ALL_PLATFORMS,
};

/// 页面。
pub const PAGE: PageId = PageId("desktop");
/// 对方地址。
pub const ADDR: FieldId = FieldId("desktop-addr");
const CONNECT: ActionId = ActionId("desktop-connect");
const DISCONNECT: ActionId = ActionId("desktop-disconnect");
const DISCONNECT_ALL: ActionId = ActionId("desktop-disconnect-all");
const TOGGLE_GRID: ActionId = ActionId("desktop-toggle-grid");
const TOGGLE_ADD: ActionId = ActionId("desktop-toggle-add");
const REVERIFY: ActionId = ActionId("desktop-reverify");
const ALLOW: ActionId = ActionId("desktop-allow");
const DENY: ActionId = ActionId("desktop-deny");
const DROP_PEER: ActionId = ActionId("desktop-drop");
const TOGGLE_SHARE: ActionId = ActionId("desktop-share");
const TOGGLE_DEFAULT_VIEW_ONLY: ActionId = ActionId("desktop-default-view-only");
const TOGGLE_ALLOW_REMOTE_SETTINGS: ActionId = ActionId("desktop-allow-remote-settings");
const TOGGLE_ALLOW_REMOTE_SHELL: ActionId = ActionId("desktop-allow-remote-shell");
const TOGGLE_LOCAL_PRIVACY_DEFAULT: ActionId = ActionId("desktop-local-privacy-default");
const TOGGLE_LOCAL_SLEEP_ON_END: ActionId = ActionId("desktop-local-sleep-on-end");
const TOGGLE_PRIVACY_SCREEN: ActionId = ActionId("desktop-privacy-screen");
const TOGGLE_SLEEP_ON_DISCONNECT: ActionId = ActionId("desktop-sleep-on-disconnect");
const TOGGLE_FIT: ActionId = ActionId("desktop-fit");
const TOGGLE_READONLY: ActionId = ActionId("desktop-readonly");
const CYCLE_QUALITY: ActionId = ActionId("desktop-quality");
const TOGGLE_MORE: ActionId = ActionId("desktop-more");
const TOGGLE_AUDIO: ActionId = ActionId("desktop-audio");
const SEND_CAD: ActionId = ActionId("desktop-send-cad");
const SEND_LOCK: ActionId = ActionId("desktop-send-lock");
const SEND_SLEEP: ActionId = ActionId("desktop-send-sleep");
const SEND_REBOOT: ActionId = ActionId("desktop-send-reboot");
const SEND_SHUTDOWN: ActionId = ActionId("desktop-send-shutdown");
const VOL_DOWN: ActionId = ActionId("desktop-vol-down");
const VOL_MUTE: ActionId = ActionId("desktop-vol-mute");
const VOL_UP: ActionId = ActionId("desktop-vol-up");
const SEND_RIGHT_CLICK: ActionId = ActionId("desktop-send-right-click");
const SEND_ESC: ActionId = ActionId("desktop-send-esc");
const SEND_SUPER: ActionId = ActionId("desktop-send-super");
const SEND_COPY: ActionId = ActionId("desktop-send-copy");
const SEND_PASTE: ActionId = ActionId("desktop-send-paste");
const SHOW_SOFT_KBD: ActionId = ActionId("desktop-show-soft-kbd");
const MOBILE_TEXT_FIELD: FieldId = FieldId("desktop-mobile-text");
const SEND_MOBILE_TEXT: ActionId = ActionId("desktop-send-mobile-text");
const SEND_ENTER: ActionId = ActionId("desktop-send-enter");
const SEND_BACKSPACE: ActionId = ActionId("desktop-send-backspace");
const SEND_TAB: ActionId = ActionId("desktop-send-tab");
const SEND_SWITCH_APP: ActionId = ActionId("desktop-send-switch-app");
const SCREENSHOT: ActionId = ActionId("desktop-screenshot");
const TOGGLE_FILES: ActionId = ActionId("desktop-files");
const FILES_HOME: ActionId = ActionId("desktop-files-home");
const FILES_UP: ActionId = ActionId("desktop-files-up");
const FILES_REFRESH: ActionId = ActionId("desktop-files-refresh");
const FILES_MKDIR_FIELD: FieldId = FieldId("desktop-files-mkdir-field");
const FILES_MKDIR: ActionId = ActionId("desktop-files-mkdir");
const FILES_RENAME_FIELD: FieldId = FieldId("desktop-files-rename-field");
const FILES_RENAME_APPLY: ActionId = ActionId("desktop-files-rename-apply");
const FILES_RENAME_CANCEL: ActionId = ActionId("desktop-files-rename-cancel");
const RS_TOGGLE_REMOTE_SHELL: ActionId = ActionId("desktop-rs-remote-shell");
const TOGGLE_REMOTE_SETTINGS: ActionId = ActionId("desktop-remote-settings");
const RS_REFRESH: ActionId = ActionId("desktop-rs-refresh");
const RS_TOGGLE_CLIPBOARD: ActionId = ActionId("desktop-rs-clipboard");
const RS_TOGGLE_FILES: ActionId = ActionId("desktop-rs-files");
const RS_TOGGLE_SWAP: ActionId = ActionId("desktop-rs-swap");
const RS_TOGGLE_VIEW_ONLY: ActionId = ActionId("desktop-rs-view-only");
const RS_TOGGLE_PRIVACY_DEFAULT: ActionId = ActionId("desktop-rs-privacy-default");
const RS_TOGGLE_SLEEP_ON_END: ActionId = ActionId("desktop-rs-sleep-on-end");
const RS_CYCLE_DWELL: ActionId = ActionId("desktop-rs-dwell");
const RS_TOGGLE_AUTO_ACCEPT: ActionId = ActionId("desktop-rs-auto-accept");
const RS_TOGGLE_AUTOSTART: ActionId = ActionId("desktop-rs-autostart");
const RS_TOGGLE_AUTOSTART_AGENT: ActionId = ActionId("desktop-rs-autostart-agent");
const RS_RELAY_FIELD: FieldId = FieldId("desktop-rs-relay");
const RS_SAVE_RELAY: ActionId = ActionId("desktop-rs-save-relay");
const CONFIRM_STOP_SHARE: ActionId = ActionId("desktop-confirm-stop-share");
const CANCEL_STOP_SHARE: ActionId = ActionId("desktop-cancel-stop-share");
const COPY_LOCAL_IP: ActionId = ActionId("desktop-copy-ip");
const COPY_LOCAL_FP: ActionId = ActionId("desktop-copy-fp");
const TOGGLE_SHARE_QUICK: ActionId = ActionId("desktop-share-quick");
const SYNC_DEVICES: ActionId = ActionId("desktop-sync-devices");
#[cfg(target_os = "android")]
const ANDROID_AUTH_SCREEN: ActionId = ActionId("desktop-android-screen");
#[cfg(target_os = "android")]
const ANDROID_AUTH_A11Y: ActionId = ActionId("desktop-android-a11y");
const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
const MAX_VIEWERS: usize = 4;
const SELECT_VIEWER: [ActionId; MAX_VIEWERS] = [
    ActionId("desktop-viewer-0"),
    ActionId("desktop-viewer-1"),
    ActionId("desktop-viewer-2"),
    ActionId("desktop-viewer-3"),
];
const CLOSE_VIEWER: [ActionId; MAX_VIEWERS] = [
    ActionId("desktop-close-0"),
    ActionId("desktop-close-1"),
    ActionId("desktop-close-2"),
    ActionId("desktop-close-3"),
];
const CONNECT_RECENT: [ActionId; 6] = [
    ActionId("desktop-recent-0"),
    ActionId("desktop-recent-1"),
    ActionId("desktop-recent-2"),
    ActionId("desktop-recent-3"),
    ActionId("desktop-recent-4"),
    ActionId("desktop-recent-5"),
];
const FILE_ENTRY: [ActionId; 24] = [
    ActionId("desktop-file-0"),
    ActionId("desktop-file-1"),
    ActionId("desktop-file-2"),
    ActionId("desktop-file-3"),
    ActionId("desktop-file-4"),
    ActionId("desktop-file-5"),
    ActionId("desktop-file-6"),
    ActionId("desktop-file-7"),
    ActionId("desktop-file-8"),
    ActionId("desktop-file-9"),
    ActionId("desktop-file-10"),
    ActionId("desktop-file-11"),
    ActionId("desktop-file-12"),
    ActionId("desktop-file-13"),
    ActionId("desktop-file-14"),
    ActionId("desktop-file-15"),
    ActionId("desktop-file-16"),
    ActionId("desktop-file-17"),
    ActionId("desktop-file-18"),
    ActionId("desktop-file-19"),
    ActionId("desktop-file-20"),
    ActionId("desktop-file-21"),
    ActionId("desktop-file-22"),
    ActionId("desktop-file-23"),
];
const FILE_DELETE: [ActionId; 24] = [
    ActionId("desktop-fdel-0"),
    ActionId("desktop-fdel-1"),
    ActionId("desktop-fdel-2"),
    ActionId("desktop-fdel-3"),
    ActionId("desktop-fdel-4"),
    ActionId("desktop-fdel-5"),
    ActionId("desktop-fdel-6"),
    ActionId("desktop-fdel-7"),
    ActionId("desktop-fdel-8"),
    ActionId("desktop-fdel-9"),
    ActionId("desktop-fdel-10"),
    ActionId("desktop-fdel-11"),
    ActionId("desktop-fdel-12"),
    ActionId("desktop-fdel-13"),
    ActionId("desktop-fdel-14"),
    ActionId("desktop-fdel-15"),
    ActionId("desktop-fdel-16"),
    ActionId("desktop-fdel-17"),
    ActionId("desktop-fdel-18"),
    ActionId("desktop-fdel-19"),
    ActionId("desktop-fdel-20"),
    ActionId("desktop-fdel-21"),
    ActionId("desktop-fdel-22"),
    ActionId("desktop-fdel-23"),
];
const FILE_RENAME: [ActionId; 24] = [
    ActionId("desktop-fren-0"),
    ActionId("desktop-fren-1"),
    ActionId("desktop-fren-2"),
    ActionId("desktop-fren-3"),
    ActionId("desktop-fren-4"),
    ActionId("desktop-fren-5"),
    ActionId("desktop-fren-6"),
    ActionId("desktop-fren-7"),
    ActionId("desktop-fren-8"),
    ActionId("desktop-fren-9"),
    ActionId("desktop-fren-10"),
    ActionId("desktop-fren-11"),
    ActionId("desktop-fren-12"),
    ActionId("desktop-fren-13"),
    ActionId("desktop-fren-14"),
    ActionId("desktop-fren-15"),
    ActionId("desktop-fren-16"),
    ActionId("desktop-fren-17"),
    ActionId("desktop-fren-18"),
    ActionId("desktop-fren-19"),
    ActionId("desktop-fren-20"),
    ActionId("desktop-fren-21"),
    ActionId("desktop-fren-22"),
    ActionId("desktop-fren-23"),
];
const DEVICE_PAGE_SIZE: usize = 24;
const VIEW_DEVICE: [ActionId; DEVICE_PAGE_SIZE] = [
    ActionId("desktop-device-0"),
    ActionId("desktop-device-1"),
    ActionId("desktop-device-2"),
    ActionId("desktop-device-3"),
    ActionId("desktop-device-4"),
    ActionId("desktop-device-5"),
    ActionId("desktop-device-6"),
    ActionId("desktop-device-7"),
    ActionId("desktop-device-8"),
    ActionId("desktop-device-9"),
    ActionId("desktop-device-10"),
    ActionId("desktop-device-11"),
    ActionId("desktop-device-12"),
    ActionId("desktop-device-13"),
    ActionId("desktop-device-14"),
    ActionId("desktop-device-15"),
    ActionId("desktop-device-16"),
    ActionId("desktop-device-17"),
    ActionId("desktop-device-18"),
    ActionId("desktop-device-19"),
    ActionId("desktop-device-20"),
    ActionId("desktop-device-21"),
    ActionId("desktop-device-22"),
    ActionId("desktop-device-23"),
];
const DEVICE_SEARCH: FieldId = FieldId("desktop-device-search");
const CLEAR_DEVICE_SEARCH: ActionId = ActionId("desktop-clear-search");
const TOGGLE_DEVICE_VIEW: ActionId = ActionId("desktop-toggle-device-view");
const DEVICE_PAGE_PREV: ActionId = ActionId("desktop-device-page-prev");
const DEVICE_PAGE_NEXT: ActionId = ActionId("desktop-device-page-next");
const RETRY_RECONNECT_NOW: ActionId = ActionId("desktop-reconnect-now");
const CANCEL_RECONNECT: ActionId = ActionId("desktop-reconnect-cancel");
const RECONNECT_MAX_ATTEMPTS: u32 = 8;

#[derive(Debug, Clone)]
struct ReconnectTarget {
    fp: Option<Fingerprint>,
    addr: Option<String>,
    label: String,
    attempt: u32,
    next_at: Instant,
}
const DISPLAY: [ActionId; 8] = [
    ActionId("desktop-display-0"),
    ActionId("desktop-display-1"),
    ActionId("desktop-display-2"),
    ActionId("desktop-display-3"),
    ActionId("desktop-display-4"),
    ActionId("desktop-display-5"),
    ActionId("desktop-display-6"),
    ActionId("desktop-display-7"),
];

/// 远程桌面的默认监听端口。
pub(crate) const DEFAULT_PORT: u16 = 47802;
const MAX_FIELD: usize = 256;
const ACCOUNT_SYNC: Duration = Duration::from_secs(5 * 60);

/// 远程桌面服务：必须能提供画面，键鼠视系统能力授予；剪贴板与双向文件按本机偏好授予。
const AGENT: AgentOptions = AgentOptions {
    grantable: CapabilitySet::EMPTY
        .with(Capability::View)
        .with(Capability::Input)
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn)
        .with(Capability::FileOut)
        .with(Capability::Audio)
        .with(Capability::Terminal)
        .with(Capability::DeviceAdmin),
    required: Capability::View,
    thread_name: "rf-desktop-listen",
};

struct DesktopPlugin {
    data_dir: PathBuf,
    bus: AppBus,
    attention: bool,
    identity: Option<Arc<Identity>>,
    identity_error: Option<String>,
    waker: Option<Waker>,
    personal: Option<Personal>,
    agent: AgentWorker,
    share_off: bool,
    auto_share: bool,
    known: KnownPeers,
    allowed: AllowedControllers,
    recent: Vec<String>,
    addr: String,
    connecting: Option<Connecting>,
    session_addr: Option<String>,
    mismatch: Option<String>,
    /// 已连接的远端桌面会话（最多 4 路并发，支持单屏放大或 2×2 宫格同时观看）。
    viewers: Vec<Viewer>,
    /// 当前持有键鼠输入焦点的会话下标（其余会话明确只读）。
    active_viewer: usize,
    /// 多设备时是否使用宫格视图。
    grid_mode: bool,
    /// 已在观看时是否展开“添加设备”面板。
    adding_peer: bool,
    /// 工具栏折叠的扩展操作抽屉（缩放/只读/组合键/截图/远程设置）是否展开。
    more_open: bool,
    /// 移动端 / XR 头显内联软键盘文字发送栏是否展开及待发送文字。
    mobile_kbd_open: bool,
    mobile_text: String,
    /// 上次同步中继偏好的时间戳（毫秒），避免每次视频帧唤醒都读磁盘。
    relay_synced_ms: Option<u64>,
    /// 上次刷新本机网卡 IP 的时间戳（毫秒），避免 `view()` 内触发系统调用。
    env_synced_ms: Option<u64>,
    cached_local_ip: Option<String>,
    cached_prefs: Prefs,
    message: Option<String>,
    decoder: Option<DecoderFactory>,
    /// 本机收到的文件（最新的在后）。
    received: Vec<PathBuf>,
    /// 二次确认防误触状态（5 秒内再次点击同一敏感操作才真正执行）。
    confirm: Option<(ActionId, Instant)>,
    /// 暂停本机桌面共享的内联二次确认提示。
    confirm_stop_share: bool,
    /// 设备列表即时搜索、分页与紧凑列表开关（支持几十到 256 台设备）。
    device_search: String,
    device_page: usize,
    compact_devices: Option<bool>,
    /// 自动更新重启后的待恢复连接队列与宫格偏好。
    pending_restore: VecDeque<(Option<Fingerprint>, Option<String>)>,
    restore_checked: bool,
    restore_grid: bool,
    /// 对端意外断开（如对方自动更新重启）时的自动重连状态。
    reconnect: Option<ReconnectTarget>,
}

struct PersonalSettingsHost(Option<Personal>);

impl RemoteSettingsHost for PersonalSettingsHost {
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

/// 本人的设备请求查看本机：始终标记 `same_account`，并在本机允许时直接同意。
fn accept_own_device(agent: &mut Agent, personal: &Personal, platform: &dyn PlatformBackend) {
    if let Some(conn) = &mut agent.conn {
        conn.same_account = personal.same_account(conn.peer_fingerprint()).is_some();
    }
    let Some(fp) = agent
        .conn
        .as_ref()
        .filter(|c| c.prompt.is_some())
        .map(|c| c.peer_fingerprint())
    else {
        return;
    };
    match personal.auto_accept(fp) {
        Some(device) => {
            if let Some(conn) = &mut agent.conn {
                conn.trusted = Some(device.name);
                conn.same_account = true;
            }
            let _ = agent.take_attention();
            agent.decide(true, platform);
        }
        None if personal.same_account(fp).is_none() => {
            personal.sync_if_stale(Duration::from_secs(20));
        }
        None => {}
    }
}

fn platform() -> impl PlatformBackend {
    rf_platform::platform_backend()
}

/// 本机能否被查看（需要屏幕采集）。
fn can_share() -> bool {
    platform().info().capabilities.capture
}

fn share_off_path(data_dir: &Path) -> PathBuf {
    data_dir.join("desktop").join("share-off")
}

fn recent_path(data_dir: &Path) -> PathBuf {
    data_dir.join("desktop").join("recent.txt")
}

fn load_recent(data_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(recent_path(data_dir))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(CONNECT_RECENT.len())
        .map(str::to_owned)
        .collect()
}

fn save_recent(data_dir: &Path, items: &[String]) {
    let path = recent_path(data_dir);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, items.join("\n"));
}

/// 本机平台的采集与 H.264 编解码。
fn real_media() -> Media {
    Media {
        capture: Arc::new(|display, max_width| platform().screen_stream(display, max_width)),
        encoder: Some(Arc::new(|w, h, fps, rate| {
            platform().h264_encoder(w, h, fps, rate)
        })),
        decoder: Some(Arc::new(|| platform().h264_decoder())),
    }
}

/// 创建插件。`personal` 为本人设备目录：同一账号的设备之间直接连接。
pub fn plugin(data_dir: PathBuf, personal: Option<Personal>) -> Box<dyn Plugin> {
    plugin_with_bus(data_dir, personal, AppBus::new())
}

/// 创建接入应用总线的远程桌面插件（支持从工作台一键启动并弹出浮动提示）。
pub fn plugin_with_bus(
    data_dir: PathBuf,
    personal: Option<Personal>,
    bus: AppBus,
) -> Box<dyn Plugin> {
    Box::new(DesktopPlugin::new_with_bus(
        data_dir,
        personal,
        real_media(),
        bus,
    ))
}

impl DesktopPlugin {
    #[cfg(test)]
    fn new(data_dir: PathBuf, personal: Option<Personal>, media: Media) -> Self {
        Self::new_with_bus(data_dir, personal, media, AppBus::new())
    }

    fn new_with_bus(
        data_dir: PathBuf,
        personal: Option<Personal>,
        media: Media,
        bus: AppBus,
    ) -> Self {
        let share_off = share_off_path(&data_dir).exists();
        let cached_prefs = Prefs::load(&prefs_path(&data_dir));
        let cached_local_ip = lan_addresses().into_iter().next();
        let decoder = media.decoder.clone();
        let agent = Agent::new(AGENT)
            .with_view(Box::new(move |link, displays| {
                stream::start(link, displays, media.clone())
            }))
            .with_transfers(
                rf_session::prefs_path(&data_dir),
                rf_session::downloads_dir(&data_dir),
            )
            .with_remote_settings_host(Arc::new(PersonalSettingsHost(personal.clone())));
        let recent = load_recent(&data_dir);
        Self {
            known: KnownPeers::load(data_dir.join("devices").join("known.txt")),
            allowed: AllowedControllers::load(data_dir.join("devices").join("allowed.txt")),
            data_dir,
            bus,
            attention: false,
            identity: None,
            identity_error: None,
            waker: None,
            personal,
            agent: AgentWorker::new(agent),
            share_off,
            auto_share: !share_off,
            recent,
            addr: String::new(),
            connecting: None,
            session_addr: None,
            mismatch: None,
            viewers: Vec::new(),
            active_viewer: 0,
            grid_mode: false,
            adding_peer: false,
            more_open: false,
            mobile_kbd_open: false,
            mobile_text: String::new(),
            relay_synced_ms: None,
            env_synced_ms: None,
            cached_local_ip,
            cached_prefs,
            message: None,
            decoder,
            received: Vec::new(),
            confirm: None,
            confirm_stop_share: false,
            device_search: String::new(),
            device_page: 0,
            compact_devices: None,
            pending_restore: VecDeque::new(),
            restore_checked: false,
            restore_grid: false,
            reconnect: None,
        }
    }

    fn identity(&mut self) -> Option<Arc<Identity>> {
        if self.identity.is_none() && self.identity_error.is_none() {
            match rf_session::load_device_identity(&self.data_dir.join("identity")) {
                Ok((id, _)) => self.identity = Some(Arc::new(id)),
                Err(e) => self.identity_error = Some(e.to_string()),
            }
        }
        self.identity.clone()
    }

    fn agent_waker(&self) -> Option<Waker> {
        Some(self.agent.waker())
    }

    fn ensure_agent_driver(&mut self) {
        if self.waker.is_none() || self.agent.is_running() {
            return;
        }
        let personal = self.personal.clone();
        self.agent
            .start_driver("rf-desktop-agent", move |agent, platform| {
                if let Some(p) = &personal {
                    accept_own_device(agent, p, platform);
                }
            });
    }

    fn start_sharing(&mut self) {
        if !can_share() {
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
                let rx = p.register_issue_listener("desktop", id.clone(), agent_waker);
                self.agent.with(|agent| agent.set_external_incoming(Some(rx)));
                p.set_service("desktop", Some(addr.port()));
            }
            self.agent.notify();
            if self.share_off {
                self.share_off = false;
                let _ = std::fs::remove_file(share_off_path(&self.data_dir));
            }
        }
    }

    fn sync_relay(&mut self, id: &Arc<Identity>) {
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        self.cached_prefs = prefs.clone();
        for v in &mut self.viewers {
            v.set_keymap(prefs.keymap);
        }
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
                    RelayService::Desktop,
                    relay,
                    token,
                );
            });
            self.agent.notify();
        }
    }

    fn stop_sharing(&mut self) {
        self.agent.stop();
        platform().stop_screen_capture();
        if let Some(p) = &self.personal {
            p.unregister_issue_listener("desktop");
            p.set_service("desktop", None);
        }
        self.share_off = true;
        let path = share_off_path(&self.data_dir);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, b"");
    }

    /// 同一账号及共享仓库中提供远程桌面的全部设备（最多 256 台，不截断）。
    fn my_devices(&self) -> Vec<DeviceRecord> {
        self.personal
            .as_ref()
            .map(|p| p.view().devices)
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.services.contains_key("desktop"))
            .collect()
    }

    fn paged_devices(&self) -> (Vec<DeviceRecord>, usize, usize, usize) {
        let q = self.device_search.trim().to_ascii_lowercase();
        let q_hex: String = q.chars().filter(|c| !matches!(c, '-' | ' ' | '·')).collect();
        let filtered: Vec<DeviceRecord> = self
            .my_devices()
            .into_iter()
            .filter(|d| {
                if q.is_empty() {
                    return true;
                }
                d.name.to_ascii_lowercase().contains(&q)
                    || d.os.to_ascii_lowercase().contains(&q)
                    || d.fingerprint.to_ascii_lowercase().contains(&q)
                    || d.addrs
                        .iter()
                        .any(|a| a.to_ascii_lowercase().contains(&q))
                    || (!q_hex.is_empty() && d.fingerprint.to_ascii_lowercase().starts_with(&q_hex))
            })
            .collect();
        let total = filtered.len();
        let total_pages = total.div_ceil(DEVICE_PAGE_SIZE).max(1);
        let page = self.device_page.min(total_pages - 1);
        let start = page * DEVICE_PAGE_SIZE;
        let slice = filtered
            .into_iter()
            .skip(start)
            .take(DEVICE_PAGE_SIZE)
            .collect();
        (slice, page, total_pages, total)
    }

    fn use_compact_devices(&self, filtered_total: usize) -> bool {
        self.compact_devices.unwrap_or(filtered_total >= 9)
    }

    fn can_add_viewer(&self) -> bool {
        self.connecting.is_none() && self.viewers.len() < MAX_VIEWERS
    }

    fn current_viewer(&self) -> Option<&Viewer> {
        self.viewers.get(self.active_viewer)
    }

    fn current_viewer_mut(&mut self) -> Option<&mut Viewer> {
        self.viewers.get_mut(self.active_viewer)
    }

    fn select_viewer(&mut self, index: usize) {
        if index >= self.viewers.len() || index == self.active_viewer {
            return;
        }
        // 切换活动图块前释放上一个图块的按键，防止卡键。
        if let Some(prev) = self.viewers.get_mut(self.active_viewer) {
            prev.input(VideoInput::FocusLost);
        }
        self.active_viewer = index;
    }

    fn record_recent(&mut self, entry: &str) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent.retain(|x| x != trimmed);
        self.recent.insert(0, trimmed.to_owned());
        self.recent.truncate(CONNECT_RECENT.len());
        save_recent(&self.data_dir, &self.recent);
    }

    fn connect(&mut self, reverify: bool) {
        if !self.can_add_viewer() {
            return;
        }
        let Some(identity) = self.identity() else {
            return;
        };
        let raw = self.addr.trim().to_owned();
        // 支持直接粘贴 64 位设备指纹发起跨网 P2P / 中继 / Git 通道连接。
        if let Ok(fp) = Fingerprint::parse(&raw) {
            self.connect_by_fingerprint(fp);
            return;
        }
        let code_hex: String = raw
            .chars()
            .filter(|c| !matches!(c, '-' | ' ' | '·'))
            .collect();
        if code_hex.len() >= 8 && code_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let lower = code_hex.to_ascii_lowercase();
            let mut matches: Vec<DeviceRecord> = self
                .my_devices()
                .into_iter()
                .filter(|d| d.fingerprint.to_ascii_lowercase().starts_with(&lower))
                .collect();
            if matches.len() == 1 {
                self.connect_device_record(matches.remove(0));
                return;
            }
        }
        let Some(addr) = normalize_addr(&raw, DEFAULT_PORT) else {
            self.message = Some("请输入对方 IP、设备短码或 64 位设备指纹，例如 192.168.1.20".to_owned());
            return;
        };
        let expected = if reverify {
            None
        } else {
            self.known.get(&addr)
        };
        self.mismatch = None;
        self.record_recent(&raw);
        match connect_in_background(
            vec![addr.clone()],
            identity,
            expected,
            self.waker.clone(),
            addr,
        ) {
            Ok(c) => {
                self.connecting = Some(c);
                self.adding_peer = false;
                self.message = None;
            }
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    fn connect_by_fingerprint(&mut self, fp: Fingerprint) {
        if !self.can_add_viewer() {
            return;
        }
        if let Some(existing) = self
            .viewers
            .iter()
            .position(|v| v.link().peer_fingerprint() == fp)
        {
            self.select_viewer(existing);
            self.adding_peer = false;
            return;
        }
        if let Some(dev) = self
            .my_devices()
            .into_iter()
            .find(|d| Fingerprint::parse(&d.fingerprint).ok() == Some(fp))
        {
            self.connect_device_record(dev);
            return;
        }
        let Some(identity) = self.identity() else {
            return;
        };
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let relay = prefs.relay_addr().map(|addr| RelayTarget {
            addr,
            service: RelayService::Desktop,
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
                    personal.connect_via_git("desktop", target, &id, waker, relay_cb)
                },
            ) as GitConnector
        });
        if relay.is_none() && git_connector.is_none() {
            self.message = Some("按指纹连接需要登录 Git 账号或配置中继服务器".to_owned());
            return;
        }
        self.record_recent(&rf_personal::fingerprint_hex(fp));
        match connect_smart(
            Vec::new(),
            relay,
            git_connector,
            identity,
            Some(fp),
            self.waker.clone(),
            String::new(),
        ) {
            Ok(c) => {
                self.connecting = Some(c);
                self.adding_peer = false;
                self.message = None;
            }
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    fn connect_device_record(&mut self, device: DeviceRecord) {
        if !self.can_add_viewer() {
            return;
        }
        let (Some(identity), Ok(fp)) = (self.identity(), Fingerprint::parse(&device.fingerprint))
        else {
            return;
        };
        if let Some(existing) = self
            .viewers
            .iter()
            .position(|v| v.link().peer_fingerprint() == fp)
        {
            self.select_viewer(existing);
            self.adding_peer = false;
            return;
        }
        let port = device
            .services
            .get("desktop")
            .copied()
            .unwrap_or(DEFAULT_PORT);
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let targets = rf_personal::sort_peer_addrs(&device.addrs)
            .into_iter()
            .filter_map(|a| format_host_port(&a, port))
            .collect();
        let relay = device
            .relay
            .as_deref()
            .and_then(|r| normalize_addr(r, rf_link::DEFAULT_RELAY_PORT))
            .or_else(|| prefs.relay_addr())
            .map(|addr| RelayTarget {
                addr,
                service: RelayService::Desktop,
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
                    personal.connect_via_git("desktop", target, &id, waker, relay_cb)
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
                self.adding_peer = false;
                self.message = None;
            }
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    /// 关闭指定下标的会话。
    fn close_viewer_at(&mut self, index: usize) {
        if index >= self.viewers.len() {
            return;
        }
        let mut v = self.viewers.remove(index);
        v.disconnect();
        if self.active_viewer > index {
            self.active_viewer -= 1;
        }
        if self.active_viewer >= self.viewers.len() && !self.viewers.is_empty() {
            self.active_viewer = self.viewers.len() - 1;
        }
        if self.viewers.len() <= 1 {
            self.grid_mode = false;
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

    /// 发起一次自动恢复/重连（优先同账号/共享仓库按指纹智能寻路，其次回退到上次直连地址）。
    fn dial_reconnect_target(&mut self, fp: Option<Fingerprint>, addr: Option<String>) {
        if !self.can_add_viewer() {
            return;
        }
        if let Some(target_fp) = fp {
            let known_in_personal = self
                .personal
                .as_ref()
                .is_some_and(|p| p.same_account(target_fp).is_some() || p.shared_peer(target_fp).is_some());
            if known_in_personal || addr.as_deref().is_none_or(str::is_empty) {
                self.connect_by_fingerprint(target_fp);
                return;
            }
        }
        if let Some(raw) = addr.filter(|a| !a.is_empty())
            && let Some(identity) = self.identity()
            && let Some(norm) = normalize_addr(&raw, DEFAULT_PORT)
        {
            match connect_in_background(
                vec![norm.clone()],
                identity,
                fp,
                self.waker.clone(),
                norm,
            ) {
                Ok(c) => {
                    self.connecting = Some(c);
                    self.adding_peer = false;
                    self.message = None;
                }
                Err(e) => self.message = Some(e.to_string()),
            }
        }
    }

    fn save_update_restore_state(&self) {
        let mut lines = Vec::new();
        if self.grid_mode {
            lines.push("grid=1".to_owned());
        }
        let mut seen = std::collections::HashSet::new();
        for v in &self.viewers {
            let fp_hex = rf_personal::fingerprint_hex(v.link().peer_fingerprint());
            if !seen.insert(fp_hex.clone()) {
                continue;
            }
            let remote = v.link().remote_addr();
            let addr = if v.link().path_kind() == PathKind::Direct
                && !remote.ip().is_unspecified()
                && remote.port() != 0
            {
                format_host_port(&remote.ip().to_string(), remote.port()).unwrap_or_default()
            } else {
                String::new()
            };
            lines.push(format!("peer={fp_hex}|{addr}"));
        }
        if let Some(r) = &self.reconnect {
            let fp_hex = r
                .fp
                .map(rf_personal::fingerprint_hex)
                .unwrap_or_default();
            let addr = r.addr.clone().unwrap_or_default();
            if (!fp_hex.is_empty() && seen.insert(fp_hex.clone())) || !addr.is_empty() {
                lines.push(format!("peer={fp_hex}|{addr}"));
            }
        }
        if lines.iter().any(|l| l.starts_with("peer=")) {
            rf_session::restore::save_lines(&self.data_dir, "desktop", &lines);
        }
    }

    fn load_update_restore_state(&mut self) {
        let Some(lines) = rf_session::restore::take_lines(&self.data_dir, "desktop") else {
            return;
        };
        for line in lines {
            if line == "grid=1" {
                self.restore_grid = true;
            } else if let Some(rest) = line.strip_prefix("peer=") {
                let (fp_s, addr_s) = rest.split_once('|').unwrap_or((rest, ""));
                let fp = (!fp_s.is_empty())
                    .then(|| Fingerprint::parse(fp_s).ok())
                    .flatten();
                let addr = (!addr_s.is_empty()).then(|| addr_s.to_owned());
                if fp.is_some() || addr.is_some() {
                    self.pending_restore.push_back((fp, addr));
                }
            }
        }
    }

    /// 断开当前活动会话（若正在发起连接则取消）。
    fn disconnect(&mut self) {
        self.reconnect = None;
        self.pending_restore.clear();
        if self.connecting.take().is_some() {
            return;
        }
        let active = self.active_viewer;
        self.close_viewer_at(active);
    }

    /// 断开全部远端会话。
    fn disconnect_all(&mut self) {
        self.reconnect = None;
        self.pending_restore.clear();
        self.connecting = None;
        self.adding_peer = false;
        self.grid_mode = false;
        for mut v in self.viewers.drain(..) {
            v.disconnect();
        }
        self.active_viewer = 0;
    }

    fn is_armed(&self, action: ActionId) -> bool {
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

    fn viewer_tick(&mut self) {
        if let Some(pending) = &self.connecting {
            match pending.rx.try_recv() {
                Ok(Ok(link)) => {
                    self.session_addr = Some(pending.addr.clone()).filter(|a| !a.is_empty());
                    self.connecting = None;
                    let reconnected = self.reconnect.take();
                    let was_reconnect = reconnected.is_some();
                    let peer_fp = link.peer_fingerprint();
                    let peer_ip = link.remote_addr().ip().to_string();
                    let peer_name = self.peer_name(peer_fp, peer_ip);
                    let prefs = Prefs::load(&prefs_path(&self.data_dir));
                    if let Some(prev) = self.current_viewer_mut() {
                        prev.input(VideoInput::FocusLost);
                    }
                    let mut viewer = Viewer::with_keymap(
                        Arc::new(link),
                        self.decoder.clone(),
                        prefs.keymap,
                        downloads_dir(&self.data_dir),
                    );
                    viewer.read_only = prefs.default_view_only;
                    viewer.reconnect_attempt = reconnected.map(|r| r.attempt);
                    self.viewers.push(viewer);
                    self.active_viewer = self.viewers.len() - 1;
                    if self.viewers.len() > 1 {
                        self.grid_mode = true;
                    } else if self.restore_grid && self.pending_restore.is_empty() {
                        self.restore_grid = false;
                    }
                    if was_reconnect {
                        self.bus.toast(format!("已自动恢复远程桌面「{peer_name}」"));
                    }
                }
                Ok(Err(LinkError::FingerprintMismatch)) if pending.addr.is_empty() => {
                    self.connecting = None;
                    self.reconnect = None;
                    self.message = Some("该地址上现在是另一台设备，请稍后再试".to_owned());
                }
                Ok(Err(LinkError::FingerprintMismatch)) => {
                    self.mismatch = Some(pending.addr.clone());
                    self.connecting = None;
                    self.reconnect = None;
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    if let Some(r) = &mut self.reconnect {
                        if r.attempt < RECONNECT_MAX_ATTEMPTS {
                            r.next_at = Instant::now() + Self::reconnect_delay(r.attempt);
                            self.message = None;
                        } else {
                            self.reconnect = None;
                            self.message = Some(format!("自动重连失败：{e}"));
                        }
                    } else {
                        self.message = Some(e.to_string());
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        if self.viewers.is_empty() {
            return;
        }
        let p = platform();
        let mut closed_indices = Vec::new();
        for (idx, v) in self.viewers.iter_mut().enumerate() {
            let tick_started = Instant::now();
            let mut processed = 0usize;
            while let Some(event) = v.link().try_recv() {
                v.on_link(event, &p);
                processed += 1;
                if processed >= 4 && tick_started.elapsed() >= Duration::from_millis(40) {
                    if let Some(w) = &self.waker {
                        w();
                    }
                    break;
                }
            }
            v.tick(&p);
            if v.active
                && idx == self.active_viewer
                && let Some(addr) = self.session_addr.take()
                && let Err(e) = self.known.remember(&addr, v.link().peer_fingerprint())
            {
                self.message = Some(format!("无法保存已知设备：{e}"));
            }
            if let Some(reason) = v.closed.clone() {
                closed_indices.push((idx, reason));
            }
        }
        for (idx, reason) in closed_indices.into_iter().rev() {
            let v = self.viewers.remove(idx);
            let fp = v.link().peer_fingerprint();
            let remote = v.link().remote_addr();
            let direct_addr = if v.link().path_kind() == PathKind::Direct
                && !remote.ip().is_unspecified()
                && remote.port() != 0
            {
                format_host_port(&remote.ip().to_string(), remote.port())
            } else {
                None
            };
            let label = self.peer_name(fp, remote.ip().to_string());
            let can_retry = rf_session::restore::should_auto_reconnect(&reason);
            let retry_attempt = if v.ever_active && can_retry {
                Some(0)
            } else if can_retry {
                v.reconnect_attempt.filter(|&a| a < RECONNECT_MAX_ATTEMPTS)
            } else {
                None
            };
            if let Some(attempt) = retry_attempt {
                if self.reconnect.is_none() {
                    self.reconnect = Some(ReconnectTarget {
                        fp: Some(fp),
                        addr: direct_addr,
                        label: label.clone(),
                        attempt,
                        next_at: Instant::now() + Self::reconnect_delay(attempt),
                    });
                    self.message = None;
                    if v.ever_active {
                        self.bus.toast(format!(
                            "「{label}」连接中断（可能正在更新重启），2 秒后自动重连…"
                        ));
                    }
                } else if !self
                    .pending_restore
                    .iter()
                    .any(|(existing, _)| *existing == Some(fp))
                {
                    self.pending_restore.push_back((Some(fp), direct_addr));
                }
            } else {
                self.message = Some(reason);
            }
            if self.active_viewer > idx {
                self.active_viewer -= 1;
            }
        }
        if self.active_viewer >= self.viewers.len() && !self.viewers.is_empty() {
            self.active_viewer = self.viewers.len() - 1;
        }
        if self.viewers.len() <= 1 {
            self.grid_mode = false;
        }
    }

    fn peer_name(&self, fp: Fingerprint, ip: String) -> String {
        self.personal
            .as_ref()
            .and_then(|p| p.same_account(fp).or_else(|| p.shared_peer(fp)))
            .map_or(ip, |d| d.name)
    }

    fn incoming(&self, mut view: View) -> View {
        #[cfg(target_os = "android")]
        {
            let backend = platform();
            let screen_ok = backend.permission(rf_platform::Permission::ScreenCapture)
                == rf_platform::PermissionState::Granted;
            let a11y_ok = backend.permission(rf_platform::Permission::Accessibility)
                == rf_platform::PermissionState::Granted;
            if !screen_ok || !a11y_ok {
                let s_lbl = if screen_ok { "已开启" } else { "未授权" };
                let a_lbl = if a11y_ok { "已开启" } else { "未开启" };
                let mut acts = Vec::new();
                if !screen_ok {
                    acts.push(("授权屏幕共享".to_owned(), ANDROID_AUTH_SCREEN, true));
                }
                if !a11y_ok {
                    acts.push(("开启无障碍触控".to_owned(), ANDROID_AUTH_A11Y, screen_ok));
                }
                view = view.notice(
                    Tone::Accent,
                    format!("本机被控权限：屏幕共享（{s_lbl}）· 远程触控（{a_lbl}）"),
                    "授权屏幕共享后，Mac / Windows 即可直接查看手机或 Quest 画面；开启无障碍服务后，电脑端可直接点击、滑动、滚轮与输入文字操控本机。",
                    None,
                    acts,
                );
            }
        }
        view = self.agent.read(|agent| {
            if let Some(conn) = &agent.conn {
                if conn.prompt.is_some() {
                    let known = if self.allowed.contains(conn.peer_fingerprint()) {
                        "之前允许过这台设备。"
                    } else {
                        "这是一台新设备。"
                    };
                    view = view.notice(
                        Tone::Accent,
                        format!("{} 想查看这台电脑的屏幕", conn.remote()),
                        format!("{known}请确认对方屏幕上显示的是同一个验证码。"),
                        Some(conn.code()),
                        vec![
                            ("允许".to_owned(), ALLOW, true),
                            ("拒绝".to_owned(), DENY, false),
                        ],
                    );
                } else if conn.active {
                    let who = conn
                        .trusted
                        .clone()
                        .map_or_else(|| conn.remote(), |n| format!("你的设备「{n}」"));
                    let what = if conn.granted.contains(Capability::Input) {
                        "正在查看并控制这台电脑"
                    } else {
                        "正在查看这台电脑的屏幕"
                    };
                    view = view.notice(
                        Tone::Positive,
                        format!("{who} {what}"),
                        "",
                        None,
                        vec![(
                            if self.is_armed(DROP_PEER) {
                                "确认断开对方?"
                            } else {
                                "断开"
                            }
                            .to_owned(),
                            DROP_PEER,
                            false,
                        )],
                    );
                }
            }
            if self.confirm_stop_share {
                let active_warn = if agent.conn.is_some() {
                    "当前正有设备连接，暂停将立即中断对方画面！"
                } else {
                    "暂停后其他设备将无法查看本机屏幕，可在上方卡片或设置中重新开启。"
                };
                view = view.notice(
                    Tone::Warning,
                    "确认暂停本机桌面共享？",
                    active_warn,
                    None,
                    vec![
                        ("保持开启".to_owned(), CANCEL_STOP_SHARE, true),
                        ("确认暂停".to_owned(), CONFIRM_STOP_SHARE, false),
                    ],
                );
            }
            if let Some(m) = &agent.message {
                view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
            }
            if let Some(rx) = agent.conn.as_ref().and_then(|c| c.files.as_ref()) {
                for (name, got, total) in rx.progress() {
                    let pct = (got * 100).checked_div(total).unwrap_or(100);
                    view = view.summary(
                        Badge::new("接收中", Tone::Accent),
                        format!("{name} · {pct}%"),
                    );
                }
            }
            view
        });
        if let Some(last) = self.received.last() {
            let name = last
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let more = if self.received.len() > 1 {
                format!("等 {} 个文件", self.received.len())
            } else {
                String::new()
            };
            view = view.summary(
                Badge::new("已收到", Tone::Positive),
                format!("{name}{more} · 保存在 下载/RustFlows"),
            );
        }
        view
    }

    /// 发送文件的进度与结果（最近 3 个；空闲时不额外占位，最大化远程画面可视面积）。
    fn transfers(&self, mut view: View) -> View {
        let Some(v) = self.current_viewer() else {
            return view;
        };
        let items: Vec<_> = v.outbox.items.iter().rev().take(3).collect();
        for o in items.into_iter().rev() {
            let (badge, text) = match (&o.result, o.error().as_ref()) {
                (Some(Ok(saved)), _) => (
                    Badge::new("已发送", Tone::Positive),
                    format!("{} → {saved}", o.name),
                ),
                (Some(Err(e)), _) | (None, Some(e)) => (
                    Badge::new("发送失败", Tone::Negative),
                    format!("{}：{e}", o.name),
                ),
                (None, None) => {
                    let pct = (o.sent() * 100).checked_div(o.size).unwrap_or(100);
                    (
                        Badge::new("发送中", Tone::Accent),
                        format!("{} · {pct}%", o.name),
                    )
                }
            };
            view = view.summary(badge, text);
        }
        view
    }

    fn viewer_meta(&self, v: &Viewer) -> (String, &'static str, &'static str) {
        let name = self.peer_name(
            v.link().peer_fingerprint(),
            v.link().remote_addr().ip().to_string(),
        );
        let codec = if v.h264_frames > 0 {
            "H.264"
        } else if v.rft2_frames > 0 {
            v.quality.label()
        } else {
            "无损"
        };
        let path = v.link().path_kind().label();
        (name, path, codec)
    }

    fn connect_panel(&self, mut view: View) -> View {
        let all_devices = self.my_devices();
        let personal_view = self.personal.as_ref().map(|p| p.view());
        let (devices, page, total_pages, filtered_total) = self.paged_devices();

        view = view
            .section("直连远程桌面")
            .field_button(
                ADDR,
                "",
                self.addr.clone(),
                "输入 IP（192.168.1.20）、设备短码或 64 位指纹",
                "连接",
                CONNECT,
            );
        if let Some(addr) = &self.mismatch {
            view = view.notice(
                Tone::Negative,
                format!("{addr} 上的设备和上次不是同一台"),
                "如果对方重装过系统或换了设备，可以重新验证；否则可能有人在冒充对方。",
                None,
                vec![("重新验证".to_owned(), REVERIFY, false)],
            );
        }

        if !self.recent.is_empty() && self.viewers.is_empty() {
            let rows: Vec<ListRow> = self
                .recent
                .iter()
                .take(CONNECT_RECENT.len())
                .enumerate()
                .map(|(i, target)| {
                    let is_fp = Fingerprint::parse(target).is_ok();
                    ListRow {
                        badge: Some(Badge::new(
                            if is_fp { "指纹" } else { "地址" },
                            if is_fp { Tone::Accent } else { Tone::Neutral },
                        )),
                        title: if is_fp && target.len() >= 16 {
                            format!("{}…{}", &target[..8], &target[target.len() - 8..])
                        } else {
                            target.clone()
                        },
                        detail: if is_fp {
                            "跨网 P2P / 中继 / Git 加密连接".to_owned()
                        } else {
                            "直连远程桌面".to_owned()
                        },
                        actions: vec![("重连".to_owned(), CONNECT_RECENT[i], true)],
                    }
                })
                .collect();
            view = view.section("最近连接").list_rows(rows);
        }

        let title = if all_devices.is_empty() {
            "可连接设备".to_owned()
        } else {
            format!("可连接设备（{} 台）", all_devices.len())
        };
        view = view.section(title);
        if all_devices.len() >= 5 || !self.device_search.is_empty() {
            view = view.field(
                DEVICE_SEARCH,
                "",
                self.device_search.clone(),
                "按名称、IP、系统或短码搜索远端桌面设备…",
                None,
            );
        }
        if all_devices.is_empty() {
            view = view.empty(
                "暂无其他可查看设备",
                if personal_view
                    .as_ref()
                    .is_some_and(|v| !v.accounts.is_empty())
                {
                    "在另一台电脑登录同一个 Git 账号（或添加共享仓库）后，设备会自动出现在这里并支持直连 / P2P 打洞 / Git 多平台热备兜底。"
                } else {
                    "本机登录 GitHub / Gitee / GitLab / Codeberg 或自建 Gitea 后即可免配对跨网互联；也可在上方直接输入 IP 或指纹连接。"
                },
                None,
            );
        } else if devices.is_empty() {
            view = view.empty(
                "没有匹配的远程桌面设备",
                format!("没有设备名称、IP 或短码匹配「{}」。", self.device_search.trim()),
                Some(("清除搜索".to_owned(), Some(CLEAR_DEVICE_SEARCH))),
            );
        } else {
            // 远程桌面页默认使用紧凑单行列表，避免与「设备」首页的卡片网格视觉重复。
            let compact = self.compact_devices.unwrap_or(true);
            if filtered_total >= 4 || total_pages > 1 || !self.device_search.is_empty() {
                let start = page * DEVICE_PAGE_SIZE + 1;
                let end = page * DEVICE_PAGE_SIZE + devices.len();
                let mut bar_actions = Vec::new();
                if !self.device_search.is_empty() {
                    bar_actions.push(ToolbarAction::new("清除搜索", CLEAR_DEVICE_SEARCH));
                }
                bar_actions.push(ToolbarAction::new(
                    if compact { "卡片视图" } else { "紧凑列表" },
                    TOGGLE_DEVICE_VIEW,
                ));
                if total_pages > 1 {
                    if page > 0 {
                        bar_actions.push(ToolbarAction::new("上一页", DEVICE_PAGE_PREV));
                    }
                    if page + 1 < total_pages {
                        bar_actions.push(ToolbarAction::new("下一页", DEVICE_PAGE_NEXT));
                    }
                }
                view = view.toolbar(
                    vec![Badge::new(
                        format!("显示 {start}-{end} / {filtered_total} 台"),
                        Tone::Neutral,
                    )],
                    bar_actions,
                );
            }

            if compact {
                let rows: Vec<ListRow> = devices
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let is_shared = self.personal.as_ref().is_some_and(|p| {
                            Fingerprint::parse(&d.fingerprint)
                                .ok()
                                .and_then(|fp| p.shared_peer(fp))
                                .is_some()
                        });
                        let replicas = personal_view
                            .as_ref()
                            .and_then(|v| v.device_replicas.get(&d.fingerprint).copied())
                            .unwrap_or(0);
                        let mut detail = if let Some(ip) = rf_personal::preferred_peer_addr(&d.addrs) {
                            format!("{} · {ip}", d.os)
                        } else {
                            format!("{} · P2P / Git 跨网", d.os)
                        };
                        if replicas >= 2 {
                            detail.push_str(&format!(" · {replicas} 备份"));
                        }
                        if is_shared {
                            detail.push_str(" · 共享");
                        }
                        let online = self.bus.device_online(&d.fingerprint);
                        let badge = if online == Some(true) {
                            Some(Badge::new("在线", Tone::Positive))
                        } else if online == Some(false) {
                            Some(Badge::new("离线", Tone::Neutral))
                        } else if is_shared {
                            Some(Badge::new("共享", Tone::Warning))
                        } else if d.relay.is_some() {
                            Some(Badge::new("中继", Tone::Positive))
                        } else {
                            Some(Badge::new("跨网", Tone::Accent))
                        };
                        ListRow {
                            title: d.name.clone(),
                            detail,
                            badge,
                            actions: vec![(
                                "连接桌面".to_owned(),
                                VIEW_DEVICE[i],
                                online != Some(false),
                            )],
                        }
                    })
                    .collect();
                view = view.list_rows(rows);
            } else {
                let tiles = devices
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        let is_shared = self.personal.as_ref().is_some_and(|p| {
                            Fingerprint::parse(&d.fingerprint)
                                .ok()
                                .and_then(|fp| p.shared_peer(fp))
                                .is_some()
                        });
                        let replicas = personal_view
                            .as_ref()
                            .and_then(|v| v.device_replicas.get(&d.fingerprint).copied())
                            .unwrap_or(0);
                        let mut detail = if let Some(ip) = rf_personal::preferred_peer_addr(&d.addrs) {
                            format!("{} · {ip}", d.os)
                        } else {
                            format!("{} · P2P / Git 跨网", d.os)
                        };
                        if replicas >= 2 {
                            detail.push_str(&format!(" · {replicas} 备份"));
                        }
                        Tile {
                            kind: DeviceKind::guess(&d.os),
                            title: d.name.clone(),
                            detail,
                            online: self.bus.device_online(&d.fingerprint),
                            badge: if is_shared {
                                Some(Badge::new("共享设备", Tone::Warning))
                            } else {
                                None
                            },
                            chips: Vec::new(),
                            action: Some(("连接桌面".to_owned(), VIEW_DEVICE[i])),
                            secondary_actions: Vec::new(),
                            highlight: false,
                        }
                    })
                    .collect();
                view = view.tiles(tiles);
            }

            if total_pages > 1 {
                let mut pager = Vec::new();
                if page > 0 {
                    pager.push(ToolbarAction::new("← 上一页", DEVICE_PAGE_PREV));
                }
                if page + 1 < total_pages {
                    pager.push(ToolbarAction::primary("下一页 →", DEVICE_PAGE_NEXT));
                }
                view = view.toolbar(
                    vec![Badge::new(
                        format!("第 {} / {} 页 · 共 {} 台", page + 1, total_pages, filtered_total),
                        Tone::Neutral,
                    )],
                    pager,
                );
            }
        }
        view
    }

    fn remote_files_panel(&self, mut view: View, v: &Viewer) -> View {
        let cur_path = v
            .remote_dir
            .as_ref()
            .map_or("正在读取远端目录…", |d| d.path.as_str());
        let mut bar_actions = vec![
            ToolbarAction::new("主目录", FILES_HOME),
            ToolbarAction::new("刷新", FILES_REFRESH),
        ];
        if v.remote_dir.as_ref().is_some_and(|d| !d.parent.is_empty()) {
            bar_actions.insert(1, ToolbarAction::new("上级目录", FILES_UP));
        }
        bar_actions.push(ToolbarAction::new("收起文件", TOGGLE_FILES));
        view = view.section("远端文件管理（下载保存至 下载/RustFlows；展开此面板时拖入文件将直接上传到当前目录）");
        view = view.toolbar(vec![Badge::new(cur_path, Tone::Accent)], bar_actions);
        if v.can_send_files() && v.remote_dir.as_ref().is_some_and(|d| d.error.is_none() && d.path != "__DRIVES__") {
            view = view.field_button_secondary(
                FILES_MKDIR_FIELD,
                "",
                v.file_mkdir_draft.clone(),
                "输入新文件夹名称…",
                "新建文件夹",
                FILES_MKDIR,
            );
        }
        if let Some(from) = &v.file_rename_from {
            let short = Path::new(from)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| from.clone());
            view = view
                .field_button(
                    FILES_RENAME_FIELD,
                    format!("重命名「{short}」"),
                    v.file_rename_draft.clone(),
                    "输入新名称…",
                    "确认重命名",
                    FILES_RENAME_APPLY,
                )
                .button("取消", FILES_RENAME_CANCEL, false);
        }
        if let Some(dir) = &v.remote_dir {
            if let Some(err) = &dir.error {
                view = view.notice(Tone::Negative, "无法浏览远端目录", err.clone(), None, vec![]);
            } else if dir.entries.is_empty() {
                view = view.text("该目录为空。");
            } else {
                let can_write = v.can_send_files() && dir.path != "__DRIVES__";
                let rows: Vec<ListRow> = dir
                    .entries
                    .iter()
                    .take(FILE_ENTRY.len())
                    .enumerate()
                    .map(|(i, e)| {
                        let mut actions = vec![(
                            if e.is_dir { "进入" } else { "下载" }.to_owned(),
                            FILE_ENTRY[i],
                            !e.is_dir,
                        )];
                        if can_write {
                            actions.push(("重命名".to_owned(), FILE_RENAME[i], false));
                            actions.push((
                                if self.is_armed(FILE_DELETE[i]) {
                                    "确认删除?"
                                } else {
                                    "删除"
                                }
                                .to_owned(),
                                FILE_DELETE[i],
                                false,
                            ));
                        }
                        ListRow {
                            badge: Some(Badge::new(
                                if e.is_dir { "目录" } else { "文件" },
                                if e.is_dir { Tone::Accent } else { Tone::Neutral },
                            )),
                            title: e.name.clone(),
                            detail: if e.is_dir {
                                "文件夹".to_owned()
                            } else {
                                format_size(e.size)
                            },
                            actions,
                        }
                    })
                    .collect();
                view = view.list_rows(rows);
            }
        }
        for (name, got, total) in v.downloads.progress() {
            let pct = (got * 100).checked_div(total).unwrap_or(100);
            view = view.summary(
                Badge::new("下载中", Tone::Accent),
                format!("{name} · {pct}%"),
            );
        }
        if let Some(last) = v.downloaded.last() {
            let name = last
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            view = view.summary(
                Badge::new("已下载", Tone::Positive),
                format!("{name} → {}", last.display()),
            );
        }
        view
    }

    fn remote_settings_panel(&self, mut view: View, v: &Viewer) -> View {
        view = view.section("远程设备设置（仅限同一 Git 账号且对方已授权）");
        let Some(snap) = &v.remote_settings else {
            return view.toolbar(
                vec![Badge::new("正在读取远端设备设置…", Tone::Accent)],
                vec![
                    ToolbarAction::new("重试读取", RS_REFRESH),
                    ToolbarAction::new("收起", TOGGLE_REMOTE_SETTINGS),
                ],
            );
        };
        let header_badge = Badge::new(
            format!("{} · {} {}", snap.device_name, snap.os_label, snap.version),
            if snap.writable {
                Tone::Positive
            } else {
                Tone::Warning
            },
        );
        view = view.toolbar(
            vec![header_badge],
            vec![
                ToolbarAction::new("刷新", RS_REFRESH),
                ToolbarAction::new("收起设置", TOGGLE_REMOTE_SETTINGS),
            ],
        );
        if !snap.writable {
            return view.notice(
                Tone::Warning,
                "当前无法修改该远端设备设置",
                snap.deny_reason.clone(),
                None,
                vec![("重新检测".to_owned(), RS_REFRESH, false)],
            );
        }
        view = view
            .toggle(
                "远端：连接时同步剪贴板",
                "修改后对后续新连接生效",
                snap.clipboard,
                RS_TOGGLE_CLIPBOARD,
            )
            .toggle(
                "远端：允许接收文件与远端文件浏览",
                "关闭后不再授予文件收发权限",
                snap.receive_files,
                RS_TOGGLE_FILES,
            )
            .toggle(
                "远端：Mac 与 Windows/Linux 互换 ⌘ 和 Ctrl",
                "跨系统快捷键自动映射",
                snap.swap_shortcut_keys,
                RS_TOGGLE_SWAP,
            )
            .toggle(
                "远端：远程桌面新连接默认开启只读保护",
                "防止误点远端窗口，需手动点击解锁后才转发键鼠",
                snap.default_view_only,
                RS_TOGGLE_VIEW_ONLY,
            )
            .toggle(
                "远端：被远程控制时默认开启黑屏防窥",
                "远程连入时自动将远端物理屏幕变黑并屏蔽旁人本机键鼠误触，远端画面仍清晰可控",
                snap.privacy_screen_on_remote,
                RS_TOGGLE_PRIVACY_DEFAULT,
            )
            .toggle(
                "远端：解除远程控制后自动熄灭屏幕",
                "断开远程连接后自动关闭远端物理显示器，防止离开后桌面暴露",
                snap.sleep_display_on_disconnect,
                RS_TOGGLE_SLEEP_ON_END,
            )
            .toggle(
                "远端：允许同账号远程命令行（PTY）",
                "允许本人设备免 SSH 打开 PowerShell/Shell 或通过 rustflows ctl exec 执行命令",
                snap.allow_remote_shell,
                RS_TOGGLE_REMOTE_SHELL,
            );
        if let Some(auto_acc) = snap.auto_accept {
            view = view.toggle(
                "远端：同账号本人设备免确认直连",
                "关闭后同账号设备连接时也需要在对方屏幕点击允许",
                auto_acc,
                RS_TOGGLE_AUTO_ACCEPT,
            );
        }
        if snap.autostart_supported {
            view = view.toggle(
                "远端：开机自动启动 RustFlows",
                "确保远端重启后依然可以随时恢复连接",
                snap.autostart_enabled,
                RS_TOGGLE_AUTOSTART,
            );
            if snap.autostart_enabled {
                view = view.toggle(
                    "远端：开机仅静默启动后台被控端",
                    "以 rustflows agent 模式无界面后台常驻",
                    snap.autostart_agent,
                    RS_TOGGLE_AUTOSTART_AGENT,
                );
            }
        }
        let dwell_label = match snap.kvm_edge_dwell_ms {
            0 => "即时（0ms）",
            1..=160 => "推荐防误触（120ms）",
            _ => "强防误触（250ms）",
        };
        view = view
            .toolbar(
                vec![Badge::new(
                    format!("远端 KVM 越边防误触：{dwell_label}"),
                    Tone::Neutral,
                )],
                vec![ToolbarAction::new("切换防误触档位", RS_CYCLE_DWELL)],
            )
            .field_button_secondary(
                RS_RELAY_FIELD,
                "远端跨网中继服务器地址（留空则走 P2P / Git 兜底；访问口令仅在目标本机保存）",
                v.remote_settings_relay.clone(),
                "例如 relay.example.com:47800",
                "保存远端中继",
                RS_SAVE_RELAY,
            );
        view
    }

    fn home(&self) -> View {
        let mut view = View::new();
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.notice(Tone::Negative, "无法读取本机身份", e.clone(), None, vec![]);
        }
        view = self.incoming(view);
        if let Some(r) = &self.reconnect {
            let step = r.attempt.max(1);
            view = view.notice(
                Tone::Accent,
                format!("正在自动重连「{}」（第 {step}/{RECONNECT_MAX_ATTEMPTS} 次）", r.label),
                "对方可能正在自动更新重启或网络短暂波动，恢复在线后将自动接续画面，无需重新操作。",
                None,
                vec![
                    ("立即重连".to_owned(), RETRY_RECONNECT_NOW, true),
                    ("取消".to_owned(), CANCEL_RECONNECT, false),
                ],
            );
        } else if self.connecting.is_some() {
            view = view.notice(
                Tone::Accent,
                "正在建立加密连接…",
                "按优先级尝试：局域网/IPv6 直连 → STUN/UDP P2P 打洞 → 可选中继 → Git 密文通道。",
                None,
                vec![("取消".to_owned(), DISCONNECT, false)],
            );
        }
        if let Some(v) = self.current_viewer() {
            let (name, path, codec) = self.viewer_meta(v);
            if v.active {
                // 仅在多会话并发时显示标签切换栏；单会话保持极简单行顶栏，把超过 93% 空间留给远程画面。
                if self.viewers.len() > 1 {
                    let mut tab_items: Vec<TabItem> = self
                        .viewers
                        .iter()
                        .enumerate()
                        .map(|(i, peer)| {
                            let (pname, ppath, _) = self.viewer_meta(peer);
                            TabItem {
                                label: pname,
                                active: i == self.active_viewer && !self.grid_mode,
                                action: SELECT_VIEWER[i],
                                badge: Some(Badge::new(
                                    ppath,
                                    if peer.link().path_kind() == PathKind::Git {
                                        Tone::Warning
                                    } else {
                                        Tone::Positive
                                    },
                                )),
                                close: Some(CLOSE_VIEWER[i]),
                            }
                        })
                        .collect();
                    tab_items.push(TabItem {
                        label: "2×2 宫格".to_owned(),
                        active: self.grid_mode,
                        action: TOGGLE_GRID,
                        badge: Some(Badge::new(format!("{}", self.viewers.len()), Tone::Accent)),
                        close: None,
                    });
                    if self.can_add_viewer() {
                        tab_items.push(TabItem {
                            label: if self.adding_peer { "收起" } else { "+" }.to_owned(),
                            active: self.adding_peer,
                            action: TOGGLE_ADD,
                            badge: None,
                            close: None,
                        });
                    }
                    view = view.tabs(tab_items);
                }

                // 极简单行远程桌面控制条：设备名 + 实时帧率/延迟 + 核心 5 键，其余低频工具收纳进「更多」抽屉。
                let (w_px, h_px) = {
                    let b = v.surface.lock();
                    (b.width, b.height)
                };
                let path_tone = match v.link().path_kind() {
                    PathKind::Git => Tone::Warning,
                    PathKind::Direct | PathKind::P2p | PathKind::Relay => Tone::Positive,
                };
                let mut badges = Vec::new();
                if self.viewers.len() == 1 {
                    badges.push(Badge::new(format!("{name} · {path}"), path_tone));
                } else {
                    badges.push(Badge::new(format!("{path} · {codec}"), path_tone));
                }
                let mut stat_parts = Vec::new();
                if self.viewers.len() == 1 {
                    stat_parts.push(codec.to_owned());
                }
                if w_px > 0 && h_px > 0 {
                    stat_parts.push(format!("{w_px}×{h_px}"));
                }
                if v.fps > 0 {
                    stat_parts.push(format!("{} FPS", v.fps));
                }
                if let Some(rtt) = v.rtt_ms {
                    stat_parts.push(format!("{rtt}ms"));
                }
                if !stat_parts.is_empty() {
                    badges.push(Badge::new(stat_parts.join(" · "), Tone::Neutral));
                }
                if v.read_only || !v.granted.contains(Capability::Input) {
                    badges.push(Badge::new("只读", Tone::Warning));
                }
                if v.peer_privacy_active {
                    badges.push(Badge::new("黑屏防窥中", Tone::Accent));
                }
                if v.peer_sleep_on_disconnect {
                    badges.push(Badge::new("断开熄屏", Tone::Neutral));
                }

                let mut actions = Vec::new();
                if v.displays.len() > 1 {
                    for (i, s) in v.displays.iter().enumerate().take(DISPLAY.len()) {
                        let label = if s.primary {
                            format!("屏{}*", i + 1)
                        } else {
                            format!("屏{}", i + 1)
                        };
                        actions.push(
                            ToolbarAction::new(label, DISPLAY[i])
                                .with_active(v.display == Some(s.id)),
                        );
                    }
                }
                actions.push(ToolbarAction::new(
                    format!("画质:{}", v.quality.label()),
                    CYCLE_QUALITY,
                ));
                if v.granted.contains(Capability::Input) {
                    actions.push(
                        ToolbarAction::new(
                            if v.peer_privacy_active {
                                "解除黑屏"
                            } else {
                                "黑屏防窥"
                            },
                            TOGGLE_PRIVACY_SCREEN,
                        )
                        .with_active(v.peer_privacy_active),
                    );
                }
                if v.granted.contains(Capability::Audio) {
                    let on = v.audio.is_enabled();
                    actions.push(
                        ToolbarAction::new(if on { "声音开" } else { "声音" }, TOGGLE_AUDIO)
                            .with_active(on),
                    );
                }
                if v.can_browse_files() {
                    actions.push(
                        ToolbarAction::new("文件", TOGGLE_FILES).with_active(v.files_open),
                    );
                }
                actions.push(
                    ToolbarAction::new(if self.more_open { "收起" } else { "更多" }, TOGGLE_MORE)
                        .with_active(self.more_open),
                );
                actions.push(ToolbarAction::primary("全屏", TOGGLE_FULLSCREEN));
                actions.push(ToolbarAction::danger(
                    if self.is_armed(DISCONNECT) {
                        "确认断开?"
                    } else {
                        "断开"
                    },
                    DISCONNECT,
                ));
                view = view.toolbar(badges, actions);

                // 手机、平板与 Meta Quest 3 / PICO / Android XR 头显：提供免物理键盘的触控/手柄快捷栏。
                let form = rf_platform::device_profile().form;
                let mobile_or_xr = matches!(
                    form,
                    FormFactor::Phone | FormFactor::Tablet | FormFactor::Headset
                );
                if mobile_or_xr && v.granted.contains(Capability::Input) && !v.read_only {
                    let bar_label = if form == FormFactor::Headset {
                        "XR 手势 · 长按/双指右键 · 双指滚轮"
                    } else {
                        "触控快捷 · 长按右键 · 双指滚动"
                    };
                    view = view.toolbar(
                        vec![Badge::new(bar_label, Tone::Neutral)],
                        vec![
                            ToolbarAction::new("右键", SEND_RIGHT_CLICK),
                            ToolbarAction::new("Esc", SEND_ESC),
                            ToolbarAction::new("Win / ⌘", SEND_SUPER),
                            ToolbarAction::new("复制", SEND_COPY),
                            ToolbarAction::new("粘贴", SEND_PASTE),
                            ToolbarAction::new(
                                if self.mobile_kbd_open { "收起键盘" } else { "输入文字" },
                                SHOW_SOFT_KBD,
                            )
                            .with_active(self.mobile_kbd_open),
                        ],
                    );
                    if self.mobile_kbd_open {
                        view = view
                            .field_button(
                                MOBILE_TEXT_FIELD,
                                "",
                                self.mobile_text.clone(),
                                "用系统软键盘输入英文、符号或中文，按回车或点发送即可输入到远端电脑",
                                "发送文字",
                                SEND_MOBILE_TEXT,
                            )
                            .toolbar(
                                vec![Badge::new("常用键", Tone::Accent)],
                                vec![
                                    ToolbarAction::new("回车", SEND_ENTER),
                                    ToolbarAction::new("退格", SEND_BACKSPACE),
                                    ToolbarAction::new("Tab", SEND_TAB),
                                    ToolbarAction::new("切换窗口", SEND_SWITCH_APP),
                                ],
                            );
                    }
                }

                if self.more_open {
                    let mut extra = vec![
                        ToolbarAction::new(if v.fit { "适应窗口" } else { "原始 1:1" }, TOGGLE_FIT)
                            .with_active(!v.fit),
                    ];
                    if v.granted.contains(Capability::Input) {
                        extra.push(
                            ToolbarAction::new(
                                if v.peer_sleep_on_disconnect {
                                    "断开熄屏:开"
                                } else {
                                    "断开熄屏:关"
                                },
                                TOGGLE_SLEEP_ON_DISCONNECT,
                            )
                            .with_active(v.peer_sleep_on_disconnect),
                        );
                        extra.push(
                            ToolbarAction::new(
                                if v.read_only { "解锁操作" } else { "锁定只读" },
                                TOGGLE_READONLY,
                            )
                            .with_active(v.read_only),
                        );
                        extra.push(if self.is_armed(SEND_CAD) {
                            ToolbarAction::danger("确认 Ctrl+Alt+Del?", SEND_CAD)
                        } else {
                            ToolbarAction::new("Ctrl+Alt+Del", SEND_CAD)
                        });
                        extra.push(if self.is_armed(SEND_LOCK) {
                            ToolbarAction::danger("确认锁屏?", SEND_LOCK)
                        } else {
                            ToolbarAction::new("锁屏", SEND_LOCK)
                        });
                        extra.push(if self.is_armed(SEND_SLEEP) {
                            ToolbarAction::danger("确认休眠?", SEND_SLEEP)
                        } else {
                            ToolbarAction::new("休眠", SEND_SLEEP)
                        });
                        extra.push(if self.is_armed(SEND_REBOOT) {
                            ToolbarAction::danger("确认重启?", SEND_REBOOT)
                        } else {
                            ToolbarAction::new("重启", SEND_REBOOT)
                        });
                        extra.push(if self.is_armed(SEND_SHUTDOWN) {
                            ToolbarAction::danger("确认关机?", SEND_SHUTDOWN)
                        } else {
                            ToolbarAction::new("关机", SEND_SHUTDOWN)
                        });
                        let vol_label = match v.peer_volume {
                            Some(vol) if vol.muted => format!("静音({}%)", vol.percent),
                            Some(vol) => format!("音量 {}%", vol.percent),
                            None => "静音".to_owned(),
                        };
                        extra.push(ToolbarAction::new("音量-", VOL_DOWN));
                        extra.push(ToolbarAction::new(vol_label, VOL_MUTE));
                        extra.push(ToolbarAction::new("音量+", VOL_UP));
                    }
                    extra.push(ToolbarAction::new("截图", SCREENSHOT));
                    extra.push(
                        ToolbarAction::new("远程设置", TOGGLE_REMOTE_SETTINGS)
                            .with_active(v.settings_open),
                    );
                    if self.can_add_viewer() {
                        extra.push(
                            ToolbarAction::new("+ 添加设备", TOGGLE_ADD)
                                .with_active(self.adding_peer),
                        );
                    }
                    if self.viewers.len() > 1 {
                        extra.push(ToolbarAction::danger(
                            if self.is_armed(DISCONNECT_ALL) {
                                "确认全部断开?"
                            } else {
                                "全部断开"
                            },
                            DISCONNECT_ALL,
                        ));
                    }
                    view = view.toolbar(vec![Badge::new("更多工具", Tone::Accent)], extra);
                }

                if self.adding_peer {
                    view = self.connect_panel(view);
                }
                if v.files_open {
                    view = self.remote_files_panel(view, v);
                }
                if v.settings_open {
                    view = self.remote_settings_panel(view, v);
                }
                if let Some(err) = &v.capture_error
                    && w_px == 0
                {
                    view = view.notice(Tone::Warning, "暂未收到远端画面", err.clone(), None, vec![]);
                }
                if self.grid_mode && self.viewers.len() > 1 {
                    let tiles = self
                        .viewers
                        .iter()
                        .enumerate()
                        .map(|(i, peer)| {
                            let (pname, ppath, pcodec) = self.viewer_meta(peer);
                            let active = i == self.active_viewer;
                            let sub = if active {
                                format!("活动中 · {ppath} · {pcodec}")
                            } else {
                                format!("只读预览（点击切换）· {ppath}")
                            };
                            let interactive = active
                                && !peer.read_only
                                && peer.granted.contains(Capability::Input);
                            VideoGridTile::new(
                                pname,
                                sub,
                                peer.surface.clone(),
                                active,
                                SELECT_VIEWER[i],
                            )
                            .with_interactive(interactive)
                        })
                        .collect();
                    view = view.video_grid(tiles);
                } else {
                    let interactive = !v.read_only && v.granted.contains(Capability::Input);
                    view = view.video_with_options(v.surface.clone(), v.fit, interactive);
                }
                view = self.transfers(view);
            } else if v.awaiting_consent {
                let own = self
                    .personal
                    .as_ref()
                    .and_then(|p| p.same_account(v.link().peer_fingerprint()))
                    .is_some();
                let (title, detail, code) = if own {
                    (format!("正在连接 {name}"), String::new(), None)
                } else {
                    (
                        format!("等待 {name} 同意"),
                        "对方屏幕上会显示同一个验证码，两边一致才说明连上的是对方的设备。"
                            .to_owned(),
                        Some(v.link().verification_code()),
                    )
                };
                view = view.notice(
                    Tone::Accent,
                    title,
                    detail,
                    code,
                    vec![("取消".to_owned(), DISCONNECT, false)],
                );
            } else {
                view = view.notice(
                    Tone::Accent,
                    "正在建立会话…",
                    "",
                    None,
                    vec![("取消".to_owned(), DISCONNECT, false)],
                );
            }
            return self.messages(view);
        }
        if self.connecting.is_some() {
            return self.messages(view);
        }
        view = self.connect_panel(view);
        self.messages(view)
    }

    fn messages(&self, mut view: View) -> View {
        if let Some(m) = &self.message {
            view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
        }
        view
    }
}

impl Plugin for DesktopPlugin {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn pages(&self) -> Vec<PageSpec> {
        vec![PageSpec {
            id: PAGE,
            title: "远程桌面".to_owned(),
            order: 10,
            icon: PageIcon::Desktop,
        }]
    }

    fn start(&mut self) -> std::io::Result<()> {
        let _ = self.identity();
        Ok(())
    }

    fn view(&mut self, _page: PageId) -> View {
        self.home()
    }

    fn act(&mut self, _page: PageId, action: ActionId) {
        let p = platform();
        match action {
            CONNECT => {
                self.reconnect = None;
                self.connect(false);
            }
            REVERIFY => {
                self.reconnect = None;
                self.connect(true);
            }
            DISCONNECT => {
                let waiting_only = self.connecting.is_some()
                    || self.current_viewer().is_some_and(|v| !v.active);
                if waiting_only
                    || self.arm_or_confirm(DISCONNECT, "防误触：再次点击「确认断开?」结束当前远程桌面")
                {
                    self.disconnect();
                }
            }
            DISCONNECT_ALL => {
                if self.arm_or_confirm(DISCONNECT_ALL, "防误触：再次点击「确认全部断开?」关闭全部会话") {
                    self.disconnect_all();
                }
            }
            TOGGLE_GRID => {
                if self.viewers.len() > 1 {
                    self.grid_mode = !self.grid_mode;
                }
            }
            TOGGLE_ADD => {
                if self.can_add_viewer() {
                    self.adding_peer = !self.adding_peer;
                }
            }
            TOGGLE_FIT => {
                if let Some(v) = self.current_viewer_mut() {
                    v.fit = !v.fit;
                }
            }
            CYCLE_QUALITY => {
                if let Some(v) = self.current_viewer_mut() {
                    let q = v.cycle_quality();
                    self.bus.toast(format!("已切换远程画质：{}", q.label()));
                }
            }
            TOGGLE_AUDIO => {
                if let Some(v) = self.current_viewer_mut() {
                    if !v.granted.contains(Capability::Audio) {
                        self.bus.toast("远端尚未升级至 v0.6.0 或未授予音频权限");
                    } else {
                        let next = !v.audio.is_enabled();
                        v.set_audio_enabled(next);
                        self.bus.toast(if next {
                            "已开启远端实时声音（支持 Windows 环回与 Linux PipeWire/PulseAudio）"
                        } else {
                            "已关闭远端声音"
                        });
                    }
                }
            }
            TOGGLE_MORE => {
                self.more_open = !self.more_open;
                if self.more_open
                    && let Some(v) = self.current_viewer_mut()
                {
                    v.request_volume();
                }
            }
            TOGGLE_PRIVACY_SCREEN => {
                if let Some(v) = self.current_viewer_mut() {
                    if !v.granted.contains(Capability::Input) {
                        self.bus.toast("当前为只读观看会话，无法切换远端隐私黑屏");
                    } else {
                        let next = !v.peer_privacy_active;
                        v.set_peer_privacy(next);
                        self.bus.toast(if next {
                            "已开启远端隐私黑屏防窥（物理屏幕变黑并屏蔽旁人键鼠）"
                        } else {
                            "已解除远端隐私黑屏"
                        });
                    }
                }
            }
            TOGGLE_SLEEP_ON_DISCONNECT => {
                if let Some(v) = self.current_viewer_mut() {
                    if !v.granted.contains(Capability::Input) {
                        self.bus.toast("当前为只读观看会话，无法设置断开自动熄屏");
                    } else {
                        let next = !v.peer_sleep_on_disconnect;
                        v.set_peer_sleep_on_disconnect(next);
                        self.bus.toast(if next {
                            "已开启：解除远程控制后自动熄灭远端屏幕"
                        } else {
                            "已关闭：解除远程控制后保持远端屏幕亮起"
                        });
                    }
                }
            }
            TOGGLE_READONLY => {
                if let Some(v) = self.current_viewer_mut() {
                    v.toggle_read_only();
                    let ro = v.read_only;
                    self.bus.toast(if ro {
                        "已切换为只读观看（防止误操作）"
                    } else {
                        "已恢复远程键鼠控制"
                    });
                }
            }
            SEND_CAD => {
                if self.arm_or_confirm(SEND_CAD, "防误触：再次点击确认向远端发送 Ctrl+Alt+Del")
                    && let Some(v) = self.current_viewer_mut()
                {
                    v.send_ctrl_alt_del();
                }
            }
            SEND_LOCK => {
                if self.arm_or_confirm(SEND_LOCK, "防误触：再次点击确认锁定远端屏幕")
                    && let Some(v) = self.current_viewer_mut()
                {
                    v.send_lock_screen();
                }
            }
            SEND_SLEEP => {
                if self.arm_or_confirm(SEND_SLEEP, "防误触：再次点击确认让远端进入休眠")
                    && let Some(v) = self.current_viewer_mut()
                {
                    let _ = v.send_system_action(SystemAction::Sleep);
                }
            }
            SEND_REBOOT => {
                if self.arm_or_confirm(SEND_REBOOT, "高危操作：再次点击确认立即重启远端电脑")
                    && let Some(v) = self.current_viewer_mut()
                {
                    let _ = v.send_system_action(SystemAction::Reboot);
                }
            }
            SEND_SHUTDOWN => {
                if self.arm_or_confirm(SEND_SHUTDOWN, "高危操作：再次点击确认立即关闭远端电脑")
                    && let Some(v) = self.current_viewer_mut()
                {
                    let _ = v.send_system_action(SystemAction::Shutdown);
                }
            }
            VOL_MUTE => {
                if let Some(v) = self.current_viewer_mut() {
                    let muted = v.peer_volume.is_none_or(|cur| !cur.muted);
                    v.set_remote_volume(None, Some(muted));
                }
            }
            VOL_DOWN => {
                if let Some(v) = self.current_viewer_mut() {
                    let cur = v.peer_volume.map_or(50, |vol| vol.percent);
                    v.set_remote_volume(Some(cur.saturating_sub(10)), Some(false));
                }
            }
            VOL_UP => {
                if let Some(v) = self.current_viewer_mut() {
                    let cur = v.peer_volume.map_or(50, |vol| vol.percent);
                    v.set_remote_volume(Some(cur.saturating_add(10).min(100)), Some(false));
                }
            }
            SEND_RIGHT_CLICK => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_right_click();
                }
            }
            SEND_ESC => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_key_tap(0x29);
                }
            }
            SEND_SUPER => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_key_tap(0xE3);
                }
            }
            SEND_COPY => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_peer_primary_shortcut(0x06);
                    self.bus.toast("已发送复制快捷键");
                }
            }
            SEND_PASTE => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_peer_primary_shortcut(0x19);
                    self.bus.toast("已发送粘贴快捷键");
                }
            }
            SHOW_SOFT_KBD => {
                self.mobile_kbd_open = !self.mobile_kbd_open;
                rf_platform::platform_backend().set_soft_keyboard(self.mobile_kbd_open);
            }
            SEND_MOBILE_TEXT => {
                let text = std::mem::take(&mut self.mobile_text);
                if text.is_empty() {
                    if let Some(v) = self.current_viewer_mut() {
                        v.send_key_tap(0x28); // Enter
                    }
                } else if let Some(v) = self.current_viewer_mut() {
                    v.send_text(&text);
                }
            }
            SEND_ENTER => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_key_tap(0x28);
                }
            }
            SEND_BACKSPACE => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_key_tap(0x2A);
                }
            }
            SEND_TAB => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_key_tap(0x2B);
                }
            }
            SEND_SWITCH_APP => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_app_switch();
                }
            }
            SCREENSHOT => {
                let dir = downloads_dir(&self.data_dir);
                if let Some(v) = self.current_viewer() {
                    match v.save_screenshot(&dir) {
                        Ok(path) => self
                            .bus
                            .toast(format!("截图已保存：{}", path.display())),
                        Err(e) => self.bus.toast(e),
                    }
                }
            }
            TOGGLE_FILES => {
                if let Some(v) = self.current_viewer_mut() {
                    v.files_open = !v.files_open;
                    if v.files_open {
                        if v.remote_dir.is_none() {
                            v.request_dir("");
                        }
                    } else {
                        v.file_rename_from = None;
                        v.set_upload_dir("");
                    }
                }
            }
            FILES_HOME => {
                if let Some(v) = self.current_viewer_mut() {
                    v.request_dir("");
                }
            }
            FILES_UP => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(parent) = v.remote_dir.as_ref().map(|d| d.parent.clone())
                    && !parent.is_empty()
                {
                    v.request_dir(&parent);
                }
            }
            FILES_REFRESH => {
                if let Some(v) = self.current_viewer_mut() {
                    let path = v
                        .remote_dir
                        .as_ref()
                        .map(|d| d.path.clone())
                        .unwrap_or_default();
                    v.request_dir(&path);
                }
            }
            FILES_MKDIR => {
                if let Some(v) = self.current_viewer_mut() {
                    let name = v.file_mkdir_draft.trim().to_owned();
                    let dir = v
                        .remote_dir
                        .as_ref()
                        .map(|d| d.path.clone())
                        .unwrap_or_default();
                    if name.is_empty() {
                        self.bus.toast("请输入文件夹名称");
                    } else if !dir.is_empty() && dir != "__DRIVES__" {
                        let full = join_remote_path(&dir, &name);
                        v.file_mkdir_draft.clear();
                        v.request_mkdir(&full);
                    }
                }
            }
            FILES_RENAME_APPLY => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(from) = v.file_rename_from.take()
                {
                    let new_name = v.file_rename_draft.trim().to_owned();
                    v.file_rename_draft.clear();
                    if new_name.is_empty() {
                        self.bus.toast("新名称不能为空");
                    } else if let Some(dir) = v.remote_dir.as_ref().map(|d| d.path.clone()) {
                        let to = join_remote_path(&dir, &new_name);
                        v.request_rename(&from, &to);
                    }
                }
            }
            FILES_RENAME_CANCEL => {
                if let Some(v) = self.current_viewer_mut() {
                    v.file_rename_from = None;
                    v.file_rename_draft.clear();
                }
            }
            COPY_LOCAL_IP => {
                if let Some(ip) = lan_addresses().into_iter().next() {
                    let port = self.agent.listening().map(|a| a.port()).unwrap_or(DEFAULT_PORT);
                    let text = if port == DEFAULT_PORT {
                        ip
                    } else {
                        format_host_port(&ip, port).unwrap_or(ip)
                    };
                    self.bus.copy_text(&text, "本机桌面连接地址");
                }
            }
            COPY_LOCAL_FP => {
                if let Some(id) = self.identity() {
                    let fp = rf_personal::fingerprint_hex(id.fingerprint());
                    self.bus.copy_text(&fp, "本机设备指纹");
                }
            }
            TOGGLE_REMOTE_SETTINGS => {
                if let Some(v) = self.current_viewer_mut() {
                    v.settings_open = !v.settings_open;
                    if v.settings_open {
                        v.files_open = false;
                        v.request_remote_settings();
                    }
                }
            }
            RS_REFRESH => {
                if let Some(v) = self.current_viewer_mut() {
                    v.request_remote_settings();
                }
            }
            RS_TOGGLE_CLIPBOARD => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.clipboard)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        clipboard: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_FILES => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.receive_files)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        receive_files: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_SWAP => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.swap_shortcut_keys)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        swap_shortcut_keys: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_VIEW_ONLY => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.default_view_only)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        default_view_only: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_PRIVACY_DEFAULT => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v
                        .remote_settings
                        .as_ref()
                        .map(|s| s.privacy_screen_on_remote)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        privacy_screen_on_remote: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_SLEEP_ON_END => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v
                        .remote_settings
                        .as_ref()
                        .map(|s| s.sleep_display_on_disconnect)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        sleep_display_on_disconnect: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_REMOTE_SHELL => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v
                        .remote_settings
                        .as_ref()
                        .map(|s| s.allow_remote_shell)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        allow_remote_shell: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_CYCLE_DWELL => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.kvm_edge_dwell_ms)
                {
                    let next = match cur {
                        0 => 120,
                        1..=160 => 250,
                        _ => 0,
                    };
                    v.update_remote_settings(RemoteSettingsPatch {
                        kvm_edge_dwell_ms: Some(next),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_AUTO_ACCEPT => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().and_then(|s| s.auto_accept)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        auto_accept: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_AUTOSTART => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.autostart_enabled)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        autostart_enabled: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_TOGGLE_AUTOSTART_AGENT => {
                if let Some(v) = self.current_viewer_mut()
                    && let Some(cur) = v.remote_settings.as_ref().map(|s| s.autostart_agent)
                {
                    v.update_remote_settings(RemoteSettingsPatch {
                        autostart_agent: Some(!cur),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            RS_SAVE_RELAY => {
                if let Some(v) = self.current_viewer_mut() {
                    let relay = v.remote_settings_relay.trim().to_owned();
                    v.update_remote_settings(RemoteSettingsPatch {
                        relay: Some(relay),
                        ..RemoteSettingsPatch::default()
                    });
                }
            }
            TOGGLE_SHARE_QUICK => {
                if self.agent.listening().is_some() {
                    self.confirm_stop_share = true;
                } else {
                    self.confirm_stop_share = false;
                    self.start_sharing();
                    self.bus.toast("已开启本机桌面共享");
                }
            }
            CONFIRM_STOP_SHARE => {
                self.confirm_stop_share = false;
                self.stop_sharing();
                self.bus.toast("已暂停本机桌面共享");
            }
            CANCEL_STOP_SHARE => {
                self.confirm_stop_share = false;
            }
            SYNC_DEVICES => {
                if let Some(p) = &self.personal {
                    p.sync();
                    self.bus.toast("正在同步 Git 设备目录…");
                }
            }
            #[cfg(target_os = "android")]
            ANDROID_AUTH_SCREEN => {
                if self.agent.listening().is_none() {
                    self.start_sharing();
                }
                if platform().request_permission(rf_platform::Permission::ScreenCapture) {
                    self.bus
                        .toast("请在系统弹窗中同意屏幕共享，同意后电脑端即可连接查看本机画面");
                } else {
                    self.bus.toast("当前无法调起系统屏幕共享弹窗，请重试");
                }
            }
            #[cfg(target_os = "android")]
            ANDROID_AUTH_A11Y => {
                if platform().request_permission(rf_platform::Permission::Accessibility) {
                    self.bus
                        .toast("请在系统无障碍设置中启用 RustFlows，启用后即可远程触控与打字");
                } else {
                    self.bus.toast("无法打开系统无障碍设置，请在系统设置中手动启用 RustFlows");
                }
            }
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
            CLEAR_DEVICE_SEARCH => {
                self.device_search.clear();
                self.device_page = 0;
            }
            TOGGLE_DEVICE_VIEW => {
                let (_, _, _, total) = self.paged_devices();
                let next = !self.use_compact_devices(total);
                self.compact_devices = Some(next);
            }
            DEVICE_PAGE_PREV => {
                self.device_page = self.device_page.saturating_sub(1);
            }
            DEVICE_PAGE_NEXT => {
                let (_, cur, total_pages, _) = self.paged_devices();
                if cur + 1 < total_pages {
                    self.device_page = cur + 1;
                }
            }
            RETRY_RECONNECT_NOW => {
                if let Some(r) = &mut self.reconnect {
                    r.next_at = Instant::now();
                }
            }
            CANCEL_RECONNECT => {
                self.reconnect = None;
                self.pending_restore.clear();
                self.connecting = None;
                self.bus.toast("已取消自动重连");
            }
            other => {
                if let Some(i) = VIEW_DEVICE.iter().position(|a| *a == other) {
                    if let Some(dev) = self.paged_devices().0.into_iter().nth(i) {
                        self.reconnect = None;
                        self.connect_device_record(dev);
                    }
                } else if let Some(i) = SELECT_VIEWER.iter().position(|a| *a == other) {
                    self.grid_mode = false;
                    self.select_viewer(i);
                } else if let Some(i) = CLOSE_VIEWER.iter().position(|a| *a == other) {
                    self.close_viewer_at(i);
                } else if let Some(i) = CONNECT_RECENT.iter().position(|a| *a == other) {
                    if let Some(target) = self.recent.get(i).cloned() {
                        self.reconnect = None;
                        self.addr = target;
                        self.connect(false);
                    }
                } else if let Some(i) = FILE_ENTRY.iter().position(|a| *a == other) {
                    let req = self.current_viewer().and_then(|v| {
                        let dir = v.remote_dir.as_ref()?;
                        let entry = dir.entries.get(i)?;
                        Some((
                            entry.is_dir,
                            entry.name.clone(),
                            join_remote_path(&dir.path, &entry.name),
                        ))
                    });
                    if let Some((is_dir, name, full)) = req
                        && let Some(v) = self.current_viewer_mut()
                    {
                        if is_dir {
                            v.request_dir(&full);
                        } else if v.request_download(&full) {
                            self.bus.toast(format!("开始下载 {name}…"));
                        }
                    }
                } else if let Some(i) = FILE_RENAME.iter().position(|a| *a == other) {
                    if let Some(v) = self.current_viewer_mut()
                        && let Some((name, full)) = v.remote_dir.as_ref().and_then(|d| {
                            let e = d.entries.get(i)?;
                            Some((e.name.clone(), join_remote_path(&d.path, &e.name)))
                        })
                    {
                        v.file_rename_from = Some(full);
                        v.file_rename_draft = name;
                    }
                } else if let Some(i) = FILE_DELETE.iter().position(|a| *a == other) {
                    let req = self.current_viewer().and_then(|v| {
                        let d = v.remote_dir.as_ref()?;
                        let e = d.entries.get(i)?;
                        Some((e.name.clone(), join_remote_path(&d.path, &e.name)))
                    });
                    if let Some((name, full)) = req
                        && self.arm_or_confirm(
                            FILE_DELETE[i],
                            &format!("高危操作：再次点击确认删除「{name}」"),
                        )
                        && let Some(v) = self.current_viewer_mut()
                    {
                        v.request_delete(&full);
                    }
                } else if let Some(i) = DISPLAY.iter().position(|a| *a == other)
                    && let Some(v) = self.current_viewer_mut()
                    && let Some(id) = v.displays.get(i).map(|s| s.id)
                {
                    v.select_display(id);
                }
            }
        }
    }

    fn field_changed(&mut self, _page: PageId, field: FieldId, value: String) {
        if field == ADDR {
            self.addr = value.chars().take(MAX_FIELD).collect();
            self.mismatch = None;
        } else if field == DEVICE_SEARCH {
            self.device_search = value.chars().take(MAX_FIELD).collect();
            self.device_page = 0;
        } else if field == MOBILE_TEXT_FIELD {
            self.mobile_text = value.chars().take(2048).collect();
        } else if field == FILES_MKDIR_FIELD
            && let Some(v) = self.current_viewer_mut()
        {
            v.file_mkdir_draft = value.chars().take(MAX_FIELD).collect();
        } else if field == FILES_RENAME_FIELD
            && let Some(v) = self.current_viewer_mut()
        {
            v.file_rename_draft = value.chars().take(MAX_FIELD).collect();
        } else if field == RS_RELAY_FIELD
            && let Some(v) = self.current_viewer_mut()
        {
            v.remote_settings_relay = value.chars().take(MAX_FIELD).collect();
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if std::mem::take(&mut self.auto_share) {
            self.start_sharing();
        }
        if !self.restore_checked && self.waker.is_some() {
            self.restore_checked = true;
            self.load_update_restore_state();
        }
        if self
            .env_synced_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= 4_000)
        {
            self.env_synced_ms = Some(now_ms);
            self.cached_local_ip = lan_addresses().into_iter().next();
        }
        if self
            .relay_synced_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= 2_000)
            && let Some(id) = self.identity.clone()
        {
            self.relay_synced_ms = Some(now_ms);
            self.sync_relay(&id);
        }
        if let Some(p) = &self.personal {
            p.sync_if_stale(ACCOUNT_SYNC);
        }
        if self.reconnect.is_none()
            && self.connecting.is_none()
            && self.can_add_viewer()
            && let Some((fp, addr)) = self.pending_restore.pop_front()
        {
            let label = fp
                .map(|f| self.peer_name(f, addr.clone().unwrap_or_else(|| "远程设备".to_owned())))
                .or_else(|| addr.clone())
                .unwrap_or_else(|| "远程设备".to_owned());
            self.reconnect = Some(ReconnectTarget {
                fp,
                addr,
                label,
                attempt: 0,
                next_at: Instant::now() + Duration::from_millis(400),
            });
        }
        if self.connecting.is_none()
            && self.can_add_viewer()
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
        if let Some((fp_opt, addr_opt)) = self.bus.take_desktop_launch() {
            self.attention = true;
            if let Some(fp_hex) = fp_opt
                && let Ok(fp) = Fingerprint::parse(&fp_hex)
            {
                self.connect_by_fingerprint(fp);
            } else if let Some(addr) = addr_opt {
                self.addr = addr;
                self.connect(false);
            }
        }
        if !self.agent.is_running() {
            let personal = self.personal.clone();
            self.agent.with(|agent| {
                agent.tick(&platform());
                if let Some(p) = &personal {
                    accept_own_device(agent, p, &platform());
                }
            });
        }
        let agent_active = self.agent.with(|agent| {
            if let Some(rx) = agent.conn.as_mut().and_then(|c| c.files.as_mut()) {
                self.received.append(&mut rx.saved);
            }
            agent.conn.as_ref().is_some_and(|c| c.active)
        });
        if self
            .confirm
            .is_some_and(|(_, at)| at.elapsed() > CONFIRM_WINDOW)
        {
            self.confirm = None;
        }
        self.viewer_tick();
        for v in &mut self.viewers {
            if let Some((_, msg)) = v.remote_settings_feedback.take() {
                self.bus.toast(msg);
            }
            if let Some((_, msg)) = v.file_op_feedback.take() {
                self.bus.toast(msg);
            }
            if let Some((_, msg)) = v.sys_feedback.take() {
                self.bus.toast(msg);
            }
        }
        self.bus
            .set_remote_busy(rf_plugin::BUSY_DESKTOP_VIEWER, !self.viewers.is_empty());
        self.bus
            .set_remote_busy(rf_plugin::BUSY_DESKTOP_AGENT, agent_active);
    }

    fn set_waker(&mut self, waker: Waker) {
        self.agent.set_ui_waker(Some(waker.clone()));
        self.waker = Some(waker);
        if self.agent.listening().is_some() {
            self.ensure_agent_driver();
        }
    }

    fn files_dropped(&mut self, _page: PageId, paths: Vec<PathBuf>) {
        let Some(v) = self.viewers.get_mut(self.active_viewer) else {
            self.message = Some("连接到对方后，把文件拖到窗口中即可发送".to_owned());
            return;
        };
        if v.files_open
            && let Some(dir) = v.remote_dir.as_ref().map(|d| d.path.clone())
            && !dir.is_empty()
            && dir != "__DRIVES__"
        {
            v.set_upload_dir(&dir);
        }
        for p in paths {
            if let Err(e) = v.send_file(&p) {
                self.message = Some(format!("无法发送 {}：{e}", p.display()));
            }
        }
    }

    fn video_input(&mut self, _page: PageId, input: VideoInput) {
        if let Some(v) = self.current_viewer_mut() {
            v.input(input);
        }
    }

    fn wants_attention(&mut self) -> bool {
        std::mem::take(&mut self.attention) || self.agent.with(Agent::take_attention)
    }

    fn settings(&mut self) -> Option<(String, View)> {
        let prefs = &self.cached_prefs;
        let mut view = View::new().section("被控与隐私");
        if can_share() {
            let detail = match rf_platform::device_profile().form {
                FormFactor::Computer => "本人设备直连；其他设备需本机同意",
                _ => "",
            };
            view = view.toggle(
                "允许查看这台电脑的屏幕",
                detail,
                self.agent.listening().is_some(),
                TOGGLE_SHARE,
            );
            if platform().info().capabilities.privacy_screen {
                view = view
                    .toggle(
                        "被控时默认黑屏防窥",
                        "隐藏物理屏幕并屏蔽旁人键鼠；断开或按 Ctrl+Alt+Esc / ⌃⌥Esc 恢复",
                        prefs.privacy_screen_on_remote,
                        TOGGLE_LOCAL_PRIVACY_DEFAULT,
                    )
                    .toggle(
                        "断开控制后自动熄屏",
                        "远端结束连接后关闭本机显示器",
                        prefs.sleep_display_on_disconnect,
                        TOGGLE_LOCAL_SLEEP_ON_END,
                    );
            }
        }
        view = view
            .toggle(
                "允许同账号设备远程修改设置",
                "仅本人设备可修改共享、自启与中继；跨账号共享设备不可修改",
                prefs.allow_remote_settings,
                TOGGLE_ALLOW_REMOTE_SETTINGS,
            )
            .toggle(
                "允许同账号远程命令行（PTY）",
                "仅本人设备可免 SSH 打开 PowerShell/Shell 或通过 rustflows ctl exec 执行命令（陌生设备与共享仓库一律禁止）",
                prefs.allow_remote_shell,
                TOGGLE_ALLOW_REMOTE_SHELL,
            )
            .toggle(
                "新连接默认只读保护",
                "连入后先观看防误触，需要操作时再点击「解锁操作」",
                prefs.default_view_only,
                TOGGLE_DEFAULT_VIEW_ONLY,
            );
        Some(("常规".to_owned(), view))
    }

    fn settings_act(&mut self, action: ActionId) {
        match action {
            TOGGLE_SHARE => {
                if self.agent.listening().is_some() {
                    self.stop_sharing();
                    self.bus.toast("已暂停本机桌面共享");
                } else {
                    self.start_sharing();
                    self.bus.toast("已开启本机桌面共享");
                }
            }
            TOGGLE_ALLOW_REMOTE_SETTINGS => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.allow_remote_settings = !prefs.allow_remote_settings;
                if prefs.save(&path).is_ok() {
                    self.cached_prefs = prefs;
                    self.bus.toast(if self.cached_prefs.allow_remote_settings {
                        "已允许同账号本人设备远程修改本机设置"
                    } else {
                        "已关闭远程修改本机设置权限"
                    });
                }
            }
            TOGGLE_ALLOW_REMOTE_SHELL => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.allow_remote_shell = !prefs.allow_remote_shell;
                if prefs.save(&path).is_ok() {
                    self.cached_prefs = prefs;
                    self.bus.toast(if self.cached_prefs.allow_remote_shell {
                        "已允许同账号本人设备使用内置远程命令行（对新连接生效）"
                    } else {
                        "已关闭内置远程命令行权限"
                    });
                }
            }
            TOGGLE_DEFAULT_VIEW_ONLY => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.default_view_only = !prefs.default_view_only;
                if prefs.save(&path).is_ok() {
                    self.cached_prefs = prefs;
                    self.bus.toast(if self.cached_prefs.default_view_only {
                        "新远程桌面连接将默认开启只读保护"
                    } else {
                        "新远程桌面连接默认允许操作"
                    });
                }
            }
            TOGGLE_LOCAL_PRIVACY_DEFAULT => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.privacy_screen_on_remote = !prefs.privacy_screen_on_remote;
                if prefs.save(&path).is_ok() {
                    self.cached_prefs = prefs;
                    self.bus.toast(if self.cached_prefs.privacy_screen_on_remote {
                        "已开启：本机被远程控制时将默认黑屏防窥"
                    } else {
                        "已关闭：本机被远程控制时保持屏幕正常显示"
                    });
                }
            }
            TOGGLE_LOCAL_SLEEP_ON_END => {
                let path = prefs_path(&self.data_dir);
                let mut prefs = Prefs::load(&path);
                prefs.sleep_display_on_disconnect = !prefs.sleep_display_on_disconnect;
                if prefs.save(&path).is_ok() {
                    self.cached_prefs = prefs;
                    self.bus.toast(if self.cached_prefs.sleep_display_on_disconnect {
                        "已开启：解除远程控制后将自动熄灭本机屏幕"
                    } else {
                        "已关闭：解除远程控制后不自动熄屏"
                    });
                }
            }
            _ => {}
        }
    }

    fn stop(&mut self) {
        self.bus
            .set_remote_busy(rf_plugin::BUSY_DESKTOP_VIEWER, false);
        self.bus
            .set_remote_busy(rf_plugin::BUSY_DESKTOP_AGENT, false);
        if self.bus.is_update_restarting() {
            self.save_update_restore_state();
        }
        self.reconnect = None;
        self.pending_restore.clear();
        self.disconnect_all();
        self.agent.stop();
    }
}

#[cfg(test)]
mod tests;
