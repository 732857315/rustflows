//! 远程桌面插件（README §5）。
//!
//! - 观看端：在所有平台上可用（包括手机和 Meta Quest），解码对方画面并把画面上的鼠标、键盘
//!   转发给对方；
//! - 被控端：在能采集屏幕的平台上（目前为 macOS）默认开启，按图块编码推送画面，可以注入键鼠；
//! - 同一 GitHub/Gitee 账号的设备之间直接连接；其他设备只需输入 IP，首次核对验证码，被控端
//!   每次需要本机同意（连接、同意与信任由 rf-session 与 rf-personal 提供）。

mod lan_dock;
mod stream;
mod viewer;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, Identity, LinkError, PathKind, RelayService};
use rf_personal::{DeviceRecord, Personal, lan_addresses};
use rf_platform::{
    FormFactor, Permission, PermissionState, PlatformBackend, SpatialPanelEvent,
    SpatialPanelPropKind, SystemAction,
};
use rf_plugin::{
    ActionId, AppBus, Badge, Capability, CapabilitySet, DeviceKind, FieldId, GridLayout, ListRow,
    Manifest, Maturity, PageIcon, PageId, PageSpec, Plugin, TOGGLE_FLOAT_WINDOW,
    TOGGLE_FULLSCREEN, TabItem, Tile, Tone, ToolbarAction, UiRuntimeConfig, UiShortcut,
    VideoAdjust, VideoGridStyle, VideoGridTile, VideoInput, View, Waker,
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
const SEND_ANDROID_BACK: ActionId = ActionId("desktop-android-back");
const SEND_ANDROID_HOME: ActionId = ActionId("desktop-android-home");
const SEND_ANDROID_RECENTS: ActionId = ActionId("desktop-android-recents");
const SEND_ANDROID_NOTIF: ActionId = ActionId("desktop-android-notif");
const SEND_COPY: ActionId = ActionId("desktop-send-copy");
const SEND_PASTE: ActionId = ActionId("desktop-send-paste");
const SHOW_SOFT_KBD: ActionId = ActionId("desktop-show-soft-kbd");
const TOGGLE_TOUCH_MODE: ActionId = ActionId("desktop-toggle-touch-mode");
const SEND_ENTER: ActionId = ActionId("desktop-send-enter");
const SEND_BACKSPACE: ActionId = ActionId("desktop-send-backspace");
const SEND_TAB: ActionId = ActionId("desktop-send-tab");
const SEND_SWITCH_APP: ActionId = ActionId("desktop-send-switch-app");
const MOD_CTRL: ActionId = ActionId("desktop-mod-ctrl");
const MOD_ALT: ActionId = ActionId("desktop-mod-alt");
const MOD_SHIFT: ActionId = ActionId("desktop-mod-shift");
const MOD_META: ActionId = ActionId("desktop-mod-meta");
const SEND_DEL: ActionId = ActionId("desktop-send-del");
const SEND_LEFT: ActionId = ActionId("desktop-send-left");
const SEND_UP: ActionId = ActionId("desktop-send-up");
const SEND_DOWN: ActionId = ActionId("desktop-send-down");
const SEND_RIGHT: ActionId = ActionId("desktop-send-right");
const SEND_HOME: ActionId = ActionId("desktop-send-home");
const SEND_END: ActionId = ActionId("desktop-send-end");
const SEND_PGUP: ActionId = ActionId("desktop-send-pgup");
const SEND_PGDN: ActionId = ActionId("desktop-send-pgdn");
const SCREENSHOT: ActionId = ActionId("desktop-screenshot");
const TOGGLE_FILES: ActionId = ActionId("desktop-files");
const FILES_UPLOAD_PICK: ActionId = ActionId("desktop-files-upload-pick");
const FILES_OPEN_LAST: ActionId = ActionId("desktop-files-open-last");
const TOGGLE_PROPS: ActionId = ActionId("desktop-props");
const LAYOUT_AUTO: ActionId = ActionId("desktop-layout-auto");
const LAYOUT_SIDE: ActionId = ActionId("desktop-layout-side");
const LAYOUT_TRIPTYCH: ActionId = ActionId("desktop-layout-triptych");
const LAYOUT_FOCUS: ActionId = ActionId("desktop-layout-focus");
const LAYOUT_2X2: ActionId = ActionId("desktop-layout-2x2");
const LAYOUT_3X2: ActionId = ActionId("desktop-layout-3x2");
const LAYOUT_STACKED: ActionId = ActionId("desktop-layout-stacked");
const SCREEN_MOVE_LEFT: ActionId = ActionId("desktop-screen-left");
const SCREEN_MOVE_RIGHT: ActionId = ActionId("desktop-screen-right");
const SCREEN_PROMOTE_MAIN: ActionId = ActionId("desktop-screen-main");
const ADD_EXTRA_DISPLAY: ActionId = ActionId("desktop-add-extra-display");
const EXPAND_ALL_DISPLAYS: ActionId = ActionId("desktop-expand-all-displays");
const POPOUT_PANEL: ActionId = ActionId("desktop-popout-panel");
const POPOUT_ALL_PANELS: ActionId = ActionId("desktop-popout-all-panels");
const RECALL_ALL_PANELS: ActionId = ActionId("desktop-recall-all-panels");
const CYCLE_GRID_GAP: ActionId = ActionId("desktop-grid-gap");
const TOGGLE_GRID_HEADERS: ActionId = ActionId("desktop-grid-headers");
const CYCLE_BACKDROP: ActionId = ActionId("desktop-backdrop");
const CYCLE_STREAM_RES: ActionId = ActionId("desktop-stream-res");
const CYCLE_STREAM_FPS: ActionId = ActionId("desktop-stream-fps");
const CYCLE_STREAM_BITRATE: ActionId = ActionId("desktop-stream-bitrate");
const TOGGLE_FILL: ActionId = ActionId("desktop-video-fill");
const CYCLE_ZOOM: ActionId = ActionId("desktop-video-zoom");
const ROTATE_CW: ActionId = ActionId("desktop-video-rotate");
const PAN_LEFT: ActionId = ActionId("desktop-pan-left");
const PAN_RIGHT: ActionId = ActionId("desktop-pan-right");
const PAN_UP: ActionId = ActionId("desktop-pan-up");
const PAN_DOWN: ActionId = ActionId("desktop-pan-down");
const PAN_RESET: ActionId = ActionId("desktop-pan-reset");
const PRESET_STANDARD: ActionId = ActionId("desktop-preset-std");
const PRESET_CODE: ActionId = ActionId("desktop-preset-code");
const PRESET_CINEMA: ActionId = ActionId("desktop-preset-cinema");
const PRESET_EYECARE: ActionId = ActionId("desktop-preset-eyecare");
const PRESET_HIGH_CONTRAST: ActionId = ActionId("desktop-preset-hc");
const BRIGHT_DOWN: ActionId = ActionId("desktop-bright-down");
const BRIGHT_UP: ActionId = ActionId("desktop-bright-up");
const CONTRAST_DOWN: ActionId = ActionId("desktop-contrast-down");
const CONTRAST_UP: ActionId = ActionId("desktop-contrast-up");
const SAT_DOWN: ActionId = ActionId("desktop-sat-down");
const SAT_UP: ActionId = ActionId("desktop-sat-up");
const CYCLE_COLOR_TEMP: ActionId = ActionId("desktop-color-temp");
const CYCLE_SHARPNESS: ActionId = ActionId("desktop-sharpness");
const CYCLE_CURVATURE: ActionId = ActionId("desktop-curvature");
const RESET_VISUAL: ActionId = ActionId("desktop-reset-visual");
const CYCLE_UI_ZOOM: ActionId = ActionId("desktop-ui-zoom");
const CYCLE_XR_DEADZONE: ActionId = ActionId("desktop-xr-deadzone");
const XR_SENS_DOWN: ActionId = ActionId("desktop-xr-sens-down");
const XR_SENS_UP: ActionId = ActionId("desktop-xr-sens-up");
const CYCLE_WHEEL_SPEED: ActionId = ActionId("desktop-wheel-speed");
const CYCLE_LONG_PRESS: ActionId = ActionId("desktop-long-press");
const CYCLE_THUMBSTICK_MODE: ActionId = ActionId("desktop-thumbstick-mode");
const TOGGLE_KEEP_SCREEN_ON: ActionId = ActionId("desktop-keep-screen-on");
const TOGGLE_HUD_STATS: ActionId = ActionId("desktop-hud-stats");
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
const REQ_SCREEN_CAPTURE: ActionId = ActionId("desktop-req-screen-capture");
const REQ_ACCESSIBILITY: ActionId = ActionId("desktop-req-accessibility");
const SYNC_DEVICES: ActionId = ActionId("desktop-sync-devices");
const CONFIRM_WINDOW: Duration = Duration::from_secs(5);
const MAX_VIEWERS: usize = 6;
const SELECT_VIEWER: [ActionId; MAX_VIEWERS] = [
    ActionId("desktop-viewer-0"),
    ActionId("desktop-viewer-1"),
    ActionId("desktop-viewer-2"),
    ActionId("desktop-viewer-3"),
    ActionId("desktop-viewer-4"),
    ActionId("desktop-viewer-5"),
];
const FOCUS_VIEWER: [ActionId; MAX_VIEWERS] = [
    ActionId("desktop-focus-0"),
    ActionId("desktop-focus-1"),
    ActionId("desktop-focus-2"),
    ActionId("desktop-focus-3"),
    ActionId("desktop-focus-4"),
    ActionId("desktop-focus-5"),
];
const CLOSE_VIEWER: [ActionId; MAX_VIEWERS] = [
    ActionId("desktop-close-0"),
    ActionId("desktop-close-1"),
    ActionId("desktop-close-2"),
    ActionId("desktop-close-3"),
    ActionId("desktop-close-4"),
    ActionId("desktop-close-5"),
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
    lan_dock: Option<lan_dock::LanDockWorker>,
    share_off: bool,
    auto_share: bool,
    known: KnownPeers,
    allowed: AllowedControllers,
    recent: Vec<String>,
    addr: String,
    connecting: Option<Connecting>,
    session_addr: Option<String>,
    mismatch: Option<String>,
    /// 已连接的远端桌面会话（最多 6 路并发，支持同主机多显示器并行与多设备 7 种全景布局）。
    viewers: Vec<Viewer>,
    /// 当前持有键鼠输入焦点的会话下标（其余会话明确只读或点击切换）。
    active_viewer: usize,
    /// 多设备/多显示器时是否使用多屏工作区视图。
    grid_mode: bool,
    /// 已在观看时是否展开“添加设备”面板。
    adding_peer: bool,
    /// 工具栏折叠的扩展操作抽屉（缩放/只读/组合键/截图/远程设置）是否展开。
    more_open: bool,
    /// 多屏与画面属性工作室（布局、3D 独立窗、分辨率/帧率/码率、色彩/护眼/锐化/环幕、XR 操控）是否展开。
    props_open: bool,
    /// 移动端 / XR 头显快捷按键条与系统软键盘是否处于展开态（输入文字直接发往远端电脑）。
    mobile_kbd_open: bool,
    /// 虚拟键盘粘滞修饰键（Ctrl / Alt / Shift / Win），发送一次按键后自动释放。
    kbd_ctrl: bool,
    kbd_alt: bool,
    kbd_shift: bool,
    kbd_meta: bool,
    /// 移动端虚拟触控板模式（手机默认开启，Quest 3 / 平板默认直接射线点击，支持一键切换）。
    trackpad_mode: bool,
    /// 正在拨号连接的同主机额外副屏目标显示器 ID。
    connecting_display: Option<u32>,
    /// 待批量展开的同主机副屏队列 `(peer_fp, direct_addr, display_id)`。
    pending_extra_displays: VecDeque<(Fingerprint, Option<String>, u32)>,
    /// 当前已应用到平台层的屏幕常亮状态（避免重复调用 JNI）。
    keep_screen_on_applied: bool,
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

/// 本人的设备请求查看本机：始终标记 `same_account`，并在本机允许时直接同意（含并发辅助会话）。
fn accept_own_device(agent: &mut Agent, personal: &Personal, platform: &dyn PlatformBackend) {
    // 审批并发辅助会话（AI/SI MCP、daemon 连接池、加密隧道等）：仅允许同账号本人设备自动通过，
    // 且与主会话共享单一 `LeaseArbiter`，绝不抢占人类正在持有的输入租约。
    agent.approve_aux_where(platform, |fp| match personal.auto_accept(fp) {
        Some(device) => (true, true, Some(device.name)),
        None => (false, false, None),
    });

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

/// 本机能否被查看（桌面、Android 手机/平板与 Meta Quest 头显均支持作为被控端监听与投屏）。
fn can_share() -> bool {
    platform().info().capabilities.capture
}

fn grid_layout_from_str(s: &str) -> GridLayout {
    match s {
        "side" => GridLayout::SideBySide,
        "triptych" => GridLayout::Triptych,
        "focus" => GridLayout::FocusSide,
        "2x2" => GridLayout::Grid2x2,
        "3x2" => GridLayout::Grid3x2,
        "stacked" => GridLayout::Stacked,
        _ => GridLayout::Auto,
    }
}

fn grid_layout_to_str(g: GridLayout) -> &'static str {
    match g {
        GridLayout::Auto => "auto",
        GridLayout::SideBySide => "side",
        GridLayout::Triptych => "triptych",
        GridLayout::FocusSide => "focus",
        GridLayout::Grid2x2 => "2x2",
        GridLayout::Grid3x2 => "3x2",
        GridLayout::Stacked => "stacked",
    }
}

fn next_grid_layout(g: GridLayout) -> GridLayout {
    match g {
        GridLayout::Auto => GridLayout::SideBySide,
        GridLayout::SideBySide => GridLayout::Triptych,
        GridLayout::Triptych => GridLayout::FocusSide,
        GridLayout::FocusSide => GridLayout::Grid2x2,
        GridLayout::Grid2x2 => GridLayout::Grid3x2,
        GridLayout::Grid3x2 => GridLayout::Stacked,
        GridLayout::Stacked => GridLayout::Auto,
    }
}

fn grid_layout_label(g: GridLayout) -> &'static str {
    match g {
        GridLayout::Auto => "智能多屏",
        GridLayout::SideBySide => "双屏并排",
        GridLayout::Triptych => "三屏环幕",
        GridLayout::FocusSide => "主副焦点",
        GridLayout::Grid2x2 => "2×2 宫格",
        GridLayout::Grid3x2 => "3×2 六屏",
        GridLayout::Stacked => "上下叠屏",
    }
}

fn backdrop_dim_from_u8(mode: u8) -> f32 {
    match mode {
        1 => 0.65,
        2 => 1.0,
        _ => 0.0,
    }
}

fn default_adjust_from_prefs(prefs: &Prefs) -> VideoAdjust {
    VideoAdjust {
        brightness: f32::from(prefs.video_brightness) / 100.0,
        contrast: f32::from(prefs.video_contrast) / 100.0,
        saturation: f32::from(prefs.video_saturation) / 100.0,
        color_temp: f32::from(prefs.video_color_temp) / 100.0,
        sharpness: f32::from(prefs.video_sharpness) / 100.0,
        rotation_deg: 0,
        zoom: 1.0,
        pan_x: 0.0,
        pan_y: 0.0,
        fill: false,
        curvature: f32::from(prefs.video_curvature) / 100.0,
    }
}

fn runtime_config_from_prefs(prefs: &Prefs) -> UiRuntimeConfig {
    UiRuntimeConfig {
        ui_zoom: (prefs.ui_zoom_pct > 0).then(|| f32::from(prefs.ui_zoom_pct) / 100.0),
        video_drag_slop: (prefs.xr_deadzone > 0).then(|| f32::from(prefs.xr_deadzone)),
        trackpad_sensitivity: f64::from(prefs.xr_sensitivity_pct) / 100.0,
        wheel_scale: f32::from(prefs.xr_wheel_pct) / 100.0,
        long_press_ms: u64::from(prefs.xr_long_press_ms),
        thumbstick_mode: prefs.xr_thumbstick_mode,
        floating_orb: prefs.floating_orb,
        orb_auto_hide: prefs.orb_auto_hide,
        orb_edge: prefs.orb_edge,
        orb_y_pct: prefs.orb_y_pct,
        close_to_background: prefs.close_to_background,
        start_silent: false,
    }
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
            .with_remote_settings_host(Arc::new(PersonalSettingsHost(personal.clone())))
            .with_concurrent_sessions(8);
        let recent = load_recent(&data_dir);
        bus.set_runtime_config(runtime_config_from_prefs(&cached_prefs));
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
            lan_dock: None,
            share_off,
            // 全平台（桌面电脑、Android 手机/平板、Meta Quest 头显）在未手动关闭共享时均自动监听 47802 并广播 desktop 服务，
            // 这样电脑端可直接看到并一键连接手机与 Quest；Android/Quest 端在被控时会按系统规则自动弹出投屏授权框。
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
            props_open: false,
            mobile_kbd_open: false,
            kbd_ctrl: false,
            kbd_alt: false,
            kbd_shift: false,
            kbd_meta: false,
            trackpad_mode: rf_platform::device_profile().form == FormFactor::Phone,
            connecting_display: None,
            pending_extra_displays: VecDeque::new(),
            keep_screen_on_applied: false,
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
                let rx = p.register_issue_listener("desktop", id.clone(), agent_waker.clone());
                self.agent.with(|agent| agent.set_external_incoming(Some(rx)));
                if cfg!(target_os = "android") {
                    let (worker, dock_rx) =
                        lan_dock::LanDockWorker::start(p.clone(), id.clone(), agent_waker);
                    self.lan_dock = Some(worker);
                    self.agent
                        .with(|agent| agent.add_external_incoming(dock_rx));
                }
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
        self.bus
            .set_runtime_config(runtime_config_from_prefs(&self.cached_prefs));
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
        self.lan_dock = None;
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

    /// 同一账号及共享仓库中提供远程桌面的全部设备（最多 256 台，不截断；已通过 USB 或局域网反连在线的设备即使缓存未刷新也立即可控）。
    fn my_devices(&self) -> Vec<DeviceRecord> {
        self.personal
            .as_ref()
            .map(|p| p.visible_peers())
            .unwrap_or_default()
            .into_iter()
            .filter(|d| {
                if d.services.contains_key("desktop") {
                    return true;
                }
                Fingerprint::parse(&d.fingerprint).is_ok_and(|fp| {
                    rf_session::usb_adb::local_addr_for(fp).is_some()
                        || rf_link::dock::is_docked(fp)
                })
            })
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
        self.send_viewer_input(self.active_viewer, VideoInput::FocusLost);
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

    fn save_pref_edit(&mut self, edit: impl FnOnce(&mut Prefs)) {
        let path = prefs_path(&self.data_dir);
        let mut prefs = Prefs::load(&path);
        edit(&mut prefs);
        let _ = prefs.save(&path);
        self.cached_prefs = prefs;
        self.bus
            .set_runtime_config(runtime_config_from_prefs(&self.cached_prefs));
    }

    fn grid_style(&self) -> VideoGridStyle {
        VideoGridStyle {
            layout: grid_layout_from_str(&self.cached_prefs.grid_layout),
            gap: f32::from(self.cached_prefs.grid_gap),
            show_headers: self.cached_prefs.grid_headers,
            backdrop_dim: backdrop_dim_from_u8(self.cached_prefs.cinema_backdrop),
        }
    }

    /// 检查第 `idx` 路屏幕是否可交互（自身持有输入租约，或同主机主会话持有输入租约可借道转发）。
    fn viewer_can_control(&self, idx: usize) -> bool {
        let Some(v) = self.viewers.get(idx) else {
            return false;
        };
        if !v.active || v.read_only {
            return false;
        }
        if v.granted.contains(Capability::Input) {
            return true;
        }
        let fp = v.link().peer_fingerprint();
        v.display.is_some()
            && self.viewers.iter().any(|s| {
                s.active
                    && !s.read_only
                    && s.link().peer_fingerprint() == fp
                    && s.granted.contains(Capability::Input)
            })
    }

    /// 将输入发送到第 `idx` 路屏幕；若其为同主机多显示器辅助会话，自动借道主会话输入租约并指定目标显示器 ID。
    fn send_viewer_input(&mut self, idx: usize, input: VideoInput) {
        let Some(v) = self.viewers.get(idx) else {
            return;
        };
        let source = v.input_id;
        if matches!(input, VideoInput::FocusLost) {
            // 借道的主会话可能已经变化，断开/收回时仍要找回原来持有按压的会话。
            for viewer in &mut self.viewers {
                viewer.release_source(source);
            }
            return;
        }
        if !v.active || v.read_only {
            return;
        }
        if v.granted.contains(Capability::Input) {
            self.viewers[idx].input(input);
            return;
        }
        let fp = v.link().peer_fingerprint();
        let Some(target_display) = v.display else {
            return;
        };
        if let Some(primary_idx) = self.viewers.iter().position(|s| {
            s.active
                && !s.read_only
                && s.link().peer_fingerprint() == fp
                && s.granted.contains(Capability::Input)
        }) {
            self.viewers[primary_idx].input_on_display(source, Some(target_display), input);
        }
    }

    /// 借道主会话或自身向第 `idx` 路屏幕发送单键轻点（自动携带粘滞 Ctrl/Alt/Shift/Win 并释放）。
    fn send_active_key_with_sticky(&mut self, usage: u16) {
        let (c, a, sh, m) = (
            std::mem::take(&mut self.kbd_ctrl),
            std::mem::take(&mut self.kbd_alt),
            std::mem::take(&mut self.kbd_shift),
            std::mem::take(&mut self.kbd_meta),
        );
        let idx = self.active_viewer;
        let Some(v) = self.viewers.get(idx) else {
            return;
        };
        if !v.active || v.read_only {
            return;
        }
        if v.granted.contains(Capability::Input) {
            self.viewers[idx].send_key_with_mods(usage, c, a, sh, m);
            return;
        }
        let fp = v.link().peer_fingerprint();
        if let Some(primary_idx) = self.viewers.iter().position(|s| {
            s.active && s.link().peer_fingerprint() == fp && s.granted.contains(Capability::Input)
        }) {
            self.viewers[primary_idx].send_key_with_mods(usage, c, a, sh, m);
        }
    }

    /// 面板关闭时 Java 的松开事件可能尚在队列中。先通过原输入租约释放，再解绑槽位。
    fn detach_panel(&mut self, idx: usize) {
        if self.viewers[idx].panel_slot.is_some() {
            self.send_viewer_input(idx, VideoInput::FocusLost);
            reset_panel_slot(&mut self.viewers[idx]);
        }
    }

    /// 分配一个尚未使用的 Horizon OS / Android 独立 3D 空间窗口槽位（0..6）。
    fn alloc_panel_slot(&self) -> Option<usize> {
        (0..MAX_VIEWERS).find(|&slot| !self.viewers.iter().any(|v| v.panel_slot == Some(slot)))
    }

    /// 把指定下标的屏幕弹出为 Horizon OS / Android 独立 3D 空间浮窗（或同步更新其标题/属性）。
    fn open_or_sync_panel(&mut self, idx: usize, open_if_closed: bool) -> bool {
        let p = platform();
        if !p.supports_spatial_panels() {
            return false;
        }
        let Some(v) = self.viewers.get(idx) else {
            return false;
        };
        let (name, path, codec) = self.viewer_meta(v);
        let disp = v
            .display_short_label()
            .map(|d| format!(" · {d}"))
            .unwrap_or_default();
        let title = format!("{name}{disp}");
        let mut sub = format!("{path} · {codec}");
        if v.fps > 0 {
            sub.push_str(&format!(" · {} FPS", v.fps));
        }
        if let Some(rtt) = v.rtt_ms {
            sub.push_str(&format!(" · {rtt}ms"));
        }
        if v.peer_privacy_active {
            sub.push_str(" · 防窥中");
        }
        let props = v.spatial_panel_props(self.trackpad_mode);
        let existing = v.panel_slot;
        if let Some(slot) = existing {
            p.update_spatial_panel_meta(slot, &title, &sub, props);
            return true;
        }
        if !open_if_closed {
            return false;
        }
        let Some(slot) = self.alloc_panel_slot() else {
            return false;
        };
        if p.open_spatial_panel(slot, &title).is_ok() {
            p.update_spatial_panel_meta(slot, &title, &sub, props);
            if let Some(v) = self.viewers.get_mut(idx) {
                v.panel_slot = Some(slot);
                v.panel_launch_at = Some(Instant::now());
                v.panel_pushed_seq = 0;
                v.panel_dirty_full = true;
                v.panel_dirty_rects.clear();
                // 重开或新建独立 3D 空间面板时立刻请求关键帧，避免面板黑屏等待自然 IDR。
                v.request_keyframe_now();
            }
            return true;
        }
        false
    }

    /// 针对同一台主机再建立一路并发视频连接，并自动锁定到目标显示器 ID（实现同 PC 多显示器同时观看与操控）。
    fn dial_extra_display(&mut self, fp: Fingerprint, direct_addr: Option<String>, display_id: u32) {
        if !self.can_add_viewer() {
            return;
        }
        self.connecting_display = Some(display_id);
        let Some(identity) = self.identity() else {
            self.connecting_display = None;
            return;
        };
        let mut targets = Vec::new();
        if let Some(a) = direct_addr
            && !a.is_empty()
        {
            targets.push(a);
        }
        let peer_dev = self
            .my_devices()
            .into_iter()
            .find(|d| Fingerprint::parse(&d.fingerprint).ok() == Some(fp));
        if let Some(dev) = &peer_dev {
            let port = dev.services.get("desktop").copied().unwrap_or(DEFAULT_PORT);
            for a in rf_personal::sort_peer_addrs(&dev.addrs) {
                if let Some(hp) = format_host_port(&a, port)
                    && !targets.contains(&hp)
                {
                    targets.push(hp);
                }
            }
        }
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        // 副屏拨号继承远端设备登记的中继地址（其次回退本机偏好），与主屏跨网策略完全一致。
        let relay = peer_dev
            .as_ref()
            .and_then(|d| d.relay.as_deref())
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
            Err(e) => {
                self.connecting_display = None;
                self.message = Some(e.to_string());
            }
        }
    }

    fn viewer_direct_addr(v: &Viewer) -> Option<String> {
        let remote = v.link().remote_addr();
        if v.link().path_kind() == PathKind::Direct
            && !remote.ip().is_unspecified()
            && remote.port() != 0
        {
            format_host_port(&remote.ip().to_string(), remote.port())
        } else {
            None
        }
    }

    /// 把当前主机的下一块未展示副屏加入多屏工作区（或全部展开）。
    fn queue_extra_displays(&mut self, all: bool) {
        let Some(v) = self.current_viewer() else {
            return;
        };
        if v.displays.len() <= 1 {
            self.bus.toast("当前远端主机仅检测到 1 块显示器");
            return;
        }
        let fp = v.link().peer_fingerprint();
        let direct = Self::viewer_direct_addr(v);
        let used: std::collections::HashSet<u32> = self
            .viewers
            .iter()
            .filter(|peer| peer.link().peer_fingerprint() == fp)
            .filter_map(|peer| peer.display.or(peer.preferred_display))
            .collect();
        let capacity = MAX_VIEWERS.saturating_sub(self.viewers.len() + self.pending_extra_displays.len());
        if capacity == 0 {
            self.bus.toast(format!("已达到最多 {MAX_VIEWERS} 屏并发上限"));
            return;
        }
        let mut added = 0usize;
        for s in v.displays.clone() {
            if used.contains(&s.id)
                || self
                    .pending_extra_displays
                    .iter()
                    .any(|(pfp, _, did)| *pfp == fp && *did == s.id)
            {
                continue;
            }
            self.pending_extra_displays
                .push_back((fp, direct.clone(), s.id));
            added += 1;
            if !all || added >= capacity {
                break;
            }
        }
        if added == 0 {
            self.bus.toast("该主机的全部显示器均已在多屏工作区中打开");
        } else {
            self.grid_mode = true;
            self.bus.toast(format!("正在为该主机并发连接 {added} 块副屏…"));
        }
    }

    /// 关闭指定下标的会话。
    fn close_viewer_at(&mut self, index: usize) {
        if index >= self.viewers.len() {
            return;
        }
        self.send_viewer_input(index, VideoInput::FocusLost);
        let mut v = self.viewers.remove(index);
        if let Some(slot) = v.panel_slot.take() {
            platform().close_spatial_panel(slot);
        }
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
        let spatial_panels = self
            .viewers
            .iter()
            .filter(|v| v.panel_slot.is_some())
            .count();
        let telemetry = self
            .viewers
            .get(self.active_viewer)
            .map(|v| v.telemetry_summary(spatial_panels));
        self.bus.set_stream_telemetry(telemetry);
    }

    fn reconnect_delay(attempt: u32) -> Duration {
        match attempt {
            0 => Duration::from_secs(2),
            1 => Duration::from_secs(3),
            2 => Duration::from_secs(4),
            _ => Duration::from_secs(5),
        }
    }

    /// 发起一次自动恢复/重连（只要目标指纹已知，旧直连地址失败后也始终按指纹走完整智能路径：直连→P2P→中继→Git）。
    fn dial_reconnect_target(&mut self, fp: Option<Fingerprint>, addr: Option<String>) {
        if !self.can_add_viewer() {
            return;
        }
        if let Some(target_fp) = fp {
            let Some(identity) = self.identity() else {
                return;
            };
            let peer_dev = self
                .my_devices()
                .into_iter()
                .find(|d| Fingerprint::parse(&d.fingerprint).ok() == Some(target_fp));
            let mut targets = Vec::new();
            if let Some(raw) = addr.as_deref().filter(|a| !a.is_empty())
                && let Some(norm) = normalize_addr(raw, DEFAULT_PORT)
            {
                targets.push(norm);
            }
            if let Some(dev) = &peer_dev {
                let port = dev.services.get("desktop").copied().unwrap_or(DEFAULT_PORT);
                for a in rf_personal::sort_peer_addrs(&dev.addrs) {
                    if let Some(hp) = format_host_port(&a, port)
                        && !targets.contains(&hp)
                    {
                        targets.push(hp);
                    }
                }
            }
            let prefs = Prefs::load(&prefs_path(&self.data_dir));
            let relay = peer_dev
                .as_ref()
                .and_then(|d| d.relay.as_deref())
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
                Some(target_fp),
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
            return;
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
        self.pending_extra_displays.clear();
        self.connecting_display = None;
        self.connecting = None;
        self.adding_peer = false;
        self.grid_mode = false;
        platform().close_all_spatial_panels();
        for mut v in self.viewers.drain(..) {
            v.panel_slot = None;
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
                    self.send_viewer_input(self.active_viewer, VideoInput::FocusLost);
                    let mut viewer = Viewer::with_keymap(
                        Arc::new(link),
                        self.decoder.clone(),
                        prefs.keymap,
                        downloads_dir(&self.data_dir),
                    );
                    viewer.read_only = prefs.default_view_only;
                    viewer.reconnect_attempt = reconnected.map(|r| r.attempt);
                    viewer.preferred_display = self.connecting_display.take();
                    viewer.adjust = default_adjust_from_prefs(&prefs);
                    viewer.stream_max_width = prefs.stream_max_width;
                    viewer.stream_fps = prefs.stream_fps;
                    viewer.stream_bitrate_mbps = prefs.stream_bitrate_mbps;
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
                    self.connecting_display = None;
                    self.reconnect = None;
                    self.message = Some("该地址上现在是另一台设备，请稍后再试".to_owned());
                }
                Ok(Err(LinkError::FingerprintMismatch)) => {
                    self.mismatch = Some(pending.addr.clone());
                    self.connecting = None;
                    self.connecting_display = None;
                    self.reconnect = None;
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    self.connecting_display = None;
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
            self.bus.set_stream_telemetry(None);
            return;
        }
        let p = platform();
        let mut closed_indices = Vec::new();
        // 严格限制单个 viewer 同步视频解码时间预算（10ms），优先处理输入与控制消息，绝不强制解满 4 包 / 40ms 卡死 UI。
        const VIEWER_DECODE_BUDGET: Duration = Duration::from_millis(10);
        for (idx, v) in self.viewers.iter_mut().enumerate() {
            let has_more = v.drain_link_prioritized(&p, VIEWER_DECODE_BUDGET);
            if has_more && let Some(w) = &self.waker {
                w();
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
            self.send_viewer_input(idx, VideoInput::FocusLost);
            let mut v = self.viewers.remove(idx);
            if let Some(slot) = v.panel_slot.take() {
                p.close_spatial_panel(slot);
            }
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
        let spatial_panels = self
            .viewers
            .iter()
            .filter(|v| v.panel_slot.is_some())
            .count();
        let telemetry = self
            .viewers
            .get(self.active_viewer)
            .map(|v| v.telemetry_summary(spatial_panels));
        self.bus.set_stream_telemetry(telemetry);
    }

    fn peer_name(&self, fp: Fingerprint, ip: String) -> String {
        self.personal
            .as_ref()
            .and_then(|p| p.same_account(fp).or_else(|| p.shared_peer(fp)))
            .map_or(ip, |d| d.name)
    }

    fn incoming(&self, mut view: View) -> View {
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
                        format!("{} 想查看本机屏幕", conn.remote()),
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
                        "正在查看并控制本机"
                    } else {
                        "正在查看本机屏幕"
                    };
                    let p = platform();
                    let is_headset = rf_platform::device_profile().form == FormFactor::Headset;
                    let need_screen = cfg!(target_os = "android")
                        && p.permission(Permission::ScreenCapture) != PermissionState::Granted;
                    let ax_status = if cfg!(target_os = "android") {
                        p.accessibility_status()
                    } else {
                        rf_platform::AccessibilityStatus::Connected
                    };
                    let need_a11y = cfg!(target_os = "android")
                        && !conn.granted.contains(Capability::Input)
                        && !ax_status.is_connected();
                    let detail = if need_screen {
                        "尚未授权系统投屏，点击下方「立即授权投屏」并在系统弹窗点「立即开始」后画面即刻同步到对方。"
                    } else if need_a11y {
                        ax_status.guidance_text(is_headset)
                    } else {
                        ""
                    };
                    let mut actions = Vec::new();
                    if need_screen {
                        actions.push(("立即授权投屏".to_owned(), REQ_SCREEN_CAPTURE, true));
                    }
                    if need_a11y {
                        actions.push((
                            ax_status.action_label().to_owned(),
                            REQ_ACCESSIBILITY,
                            false,
                        ));
                    }
                    actions.push((
                        if self.is_armed(DROP_PEER) {
                            "确认断开对方?"
                        } else {
                            "断开"
                        }
                        .to_owned(),
                        DROP_PEER,
                        false,
                    ));
                    view = view.notice(
                        if need_screen {
                            Tone::Warning
                        } else {
                            Tone::Positive
                        },
                        format!("{who} {what}"),
                        detail,
                        None,
                        actions,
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
                        let parsed_fp = Fingerprint::parse(&d.fingerprint).ok();
                        let is_usb = parsed_fp
                            .and_then(rf_session::usb_adb::local_addr_for)
                            .is_some();
                        let dock_ip = parsed_fp
                            .and_then(rf_link::dock::peer_addr)
                            .map(|a| a.ip().to_string());
                        let mut detail = if is_usb {
                            format!("{} · USB 直连", d.os)
                        } else if let Some(ip) = dock_ip.as_deref() {
                            format!("{} · Wi-Fi 直连 · {ip}", d.os)
                        } else if let Some(ip) = rf_personal::preferred_peer_addr(&d.addrs) {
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
                        let badge = if is_usb {
                            Some(Badge::new("USB 在线", Tone::Positive))
                        } else if dock_ip.is_some() && online == Some(true) {
                            Some(Badge::new("Wi-Fi 在线", Tone::Positive))
                        } else if online == Some(true) {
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
                        let parsed_fp = Fingerprint::parse(&d.fingerprint).ok();
                        let is_usb = parsed_fp
                            .and_then(rf_session::usb_adb::local_addr_for)
                            .is_some();
                        let dock_ip = parsed_fp
                            .and_then(rf_link::dock::peer_addr)
                            .map(|a| a.ip().to_string());
                        let online = self.bus.device_online(&d.fingerprint);
                        let mut detail = if is_usb {
                            format!("{} · USB 直连", d.os)
                        } else if let Some(ip) = dock_ip.as_deref() {
                            format!("{} · {ip}", d.os)
                        } else if let Some(ip) = rf_personal::preferred_peer_addr(&d.addrs) {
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
                            online: if is_usb { Some(true) } else { online },
                            badge: if is_usb {
                                Some(Badge::new("USB 直连", Tone::Positive))
                            } else if dock_ip.is_some() && online == Some(true) {
                                Some(Badge::new("Wi-Fi 直连", Tone::Positive))
                            } else if is_shared {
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
        if platform().supports_file_picker() && v.can_send_files() {
            bar_actions.push(ToolbarAction::primary("上传本机文件", FILES_UPLOAD_PICK));
        }
        if !v.downloaded.is_empty() {
            bar_actions.push(ToolbarAction::new("打开最近下载", FILES_OPEN_LAST));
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

    /// 多屏工作区、3D 独立空间窗、实时传输、GPU 色彩/护眼/几何与 XR 手柄属性面板。
    fn props_panel(&self, mut view: View, v: &Viewer) -> View {
        let p = platform();
        let prefs = &self.cached_prefs;
        let cur_layout = grid_layout_from_str(&prefs.grid_layout);

        // 1. 多屏排布与 3D 空间窗口
        let mut screen_acts = vec![
            ToolbarAction::new("智能", LAYOUT_AUTO).with_active(cur_layout == GridLayout::Auto),
            ToolbarAction::new("双屏并排", LAYOUT_SIDE)
                .with_active(cur_layout == GridLayout::SideBySide),
            ToolbarAction::new("三屏环幕", LAYOUT_TRIPTYCH)
                .with_active(cur_layout == GridLayout::Triptych),
            ToolbarAction::new("主副焦点", LAYOUT_FOCUS)
                .with_active(cur_layout == GridLayout::FocusSide),
            ToolbarAction::new("2×2", LAYOUT_2X2).with_active(cur_layout == GridLayout::Grid2x2),
            ToolbarAction::new("3×2六屏", LAYOUT_3X2)
                .with_active(cur_layout == GridLayout::Grid3x2),
            ToolbarAction::new("叠屏", LAYOUT_STACKED)
                .with_active(cur_layout == GridLayout::Stacked),
        ];
        if self.viewers.len() > 1 {
            screen_acts.push(
                ToolbarAction::new(if self.grid_mode { "切单屏" } else { "切多屏" }, TOGGLE_GRID)
                    .with_active(self.grid_mode),
            );
            screen_acts.push(ToolbarAction::new("←左移", SCREEN_MOVE_LEFT));
            screen_acts.push(ToolbarAction::new("右移→", SCREEN_MOVE_RIGHT));
            if self.active_viewer > 0 {
                screen_acts.push(ToolbarAction::new("置为主屏", SCREEN_PROMOTE_MAIN));
            }
        }
        if v.displays.len() > 1 && self.can_add_viewer() {
            screen_acts.push(ToolbarAction::primary("+ 添加副屏", ADD_EXTRA_DISPLAY));
            screen_acts.push(ToolbarAction::new("展开全屏组", EXPAND_ALL_DISPLAYS));
        }
        if p.supports_spatial_panels() {
            screen_acts.push(
                ToolbarAction::primary(
                    if v.panel_slot.is_some() {
                        "收回本屏3D窗"
                    } else {
                        "弹出3D独立窗"
                    },
                    POPOUT_PANEL,
                )
                .with_active(v.panel_slot.is_some()),
            );
            if self.viewers.len() > 1 {
                screen_acts.push(ToolbarAction::new("全部弹出3D窗", POPOUT_ALL_PANELS));
            }
            if self.viewers.iter().any(|peer| peer.panel_slot.is_some()) {
                screen_acts.push(ToolbarAction::new("收回全部3D", RECALL_ALL_PANELS));
            }
        }
        let backdrop_lbl = match prefs.cinema_backdrop {
            1 => "暗夜影院",
            2 => "纯黑沉浸",
            _ => "跟随主题",
        };
        screen_acts.push(ToolbarAction::new(
            format!("间距:{}", prefs.grid_gap),
            CYCLE_GRID_GAP,
        ));
        screen_acts.push(
            ToolbarAction::new(
                if prefs.grid_headers { "屏标题:开" } else { "屏标题:关" },
                TOGGLE_GRID_HEADERS,
            )
            .with_active(prefs.grid_headers),
        );
        screen_acts.push(ToolbarAction::new(
            format!("背景:{backdrop_lbl}"),
            CYCLE_BACKDROP,
        ));
        view = view.toolbar(
            vec![Badge::new(
                format!("多屏与空间 ({}/{MAX_VIEWERS})", self.viewers.len()),
                Tone::Accent,
            )],
            screen_acts,
        );

        // 2. 流编码参数（分辨率/帧率/码率）与几何变换（适应/铺满/缩放/平移/旋转）
        let res_lbl = match v.stream_max_width {
            0 => "自动".to_owned(),
            1280 => "720p".to_owned(),
            1920 => "1080p".to_owned(),
            2560 => "2K".to_owned(),
            3840 => "4K".to_owned(),
            other => format!("{other}w"),
        };
        let fps_lbl = if v.stream_fps == 0 {
            "自动".to_owned()
        } else {
            format!("{}Hz", v.stream_fps)
        };
        let br_lbl = if v.stream_bitrate_mbps == 0 {
            "自动".to_owned()
        } else {
            format!("{}M", v.stream_bitrate_mbps)
        };
        let zoom_pct = (v.adjust.zoom * 100.0).round() as u32;
        let mut geom_acts = vec![
            ToolbarAction::new(format!("画质:{}", v.quality.label()), CYCLE_QUALITY),
            ToolbarAction::new(format!("分辨率:{res_lbl}"), CYCLE_STREAM_RES),
            ToolbarAction::new(format!("帧率:{fps_lbl}"), CYCLE_STREAM_FPS),
            ToolbarAction::new(format!("码率:{br_lbl}"), CYCLE_STREAM_BITRATE),
            ToolbarAction::new(
                if v.adjust.fill { "裁切铺满" } else { "等比完整" },
                TOGGLE_FILL,
            )
            .with_active(v.adjust.fill),
            ToolbarAction::new(format!("画面缩放:{zoom_pct}%"), CYCLE_ZOOM)
                .with_active(v.adjust.zoom > 1.01),
            ToolbarAction::new(format!("旋转:{}°", v.adjust.rotation_deg), ROTATE_CW)
                .with_active(v.adjust.rotation_deg != 0),
        ];
        if v.adjust.zoom > 1.01 {
            geom_acts.push(ToolbarAction::new("←", PAN_LEFT));
            geom_acts.push(ToolbarAction::new("↑", PAN_UP));
            geom_acts.push(ToolbarAction::new("↓", PAN_DOWN));
            geom_acts.push(ToolbarAction::new("→", PAN_RIGHT));
            geom_acts.push(ToolbarAction::new("居中", PAN_RESET));
        }
        view = view.toolbar(vec![Badge::new("传输与几何", Tone::Neutral)], geom_acts);

        // 3. GPU 实时色彩调校、护眼色温、代码锐化与环幕曲率
        let bright_pct = (v.adjust.brightness * 100.0).round() as i32;
        let contrast_pct = (v.adjust.contrast * 100.0).round() as i32;
        let sat_pct = (v.adjust.saturation * 100.0).round() as i32;
        let temp_lbl = if v.adjust.color_temp <= -0.6 {
            "护眼暖光"
        } else if v.adjust.color_temp <= -0.15 {
            "微暖"
        } else if v.adjust.color_temp >= 0.2 {
            "冷白清晰"
        } else {
            "标准6500K"
        };
        let sharp_lbl = if v.adjust.sharpness <= 0.05 {
            "关"
        } else if v.adjust.sharpness <= 0.5 {
            "标准"
        } else if v.adjust.sharpness <= 0.8 {
            "代码锐"
        } else {
            "极锐"
        };
        let curv_lbl = if v.adjust.curvature <= 0.05 {
            "平面"
        } else if v.adjust.curvature <= 0.65 {
            "微曲"
        } else {
            "影院环幕"
        };
        let color_acts = vec![
            ToolbarAction::new("标准", PRESET_STANDARD),
            ToolbarAction::new("代码锐利", PRESET_CODE),
            ToolbarAction::new("影院鲜艳", PRESET_CINEMA),
            ToolbarAction::new("护眼夜读", PRESET_EYECARE),
            ToolbarAction::new("高对比", PRESET_HIGH_CONTRAST),
            ToolbarAction::new("亮-", BRIGHT_DOWN),
            ToolbarAction::new(format!("亮{bright_pct:+}%"), BRIGHT_UP),
            ToolbarAction::new("对比-", CONTRAST_DOWN),
            ToolbarAction::new(format!("对比{contrast_pct}%"), CONTRAST_UP),
            ToolbarAction::new("饱和-", SAT_DOWN),
            ToolbarAction::new(format!("饱和{sat_pct}%"), SAT_UP),
            ToolbarAction::new(format!("色温:{temp_lbl}"), CYCLE_COLOR_TEMP)
                .with_active(v.adjust.color_temp.abs() > 0.1),
            ToolbarAction::new(format!("锐化:{sharp_lbl}"), CYCLE_SHARPNESS)
                .with_active(v.adjust.sharpness > 0.5),
            ToolbarAction::new(format!("环幕:{curv_lbl}"), CYCLE_CURVATURE)
                .with_active(v.adjust.curvature > 0.05),
            ToolbarAction::new("重置视觉", RESET_VISUAL),
        ];
        view = view.toolbar(vec![Badge::new("色彩与护眼", Tone::Neutral)], color_acts);

        // 4. 界面缩放、防抖、触控灵敏度、滚轮、长按、手柄摇杆与常亮
        let ui_zoom_lbl = if prefs.ui_zoom_pct == 0 {
            "自动".to_owned()
        } else {
            format!("{}%", prefs.ui_zoom_pct)
        };
        let dz_lbl = match prefs.xr_deadzone {
            0 => "自动",
            1..=8 => "精细6",
            9..=16 => "标准14",
            _ => "稳健22",
        };
        let wheel_lbl = format!("{}%", prefs.xr_wheel_pct);
        let stick_lbl = match prefs.xr_thumbstick_mode {
            1 => "光标",
            2 => "左光标右滚",
            _ => "滚屏",
        };
        let xr_acts = vec![
            ToolbarAction::new(format!("界面缩放:{ui_zoom_lbl}"), CYCLE_UI_ZOOM)
                .with_active(prefs.ui_zoom_pct > 0),
            ToolbarAction::new(format!("防抖:{dz_lbl}"), CYCLE_XR_DEADZONE),
            ToolbarAction::new("灵敏度-", XR_SENS_DOWN),
            ToolbarAction::new(format!("灵敏度{}%", prefs.xr_sensitivity_pct), XR_SENS_UP),
            ToolbarAction::new(format!("滚轮:{wheel_lbl}"), CYCLE_WHEEL_SPEED),
            ToolbarAction::new(format!("长按:{}ms", prefs.xr_long_press_ms), CYCLE_LONG_PRESS),
            ToolbarAction::new(format!("摇杆:{stick_lbl}"), CYCLE_THUMBSTICK_MODE),
            ToolbarAction::new(
                if prefs.keep_screen_on { "常亮:开" } else { "常亮:关" },
                TOGGLE_KEEP_SCREEN_ON,
            )
            .with_active(prefs.keep_screen_on),
            ToolbarAction::new(
                if prefs.show_hud_stats { "状态栏:开" } else { "状态栏:关" },
                TOGGLE_HUD_STATS,
            )
            .with_active(prefs.show_hud_stats),
            ToolbarAction::new("收起属性", TOGGLE_PROPS),
        ];
        view = view.toolbar(vec![Badge::new("界面与XR操控", Tone::Neutral)], xr_acts);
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
            let (name, path, _codec) = self.viewer_meta(v);
            if v.active {
                // 仅在多会话并发时显示标签切换栏；单会话保持极简单行顶栏，把超过 93% 空间留给远程画面。
                if self.viewers.len() > 1 {
                    let mut tab_items: Vec<TabItem> = self
                        .viewers
                        .iter()
                        .enumerate()
                        .map(|(i, peer)| {
                            let (pname, ppath, _) = self.viewer_meta(peer);
                            let label = match peer.display_short_label() {
                                Some(d) => format!("{pname}·{d}"),
                                None => pname,
                            };
                            let badge_text = if peer.panel_slot.is_some() {
                                format!("3D·{ppath}")
                            } else {
                                ppath.to_owned()
                            };
                            TabItem {
                                label,
                                active: i == self.active_viewer && !self.grid_mode,
                                action: SELECT_VIEWER[i],
                                badge: Some(Badge::new(
                                    badge_text,
                                    if peer.panel_slot.is_some() {
                                        Tone::Accent
                                    } else if peer.link().path_kind() == PathKind::Git {
                                        Tone::Warning
                                    } else {
                                        Tone::Positive
                                    },
                                )),
                                close: Some(CLOSE_VIEWER[i]),
                            }
                        })
                        .collect();
                    let layout_lbl =
                        grid_layout_label(grid_layout_from_str(&self.cached_prefs.grid_layout));
                    tab_items.push(TabItem {
                        label: layout_lbl.to_owned(),
                        active: self.grid_mode,
                        action: TOGGLE_GRID,
                        badge: Some(Badge::new(format!("{}屏", self.viewers.len()), Tone::Accent)),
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

                // 极简单行远程桌面控制条：设备名 + 实时帧率/延迟 + 核心按键，其余收纳进「属性」「更多」。
                let (w_px, h_px) = {
                    let b = v.surface.lock();
                    (b.width, b.height)
                };
                let can_ctrl = self.viewer_can_control(self.active_viewer);
                let path_tone = match v.link().path_kind() {
                    PathKind::Git => Tone::Warning,
                    PathKind::Direct | PathKind::P2p | PathKind::Relay => Tone::Positive,
                };
                let mut badges = Vec::new();
                if self.viewers.len() == 1 {
                    badges.push(Badge::new(format!("{name} · {path}"), path_tone));
                } else {
                    let disp = v
                        .display_short_label()
                        .map(|d| format!(" · {d}"))
                        .unwrap_or_default();
                    badges.push(Badge::new(format!("{name}{disp} · {path}"), path_tone));
                }
                if v.link().path_kind() == PathKind::Git {
                    badges.push(Badge::new(
                        "Git 密文兜底（低速高延迟，建议直连/P2P 或配置中继）",
                        Tone::Warning,
                    ));
                }
                if self.cached_prefs.show_hud_stats {
                    let mut stat_parts = Vec::new();
                    if self.viewers.len() == 1 {
                        stat_parts.push(v.active_codec_label().to_owned());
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
                    if let Some(dec_us) = v.decode_time_percentile_us(95) {
                        stat_parts.push(format!("解码{:.1}ms", dec_us as f64 / 1000.0));
                    }
                    if !stat_parts.is_empty() {
                        badges.push(Badge::new(stat_parts.join(" · "), Tone::Neutral));
                    }
                }
                if !can_ctrl {
                    let badge_txt = if !v.read_only && !v.granted.contains(Capability::Input) {
                        "仅观看（对端未开触控/无障碍）"
                    } else {
                        "只读"
                    };
                    badges.push(Badge::new(badge_txt, Tone::Warning));
                }
                if v.panel_slot.is_some() {
                    badges.push(Badge::new("3D独立窗", Tone::Accent));
                }
                if v.peer_privacy_active {
                    badges.push(Badge::new("黑屏防窥中", Tone::Accent));
                }
                if v.peer_sleep_on_disconnect {
                    badges.push(Badge::new("断开熄屏", Tone::Neutral));
                }

                let form = rf_platform::device_profile().form;
                let is_headset = form == FormFactor::Headset;
                let mobile_or_xr = matches!(
                    form,
                    FormFactor::Phone | FormFactor::Tablet | FormFactor::Headset
                );
                let peer_is_android = v.peer_os() == Some(rf_platform::Os::Android);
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
                    if self.can_add_viewer() {
                        actions.push(ToolbarAction::new("+副屏", ADD_EXTRA_DISPLAY));
                    }
                }
                if peer_is_android && can_ctrl {
                    actions.push(ToolbarAction::new("返回", SEND_ANDROID_BACK));
                    actions.push(ToolbarAction::new("主页", SEND_ANDROID_HOME));
                    actions.push(ToolbarAction::new("多任务", SEND_ANDROID_RECENTS));
                }
                if mobile_or_xr && can_ctrl {
                    actions.push(
                        ToolbarAction::new(
                            if self.trackpad_mode { "触控板" } else { "直触" },
                            TOGGLE_TOUCH_MODE,
                        )
                        .with_active(self.trackpad_mode),
                    );
                    actions.push(
                        ToolbarAction::new(
                            if self.mobile_kbd_open { "收起键盘" } else { "键盘" },
                            SHOW_SOFT_KBD,
                        )
                        .with_active(self.mobile_kbd_open),
                    );
                    actions.push(ToolbarAction::new("右键", SEND_RIGHT_CLICK));
                    if platform().supports_spatial_panels() {
                        let pop_label = if is_headset {
                            if v.panel_slot.is_some() { "收回3D" } else { "弹出3D" }
                        } else if v.panel_slot.is_some() {
                            "收回浮窗"
                        } else {
                            "浮窗"
                        };
                        actions.push(
                            ToolbarAction::new(pop_label, POPOUT_PANEL)
                                .with_active(v.panel_slot.is_some()),
                        );
                    }
                    if self.can_add_viewer() && self.viewers.len() == 1 {
                        actions.push(
                            ToolbarAction::new("+多屏", TOGGLE_ADD).with_active(self.adding_peer),
                        );
                    }
                }
                // 桌面端与头显端（Quest 3 宽画幅）主栏均直接展示画质、防窥、声音与文件，无需进二级菜单。
                if !mobile_or_xr || is_headset {
                    actions.push(ToolbarAction::new(
                        format!("画质:{}", v.quality.label()),
                        CYCLE_QUALITY,
                    ));
                    if v.granted.contains(Capability::Input) {
                        let privacy_label = match v.peer_privacy_pending {
                            Some((true, _)) => "开启防窥…",
                            Some((false, _)) => "解除防窥…",
                            None if v.peer_privacy_active => "解除黑屏",
                            None => "黑屏防窥",
                        };
                        actions.push(
                            ToolbarAction::new(privacy_label, TOGGLE_PRIVACY_SCREEN)
                                .with_active(
                                    v.peer_privacy_active || v.peer_privacy_pending.is_some(),
                                ),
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
                }
                actions.push(
                    ToolbarAction::new(if self.props_open { "收起属性" } else { "属性" }, TOGGLE_PROPS)
                        .with_active(self.props_open),
                );
                actions.push(
                    ToolbarAction::new(if self.more_open { "收起" } else { "更多" }, TOGGLE_MORE)
                        .with_active(self.more_open),
                );
                if !mobile_or_xr {
                    actions.push(ToolbarAction::new("浮窗", TOGGLE_FLOAT_WINDOW));
                }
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

                // 移动端 / XR 展开「键盘」时显示含粘滞修饰键与方向/编辑键的完整功能键条。
                if mobile_or_xr && self.mobile_kbd_open && can_ctrl {
                    view = view.toolbar(
                        vec![Badge::new("直输远端 · 软键盘", Tone::Accent)],
                        vec![
                            ToolbarAction::new("Ctrl", MOD_CTRL).with_active(self.kbd_ctrl),
                            ToolbarAction::new("Alt", MOD_ALT).with_active(self.kbd_alt),
                            ToolbarAction::new("Shift", MOD_SHIFT).with_active(self.kbd_shift),
                            ToolbarAction::new("Win/⌘", MOD_META).with_active(self.kbd_meta),
                            ToolbarAction::new("Esc", SEND_ESC),
                            ToolbarAction::new("Tab", SEND_TAB),
                            ToolbarAction::new("回车", SEND_ENTER),
                            ToolbarAction::new("退格", SEND_BACKSPACE),
                            ToolbarAction::new("Del", SEND_DEL),
                            ToolbarAction::new("←", SEND_LEFT),
                            ToolbarAction::new("↑", SEND_UP),
                            ToolbarAction::new("↓", SEND_DOWN),
                            ToolbarAction::new("→", SEND_RIGHT),
                            ToolbarAction::new("Home", SEND_HOME),
                            ToolbarAction::new("End", SEND_END),
                            ToolbarAction::new("PgUp", SEND_PGUP),
                            ToolbarAction::new("PgDn", SEND_PGDN),
                            ToolbarAction::new("复制", SEND_COPY),
                            ToolbarAction::new("粘贴", SEND_PASTE),
                            ToolbarAction::new("Win点按", SEND_SUPER),
                            ToolbarAction::new("切窗", SEND_SWITCH_APP),
                        ],
                    );
                }

                if self.props_open {
                    view = self.props_panel(view, v);
                }

                if self.more_open {
                    let mut extra = vec![
                        ToolbarAction::new(if v.fit { "适应窗口" } else { "原始 1:1" }, TOGGLE_FIT)
                            .with_active(!v.fit),
                    ];
                    if mobile_or_xr {
                        extra.push(ToolbarAction::new(
                            format!("画质:{}", v.quality.label()),
                            CYCLE_QUALITY,
                        ));
                        if v.granted.contains(Capability::Audio) {
                            let on = v.audio.is_enabled();
                            extra.push(
                                ToolbarAction::new(if on { "声音开" } else { "声音" }, TOGGLE_AUDIO)
                                    .with_active(on),
                            );
                        }
                        if v.can_browse_files() {
                            extra.push(
                                ToolbarAction::new("文件", TOGGLE_FILES).with_active(v.files_open),
                            );
                        }
                        if v.granted.contains(Capability::Input) {
                            let privacy_label = match v.peer_privacy_pending {
                                Some((true, _)) => "开启防窥…",
                                Some((false, _)) => "解除防窥…",
                                None if v.peer_privacy_active => "解除黑屏",
                                None => "黑屏防窥",
                            };
                            extra.push(
                                ToolbarAction::new(privacy_label, TOGGLE_PRIVACY_SCREEN)
                                    .with_active(
                                        v.peer_privacy_active || v.peer_privacy_pending.is_some(),
                                    ),
                            );
                        }
                    }
                    if v.granted.contains(Capability::Input) {
                        if peer_is_android {
                            extra.push(ToolbarAction::new("下拉通知栏", SEND_ANDROID_NOTIF));
                        }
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
                if let Some(err) = &v.capture_error {
                    let title = if w_px == 0 {
                        "暂未收到远端画面"
                    } else {
                        "远端屏幕采集已暂停"
                    };
                    view = view.notice(Tone::Warning, title, err.clone(), None, vec![]);
                }
                if self.grid_mode && self.viewers.len() > 1 {
                    let tiles = self
                        .viewers
                        .iter()
                        .enumerate()
                        .map(|(i, peer)| {
                            let (pname, ppath, pcodec) = self.viewer_meta(peer);
                            let disp = peer
                                .display_short_label()
                                .map(|d| format!(" · {d}"))
                                .unwrap_or_default();
                            let active = i == self.active_viewer;
                            let mut sub_parts = vec![
                                if active { "活动中" } else { "点击切换" }.to_owned(),
                                ppath.to_owned(),
                                pcodec.to_owned(),
                            ];
                            if peer.fps > 0 {
                                sub_parts.push(format!("{}FPS", peer.fps));
                            }
                            if peer.panel_slot.is_some() {
                                sub_parts.push("3D独立窗".to_owned());
                            }
                            let interactive = active && self.viewer_can_control(i);
                            let hide_cursor = !matches!(
                                peer.peer_os(),
                                Some(rf_platform::Os::Android | rf_platform::Os::Ios)
                            );
                            VideoGridTile::new(
                                format!("{pname}{disp}"),
                                sub_parts.join(" · "),
                                peer.surface.clone(),
                                active,
                                FOCUS_VIEWER[i],
                            )
                            .with_interactive(interactive)
                            .with_hide_local_cursor(hide_cursor)
                            .with_adjust(peer.adjust)
                            .with_trackpad_mode(mobile_or_xr && self.trackpad_mode)
                        })
                        .collect();
                    view = view.video_grid_styled(tiles, self.grid_style());
                } else {
                    let interactive = self.viewer_can_control(self.active_viewer);
                    let hide_cursor = !matches!(
                        v.peer_os(),
                        Some(rf_platform::Os::Android | rf_platform::Os::Ios)
                    );
                    view = view
                        .video_configured(
                            v.surface.clone(),
                            v.fit,
                            interactive,
                            mobile_or_xr && self.trackpad_mode,
                            v.adjust,
                            backdrop_dim_from_u8(self.cached_prefs.cinema_backdrop),
                        )
                        .with_video_hide_cursor(hide_cursor);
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
                        let next = match v.peer_privacy_pending {
                            Some((want, _)) => !want,
                            None => !v.peer_privacy_active,
                        };
                        v.set_peer_privacy(next);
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
                // 辅屏的按键由持有租约的主会话跟踪，须在关闭发送权限之前释放。
                self.send_viewer_input(self.active_viewer, VideoInput::FocusLost);
                if let Some(v) = self.current_viewer_mut() {
                    v.toggle_read_only();
                    let ro = v.read_only;
                    let _ = self.open_or_sync_panel(self.active_viewer, false);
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
                let idx = self.active_viewer;
                self.send_viewer_input(
                    idx,
                    VideoInput::Button {
                        button: 2,
                        pressed: true,
                    },
                );
                self.send_viewer_input(
                    idx,
                    VideoInput::Button {
                        button: 2,
                        pressed: false,
                    },
                );
            }
            MOD_CTRL => self.kbd_ctrl = !self.kbd_ctrl,
            MOD_ALT => self.kbd_alt = !self.kbd_alt,
            MOD_SHIFT => self.kbd_shift = !self.kbd_shift,
            MOD_META => self.kbd_meta = !self.kbd_meta,
            SEND_ESC => self.send_active_key_with_sticky(0x29),
            SEND_SUPER => self.send_active_key_with_sticky(0xE3),
            SEND_ANDROID_BACK => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_raw_key_tap(0x29);
                }
            }
            SEND_ANDROID_HOME => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_raw_key_tap(0xE3);
                }
            }
            SEND_ANDROID_RECENTS => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_raw_key_tap(0x65);
                }
            }
            SEND_ANDROID_NOTIF => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_raw_key_tap(0x68);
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
                if !self.mobile_kbd_open {
                    self.kbd_ctrl = false;
                    self.kbd_alt = false;
                    self.kbd_shift = false;
                    self.kbd_meta = false;
                }
                rf_platform::platform_backend().set_soft_keyboard(self.mobile_kbd_open);
            }
            TOGGLE_TOUCH_MODE => {
                self.trackpad_mode = !self.trackpad_mode;
                for i in 0..self.viewers.len() {
                    let _ = self.open_or_sync_panel(i, false);
                }
                self.bus.toast(if self.trackpad_mode {
                    "触控板模式：单指滑动移动光标 · 轻点左键 · 双击拖动 · 双指右键/滚轮"
                } else {
                    "直接触控/射线模式：点哪按哪 · 长按或双指右键 · 双指滚轮"
                });
            }
            SEND_ENTER => self.send_active_key_with_sticky(0x28),
            SEND_BACKSPACE => self.send_active_key_with_sticky(0x2A),
            SEND_TAB => self.send_active_key_with_sticky(0x2B),
            SEND_DEL => self.send_active_key_with_sticky(0x4C),
            SEND_RIGHT => self.send_active_key_with_sticky(0x4F),
            SEND_LEFT => self.send_active_key_with_sticky(0x50),
            SEND_DOWN => self.send_active_key_with_sticky(0x51),
            SEND_UP => self.send_active_key_with_sticky(0x52),
            SEND_HOME => self.send_active_key_with_sticky(0x4A),
            SEND_END => self.send_active_key_with_sticky(0x4D),
            SEND_PGUP => self.send_active_key_with_sticky(0x4B),
            SEND_PGDN => self.send_active_key_with_sticky(0x4E),
            SEND_SWITCH_APP => {
                if let Some(v) = self.current_viewer_mut() {
                    v.send_app_switch();
                }
            }
            TOGGLE_PROPS => {
                self.props_open = !self.props_open;
            }
            LAYOUT_AUTO | LAYOUT_SIDE | LAYOUT_TRIPTYCH | LAYOUT_FOCUS | LAYOUT_2X2
            | LAYOUT_3X2 | LAYOUT_STACKED => {
                let layout = match action {
                    LAYOUT_SIDE => GridLayout::SideBySide,
                    LAYOUT_TRIPTYCH => GridLayout::Triptych,
                    LAYOUT_FOCUS => GridLayout::FocusSide,
                    LAYOUT_2X2 => GridLayout::Grid2x2,
                    LAYOUT_3X2 => GridLayout::Grid3x2,
                    LAYOUT_STACKED => GridLayout::Stacked,
                    _ => GridLayout::Auto,
                };
                self.save_pref_edit(|prefs| {
                    prefs.grid_layout = grid_layout_to_str(layout).to_owned();
                });
                if self.viewers.len() > 1 {
                    self.grid_mode = true;
                }
                self.bus
                    .toast(format!("多屏布局：{}", grid_layout_label(layout)));
            }
            SCREEN_MOVE_LEFT => {
                if self.active_viewer > 0 && self.active_viewer < self.viewers.len() {
                    let prev = self.active_viewer - 1;
                    self.viewers.swap(prev, self.active_viewer);
                    self.active_viewer = prev;
                }
            }
            SCREEN_MOVE_RIGHT => {
                if self.active_viewer + 1 < self.viewers.len() {
                    let next = self.active_viewer + 1;
                    self.viewers.swap(self.active_viewer, next);
                    self.active_viewer = next;
                }
            }
            SCREEN_PROMOTE_MAIN => {
                if self.active_viewer > 0 && self.active_viewer < self.viewers.len() {
                    let v = self.viewers.remove(self.active_viewer);
                    self.viewers.insert(0, v);
                    self.active_viewer = 0;
                    self.bus.toast("已将当前屏幕置为主屏（左侧大屏槽位）");
                }
            }
            ADD_EXTRA_DISPLAY => self.queue_extra_displays(false),
            EXPAND_ALL_DISPLAYS => self.queue_extra_displays(true),
            POPOUT_PANEL => {
                let idx = self.active_viewer;
                if let Some(slot) = self.viewers.get(idx).and_then(|v| v.panel_slot) {
                    self.detach_panel(idx);
                    p.close_spatial_panel(slot);
                    self.bus.toast("已收回当前屏幕的 3D 独立空间窗口");
                } else if self.open_or_sync_panel(idx, true) {
                    self.bus.toast("已弹出独立 3D 空间窗口，可在空间中自由拖拽摆放与缩放");
                } else {
                    self.bus.toast("当前系统或窗口模式暂不支持弹出独立空间窗口");
                }
            }
            POPOUT_ALL_PANELS => {
                let mut opened = 0usize;
                for i in 0..self.viewers.len() {
                    if self.open_or_sync_panel(i, true) {
                        opened += 1;
                    }
                }
                self.bus
                    .toast(format!("已将 {opened} 块屏幕弹出为独立 3D 空间窗口"));
            }
            RECALL_ALL_PANELS => {
                for idx in 0..self.viewers.len() {
                    self.detach_panel(idx);
                }
                p.close_all_spatial_panels();
                self.bus.toast("已收回全部 3D 独立空间窗口");
            }
            CYCLE_GRID_GAP => {
                let next = match self.cached_prefs.grid_gap {
                    0 => 4,
                    1..=6 => 10,
                    7..=14 => 18,
                    _ => 0,
                };
                self.save_pref_edit(|prefs| prefs.grid_gap = next);
            }
            TOGGLE_GRID_HEADERS => {
                self.save_pref_edit(|prefs| prefs.grid_headers = !prefs.grid_headers);
            }
            CYCLE_BACKDROP => {
                let next = (self.cached_prefs.cinema_backdrop + 1) % 3;
                self.save_pref_edit(|prefs| prefs.cinema_backdrop = next);
            }
            CYCLE_STREAM_RES => {
                let next = self
                    .current_viewer()
                    .map_or(0, |v| match v.stream_max_width {
                        0 => 1280,
                        1..=1400 => 1920,
                        1401..=2100 => 2560,
                        2101..=3000 => 3840,
                        _ => 0,
                    });
                if let Some(v) = self.current_viewer_mut() {
                    v.stream_max_width = next;
                    v.apply_stream_config();
                }
                self.save_pref_edit(|prefs| prefs.stream_max_width = next);
            }
            CYCLE_STREAM_FPS => {
                let next = self.current_viewer().map_or(0, |v| match v.stream_fps {
                    0 => 30,
                    1..=45 => 60,
                    46..=68 => 72,
                    69..=84 => 90,
                    _ => 0,
                });
                if let Some(v) = self.current_viewer_mut() {
                    v.stream_fps = next;
                    v.apply_stream_config();
                }
                self.save_pref_edit(|prefs| prefs.stream_fps = next);
            }
            CYCLE_STREAM_BITRATE => {
                let next = self
                    .current_viewer()
                    .map_or(0, |v| match v.stream_bitrate_mbps {
                        0 => 4,
                        1..=8 => 12,
                        9..=18 => 24,
                        19..=32 => 40,
                        _ => 0,
                    });
                if let Some(v) = self.current_viewer_mut() {
                    v.stream_bitrate_mbps = next;
                    v.apply_stream_config();
                }
                self.save_pref_edit(|prefs| prefs.stream_bitrate_mbps = next);
            }
            TOGGLE_FILL => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.fill = !v.adjust.fill;
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            CYCLE_ZOOM => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.zoom = if v.adjust.zoom < 1.15 {
                        1.25
                    } else if v.adjust.zoom < 1.4 {
                        1.5
                    } else if v.adjust.zoom < 1.8 {
                        2.0
                    } else {
                        1.0
                    };
                    if v.adjust.zoom <= 1.01 {
                        v.adjust.pan_x = 0.0;
                        v.adjust.pan_y = 0.0;
                    }
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            ROTATE_CW => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.rotation_deg = (v.adjust.rotation_deg + 90) % 360;
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            PAN_LEFT | PAN_RIGHT | PAN_UP | PAN_DOWN | PAN_RESET => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    let max_pan = (0.5 - 0.5 / v.adjust.zoom.max(1.0)).max(0.0);
                    match action {
                        PAN_LEFT => v.adjust.pan_x = (v.adjust.pan_x - 0.08).clamp(-max_pan, max_pan),
                        PAN_RIGHT => v.adjust.pan_x = (v.adjust.pan_x + 0.08).clamp(-max_pan, max_pan),
                        PAN_UP => v.adjust.pan_y = (v.adjust.pan_y - 0.08).clamp(-max_pan, max_pan),
                        PAN_DOWN => v.adjust.pan_y = (v.adjust.pan_y + 0.08).clamp(-max_pan, max_pan),
                        _ => {
                            v.adjust.pan_x = 0.0;
                            v.adjust.pan_y = 0.0;
                        }
                    }
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            PRESET_STANDARD | PRESET_CODE | PRESET_CINEMA | PRESET_EYECARE
            | PRESET_HIGH_CONTRAST | RESET_VISUAL => {
                let idx = self.active_viewer;
                let (b, c, sat, temp, sharp, curv, toast) = match action {
                    PRESET_CODE => (0.0, 1.08, 1.0, 0.15, 0.90, 0.0, "已应用「代码锐利」视觉预设"),
                    PRESET_CINEMA => (0.02, 1.12, 1.22, -0.05, 0.35, 0.55, "已应用「影院鲜艳」视觉预设"),
                    PRESET_EYECARE => (-0.05, 0.96, 0.92, -0.75, 0.35, 0.0, "已应用「护眼夜读」暖色滤蓝光预设"),
                    PRESET_HIGH_CONTRAST => (0.04, 1.28, 1.05, 0.10, 0.85, 0.0, "已应用「高对比」清晰预设"),
                    _ => (0.0, 1.0, 1.0, 0.0, 0.42, 0.0, "已重置为「标准」画面参数"),
                };
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.brightness = b;
                    v.adjust.contrast = c;
                    v.adjust.saturation = sat;
                    v.adjust.color_temp = temp;
                    v.adjust.sharpness = sharp;
                    v.adjust.curvature = curv;
                    if action == RESET_VISUAL {
                        v.adjust.rotation_deg = 0;
                        v.adjust.zoom = 1.0;
                        v.adjust.pan_x = 0.0;
                        v.adjust.pan_y = 0.0;
                        v.adjust.fill = false;
                    }
                }
                self.save_pref_edit(|prefs| {
                    prefs.video_brightness = (b * 100.0).round() as i8;
                    prefs.video_contrast = (c * 100.0).round() as u8;
                    prefs.video_saturation = (sat * 100.0).round() as u8;
                    prefs.video_color_temp = (temp * 100.0).round() as i8;
                    prefs.video_sharpness = (sharp * 100.0).round() as u8;
                    prefs.video_curvature = (curv * 100.0).round() as u8;
                });
                let _ = self.open_or_sync_panel(idx, false);
                self.bus.toast(toast);
            }
            BRIGHT_DOWN | BRIGHT_UP => {
                let idx = self.active_viewer;
                let delta = if action == BRIGHT_UP { 0.05 } else { -0.05 };
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.brightness = (v.adjust.brightness + delta).clamp(-0.4, 0.4);
                    let val = (v.adjust.brightness * 100.0).round() as i8;
                    self.save_pref_edit(|prefs| prefs.video_brightness = val);
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            CONTRAST_DOWN | CONTRAST_UP => {
                let idx = self.active_viewer;
                let delta = if action == CONTRAST_UP { 0.05 } else { -0.05 };
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.contrast = (v.adjust.contrast + delta).clamp(0.7, 1.4);
                    let val = (v.adjust.contrast * 100.0).round() as u8;
                    self.save_pref_edit(|prefs| prefs.video_contrast = val);
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            SAT_DOWN | SAT_UP => {
                let idx = self.active_viewer;
                let delta = if action == SAT_UP { 0.1 } else { -0.1 };
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.saturation = (v.adjust.saturation + delta).clamp(0.5, 1.5);
                    let val = (v.adjust.saturation * 100.0).round() as u8;
                    self.save_pref_edit(|prefs| prefs.video_saturation = val);
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            CYCLE_COLOR_TEMP => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.color_temp = if v.adjust.color_temp > 0.2 {
                        -0.8
                    } else if v.adjust.color_temp < -0.55 {
                        -0.35
                    } else if v.adjust.color_temp < -0.1 {
                        0.0
                    } else {
                        0.4
                    };
                    let val = (v.adjust.color_temp * 100.0).round() as i8;
                    self.save_pref_edit(|prefs| prefs.video_color_temp = val);
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            CYCLE_SHARPNESS => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.sharpness = if v.adjust.sharpness <= 0.05 {
                        0.42
                    } else if v.adjust.sharpness <= 0.5 {
                        0.72
                    } else if v.adjust.sharpness <= 0.85 {
                        1.0
                    } else {
                        0.0
                    };
                    let val = (v.adjust.sharpness * 100.0).round() as u8;
                    self.save_pref_edit(|prefs| prefs.video_sharpness = val);
                }
            }
            CYCLE_CURVATURE => {
                let idx = self.active_viewer;
                if let Some(v) = self.viewers.get_mut(idx) {
                    v.adjust.curvature = if v.adjust.curvature <= 0.05 {
                        0.45
                    } else if v.adjust.curvature <= 0.65 {
                        1.0
                    } else {
                        0.0
                    };
                    let val = (v.adjust.curvature * 100.0).round() as u8;
                    self.save_pref_edit(|prefs| prefs.video_curvature = val);
                }
                let _ = self.open_or_sync_panel(idx, false);
            }
            CYCLE_UI_ZOOM => {
                let next = match self.cached_prefs.ui_zoom_pct {
                    0 => 85,
                    1..=92 => 100,
                    93..=108 => 115,
                    109..=120 => 125,
                    121..=132 => 140,
                    133..=150 => 160,
                    _ => 0,
                };
                self.save_pref_edit(|prefs| prefs.ui_zoom_pct = next);
            }
            CYCLE_XR_DEADZONE => {
                let next = match self.cached_prefs.xr_deadzone {
                    0 => 6,
                    1..=8 => 14,
                    9..=16 => 22,
                    _ => 0,
                };
                self.save_pref_edit(|prefs| prefs.xr_deadzone = next);
            }
            XR_SENS_DOWN | XR_SENS_UP => {
                let cur = self.cached_prefs.xr_sensitivity_pct;
                let next = if action == XR_SENS_UP {
                    cur.saturating_add(15).min(240)
                } else {
                    cur.saturating_sub(15).max(70)
                };
                self.save_pref_edit(|prefs| prefs.xr_sensitivity_pct = next);
            }
            CYCLE_WHEEL_SPEED => {
                let next = match self.cached_prefs.xr_wheel_pct {
                    0..=75 => 100,
                    76..=125 => 150,
                    126..=175 => 200,
                    _ => 50,
                };
                self.save_pref_edit(|prefs| prefs.xr_wheel_pct = next);
            }
            CYCLE_LONG_PRESS => {
                let next = match self.cached_prefs.xr_long_press_ms {
                    0..=350 => 450,
                    351..=550 => 650,
                    _ => 300,
                };
                self.save_pref_edit(|prefs| prefs.xr_long_press_ms = next);
            }
            CYCLE_THUMBSTICK_MODE => {
                let next = (self.cached_prefs.xr_thumbstick_mode + 1) % 3;
                self.save_pref_edit(|prefs| prefs.xr_thumbstick_mode = next);
                self.bus.toast(match next {
                    1 => "手柄摇杆：直接移动远端光标",
                    2 => "手柄摇杆：左摇杆光标 · 右摇杆滚动页面",
                    _ => "手柄摇杆：滚动远端画面与列表",
                });
            }
            TOGGLE_KEEP_SCREEN_ON => {
                self.save_pref_edit(|prefs| prefs.keep_screen_on = !prefs.keep_screen_on);
            }
            TOGGLE_HUD_STATS => {
                self.save_pref_edit(|prefs| prefs.show_hud_stats = !prefs.show_hud_stats);
            }
            FILES_UPLOAD_PICK => {
                if p.open_file_picker().is_ok() {
                    self.bus.toast("请在系统文件选择器中选取要上传的文件");
                } else {
                    self.bus.toast("当前平台不支持原生文件选择器，可直接拖放文件到窗口");
                }
            }
            FILES_OPEN_LAST => {
                if let Some(last) = self.current_viewer().and_then(|v| v.downloaded.last())
                    && p.open_local_file(&last.to_string_lossy()).is_err()
                {
                    self.bus.toast(format!("已保存至 {}", last.display()));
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
                    if cfg!(target_os = "android")
                        && p.permission(Permission::ScreenCapture) != PermissionState::Granted
                    {
                        let _ = p.request_permission(Permission::ScreenCapture);
                        self.bus.toast("已开启共享，请在系统弹窗中确认允许屏幕投射");
                    } else {
                        self.bus.toast("已开启本机桌面共享");
                    }
                }
            }
            REQ_SCREEN_CAPTURE => {
                if self.agent.listening().is_none() {
                    self.start_sharing();
                }
                if p.request_permission(Permission::ScreenCapture) {
                    self.bus.toast("请在系统弹窗中点击「立即开始」允许屏幕共享");
                } else {
                    self.bus.toast("当前无法调起系统投屏授权框，请返回前台重试");
                }
            }
            REQ_ACCESSIBILITY => {
                let is_headset = rf_platform::device_profile().form == FormFactor::Headset;
                let outcome = p.open_accessibility_settings();
                self.bus.toast(outcome.toast_message(is_headset));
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
                } else if let Some(i) = FOCUS_VIEWER.iter().position(|a| *a == other) {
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
        if self.bus.take_desktop_start_sharing() && self.agent.listening().is_none() {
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
            let next_ip = lan_addresses().into_iter().next();
            if next_ip != self.cached_local_ip {
                self.cached_local_ip = next_ip;
                // 切网 / 局域网 IP 变化：清空旧候选冷却、刷新账号目录与中继自注册，并立即唤醒待重连会话。
                rf_session::clear_target_cooldowns();
                if let Some(p) = &self.personal {
                    p.sync();
                }
                if let Some(id) = self.identity.clone() {
                    let w = self.waker.clone();
                    self.agent.with(|a| a.force_reconnect_relay(id, w));
                }
                if let Some(r) = &mut self.reconnect {
                    r.next_at = Instant::now();
                }
            }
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
        if self.connecting.is_none()
            && self.can_add_viewer()
            && let Some((fp, direct, disp_id)) = self.pending_extra_displays.pop_front()
        {
            self.dial_extra_display(fp, direct, disp_id);
        }
        self.viewer_tick();
        let plat = platform();
        let want_keep = self.cached_prefs.keep_screen_on && !self.viewers.is_empty();
        if want_keep != self.keep_screen_on_applied {
            self.keep_screen_on_applied = want_keep;
            plat.set_keep_screen_on(want_keep);
        }
        let picked = plat.drain_picked_files();
        if !picked.is_empty() {
            let n = picked.len();
            self.files_dropped(PAGE, picked);
            self.bus.toast(format!("已开始上传 {n} 个文件…"));
        }
        if plat.supports_spatial_panels() {
            let now = Instant::now();
            for idx in 0..self.viewers.len() {
                let v = &mut self.viewers[idx];
                let attached = v.panel_slot.is_some();
                let _ = sync_viewer_spatial_panel(v, &plat, now);
                if attached && v.panel_slot.is_none() {
                    self.send_viewer_input(idx, VideoInput::FocusLost);
                }
            }
            for ev in plat.drain_spatial_panel_events() {
                match ev {
                    SpatialPanelEvent::PointerMove { slot, x, y } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.send_viewer_input(idx, VideoInput::PointerMove { x, y });
                        }
                    }
                    SpatialPanelEvent::Button {
                        slot,
                        button,
                        pressed,
                    } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.send_viewer_input(idx, VideoInput::Button { button, pressed });
                        }
                    }
                    SpatialPanelEvent::Wheel { slot, dx, dy } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.send_viewer_input(idx, VideoInput::Wheel { dx, dy });
                        }
                    }
                    SpatialPanelEvent::Key {
                        slot,
                        usage,
                        pressed,
                    } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.send_viewer_input(idx, VideoInput::Key { usage, pressed });
                        }
                    }
                    SpatialPanelEvent::Text { slot, text } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.send_viewer_input(idx, VideoInput::Text(text));
                        }
                    }
                    SpatialPanelEvent::Focused { slot } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.select_viewer(idx);
                        }
                    }
                    SpatialPanelEvent::Closed { slot } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            self.detach_panel(idx);
                        }
                    }
                    SpatialPanelEvent::AdjustProp { slot, kind, delta } => {
                        if let Some(idx) = self.viewers.iter().position(|v| v.panel_slot == Some(slot)) {
                            let step = f32::from(delta);
                            let v = &mut self.viewers[idx];
                            match kind {
                                SpatialPanelPropKind::Brightness => {
                                    v.adjust.brightness =
                                        (v.adjust.brightness + step * 0.05).clamp(-0.4, 0.4);
                                }
                                SpatialPanelPropKind::Contrast => {
                                    v.adjust.contrast =
                                        (v.adjust.contrast + step * 0.05).clamp(0.7, 1.4);
                                }
                                SpatialPanelPropKind::Zoom => {
                                    v.adjust.zoom = if delta > 0 {
                                        (v.adjust.zoom + 0.25).min(2.5)
                                    } else if delta < 0 {
                                        (v.adjust.zoom - 0.25).max(1.0)
                                    } else if v.adjust.zoom < 1.15 {
                                        1.25
                                    } else if v.adjust.zoom < 1.4 {
                                        1.5
                                    } else if v.adjust.zoom < 1.8 {
                                        2.0
                                    } else {
                                        1.0
                                    };
                                    if v.adjust.zoom <= 1.01 {
                                        v.adjust.pan_x = 0.0;
                                        v.adjust.pan_y = 0.0;
                                    }
                                }
                                SpatialPanelPropKind::Rotate => {
                                    let turns = if delta < 0 { 270 } else { 90 };
                                    v.adjust.rotation_deg = (v.adjust.rotation_deg + turns) % 360;
                                }
                                SpatialPanelPropKind::ToggleFitFill => {
                                    v.adjust.fill = !v.adjust.fill;
                                }
                                SpatialPanelPropKind::ToggleTrackpad => {
                                    self.trackpad_mode = !self.trackpad_mode;
                                }
                                SpatialPanelPropKind::ToggleKeyboard => {
                                    self.mobile_kbd_open = !self.mobile_kbd_open;
                                }
                                SpatialPanelPropKind::CycleColorTemp => {
                                    v.adjust.color_temp = if v.adjust.color_temp > 0.2 {
                                        -0.8
                                    } else if v.adjust.color_temp < -0.55 {
                                        -0.35
                                    } else if v.adjust.color_temp < -0.1 {
                                        0.0
                                    } else {
                                        0.4
                                    };
                                }
                                SpatialPanelPropKind::Reset => {
                                    v.adjust = VideoAdjust::default();
                                }
                                SpatialPanelPropKind::TogglePrivacy => {
                                    if v.granted.contains(Capability::Input) {
                                        let next = match v.peer_privacy_pending {
                                            Some((want, _)) => !want,
                                            None => !v.peer_privacy_active,
                                        };
                                        v.set_peer_privacy(next);
                                    } else {
                                        self.bus.toast("当前为只读观看会话，无法切换远端隐私黑屏");
                                    }
                                }
                                SpatialPanelPropKind::CycleCurvature => {
                                    v.adjust.curvature = if v.adjust.curvature < 0.15 {
                                        0.35
                                    } else if v.adjust.curvature < 0.55 {
                                        0.7
                                    } else {
                                        0.0
                                    };
                                }
                                SpatialPanelPropKind::Saturation => {
                                    v.adjust.saturation = if delta != 0 {
                                        (v.adjust.saturation + step * 0.1).clamp(0.5, 1.5)
                                    } else if v.adjust.saturation < 0.9 {
                                        1.0
                                    } else if v.adjust.saturation < 1.15 {
                                        1.25
                                    } else {
                                        0.8
                                    };
                                }
                            }
                            let _ = self.open_or_sync_panel(idx, false);
                        }
                    }
                }
            }
        }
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
            if let Some(msg) = v.privacy_feedback.take() {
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
        let idx = self.active_viewer;
        if self.kbd_ctrl || self.kbd_alt || self.kbd_shift || self.kbd_meta {
            match &input {
                VideoInput::Text(s) if s.chars().count() == 1 => {
                    if let Some(ch) = s.chars().next()
                        && let Some((usage, shift)) = crate::viewer::ascii_char_to_hid(ch)
                    {
                        self.kbd_shift |= shift;
                        self.send_active_key_with_sticky(usage);
                        return;
                    }
                }
                VideoInput::Key {
                    usage,
                    pressed: true,
                } if !matches!(*usage, 0xE0..=0xE7) => {
                    self.send_active_key_with_sticky(*usage);
                    return;
                }
                _ => {}
            }
        }
        self.send_viewer_input(idx, input);
    }

    fn platform_shortcut(&mut self, _page: PageId, shortcut: UiShortcut) {
        match shortcut {
            UiShortcut::PrevScreen => {
                if self.viewers.len() > 1 {
                    let prev = if self.active_viewer == 0 {
                        self.viewers.len() - 1
                    } else {
                        self.active_viewer - 1
                    };
                    self.select_viewer(prev);
                    if let Some(v) = self.current_viewer() {
                        let (name, _, _) = self.viewer_meta(v);
                        self.bus.toast(format!("已切换焦点屏幕：{name}"));
                    }
                }
            }
            UiShortcut::NextScreen => {
                if self.viewers.len() > 1 {
                    let next = (self.active_viewer + 1) % self.viewers.len();
                    self.select_viewer(next);
                    if let Some(v) = self.current_viewer() {
                        let (name, _, _) = self.viewer_meta(v);
                        self.bus.toast(format!("已切换焦点屏幕：{name}"));
                    }
                }
            }
            UiShortcut::ToggleKeyboard => self.act(PAGE, SHOW_SOFT_KBD),
            UiShortcut::TogglePropsPanel => {
                self.props_open = !self.props_open;
            }
            UiShortcut::ToggleLayout => {
                let next = next_grid_layout(grid_layout_from_str(&self.cached_prefs.grid_layout));
                self.save_pref_edit(|prefs| prefs.grid_layout = grid_layout_to_str(next).to_owned());
                if self.viewers.len() > 1 {
                    self.grid_mode = true;
                }
                let lbl = grid_layout_label(next);
                self.bus.toast(format!("多屏布局：{lbl}"));
            }
            UiShortcut::RightClick => self.act(PAGE, SEND_RIGHT_CLICK),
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
                FormFactor::Headset => {
                    "本人电脑可直接看到并一键连接本头显；首次查看自动弹出系统投屏授权"
                }
                FormFactor::Phone | FormFactor::Tablet => {
                    "本人电脑可直接看到并一键连接本机；开启无障碍服务后支持远程触控操作"
                }
            };
            view = view.toggle(
                "允许其他设备远程查看本机屏幕",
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
                    if cfg!(target_os = "android")
                        && platform().permission(Permission::ScreenCapture)
                            != PermissionState::Granted
                    {
                        let _ = platform().request_permission(Permission::ScreenCapture);
                        self.bus.toast("已开启本机屏幕共享，请在系统弹窗中确认授权");
                    } else {
                        self.bus.toast("已开启本机桌面共享");
                    }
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
        self.bus.set_stream_telemetry(None);
        self.bus
            .set_remote_busy(rf_plugin::BUSY_DESKTOP_VIEWER, false);
        self.bus
            .set_remote_busy(rf_plugin::BUSY_DESKTOP_AGENT, false);
        if self.bus.is_update_restarting() {
            self.save_update_restore_state();
        }
        self.reconnect = None;
        self.pending_restore.clear();
        if self.keep_screen_on_applied {
            self.keep_screen_on_applied = false;
            platform().set_keep_screen_on(false);
        }
        self.disconnect_all();
        self.lan_dock = None;
        self.agent.stop();
    }
}

/// 独立 3D 空间面板异步拉起宽限期：Horizon OS `startActivity` 创建 `RustFlowsPanelActivity`
/// 可能需要 100–600ms，宽限期内绝不能因 `is_spatial_panel_open` 暂为 `false` 而提前清空槽位。
pub(crate) const PANEL_LAUNCH_GRACE: Duration = Duration::from_millis(2_500);

/// 同步单个 `Viewer` 与独立 3D 空间面板的生命周期与画面推帧（仅推帧真实成功才推进 `panel_pushed_seq`）。
pub(crate) fn sync_viewer_spatial_panel(
    v: &mut Viewer,
    plat: &dyn PlatformBackend,
    now: Instant,
) -> bool {
    let Some(slot) = v.panel_slot else {
        return false;
    };
    let in_launch_grace = v
        .panel_launch_at
        .is_some_and(|at| now.saturating_duration_since(at) < PANEL_LAUNCH_GRACE);
    if !plat.is_spatial_panel_open(slot) {
        if !in_launch_grace {
            reset_panel_slot(v);
        }
        return false;
    }
    let buf = v.surface.lock();
    if buf.seq != v.panel_pushed_seq
        && buf.width > 0
        && buf.height > 0
        && buf.pixels.len() >= (buf.width as usize) * (buf.height as usize) * 4
    {
        let pushed = if v.panel_pushed_seq == 0 || v.panel_dirty_full || v.panel_dirty_rects.is_empty() {
            plat.push_spatial_panel_frame(slot, buf.width, buf.height, &buf.pixels)
        } else {
            plat.push_spatial_panel_frame_rects(
                slot,
                buf.width,
                buf.height,
                &buf.pixels,
                &v.panel_dirty_rects,
            )
        };
        if pushed {
            v.panel_pushed_seq = buf.seq;
            v.panel_launch_at = None;
            v.panel_dirty_full = false;
            v.panel_dirty_rects.clear();
            return true;
        }
        return false;
    }
    false
}

fn reset_panel_slot(v: &mut Viewer) {
    v.panel_slot = None;
    v.panel_launch_at = None;
    v.panel_pushed_seq = 0;
    v.panel_dirty_full = true;
    v.panel_dirty_rects.clear();
}

#[cfg(test)]
mod tests;
