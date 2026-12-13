//! 远程桌面插件（README §5）。
//!
//! - 观看端：在所有平台上可用（包括手机和 Meta Quest），解码对方画面并把画面上的鼠标、键盘
//!   转发给对方；
//! - 被控端：在能采集屏幕的平台上（目前为 macOS）默认开启，按图块编码推送画面，可以注入键鼠；
//! - 同一 GitHub/Gitee 账号的设备之间直接连接；其他设备只需输入 IP，首次核对验证码，被控端
//!   每次需要本机同意（连接、同意与信任由 rf-session 与 rf-personal 提供）。

mod stream;
mod viewer;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use rf_link::{Fingerprint, Identity, LinkError, RelayService};
use rf_personal::{DeviceRecord, Personal, lan_addresses};
use rf_platform::{FormFactor, PlatformBackend};
use rf_plugin::{
    ActionId, Badge, Capability, CapabilitySet, DeviceKind, FieldId, Manifest, Maturity, PageIcon,
    PageId, PageSpec, Plugin, Tile, Tone, VideoInput, View, Waker,
};
use rf_session::{
    Agent, AgentOptions, AllowedControllers, Connecting, KnownPeers, Prefs, RelayTarget,
    connect_in_background, connect_with_relay, normalize_addr, prefs_path,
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
const REVERIFY: ActionId = ActionId("desktop-reverify");
const ALLOW: ActionId = ActionId("desktop-allow");
const DENY: ActionId = ActionId("desktop-deny");
const DROP_PEER: ActionId = ActionId("desktop-drop");
const TOGGLE_SHARE: ActionId = ActionId("desktop-share");
const VIEW_DEVICE: [ActionId; 8] = [
    ActionId("desktop-device-0"),
    ActionId("desktop-device-1"),
    ActionId("desktop-device-2"),
    ActionId("desktop-device-3"),
    ActionId("desktop-device-4"),
    ActionId("desktop-device-5"),
    ActionId("desktop-device-6"),
    ActionId("desktop-device-7"),
];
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

/// 远程桌面服务：必须能提供画面，键鼠视系统能力授予；剪贴板与文件按本机偏好授予。
const AGENT: AgentOptions = AgentOptions {
    grantable: CapabilitySet::EMPTY
        .with(Capability::View)
        .with(Capability::Input)
        .with(Capability::ClipboardIn)
        .with(Capability::ClipboardOut)
        .with(Capability::FileIn),
    required: Capability::View,
    thread_name: "rf-desktop-listen",
};

struct DesktopPlugin {
    data_dir: PathBuf,
    identity: Option<Arc<Identity>>,
    identity_error: Option<String>,
    waker: Option<Waker>,
    personal: Option<Personal>,
    agent: Agent,
    share_off: bool,
    auto_share: bool,
    known: KnownPeers,
    allowed: AllowedControllers,
    addr: String,
    connecting: Option<Connecting>,
    session_addr: Option<String>,
    mismatch: Option<String>,
    viewer: Option<Viewer>,
    message: Option<String>,
    decoder: Option<DecoderFactory>,
    /// 本机收到的文件（最新的在后）。
    received: Vec<PathBuf>,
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
    Box::new(DesktopPlugin::new(data_dir, personal, real_media()))
}

impl DesktopPlugin {
    fn new(data_dir: PathBuf, personal: Option<Personal>, media: Media) -> Self {
        let share_off = share_off_path(&data_dir).exists();
        let decoder = media.decoder.clone();
        let agent = Agent::new(AGENT)
            .with_view(Box::new(move |link, displays| {
                stream::start(link, displays, media.clone())
            }))
            .with_transfers(
                rf_session::prefs_path(&data_dir),
                rf_session::downloads_dir(&data_dir),
            );
        Self {
            known: KnownPeers::load(data_dir.join("devices").join("known.txt")),
            allowed: AllowedControllers::load(data_dir.join("devices").join("allowed.txt")),
            data_dir,
            identity: None,
            identity_error: None,
            waker: None,
            personal,
            agent,
            share_off,
            auto_share: !share_off,
            addr: String::new(),
            connecting: None,
            session_addr: None,
            mismatch: None,
            viewer: None,
            message: None,
            decoder,
            received: Vec::new(),
        }
    }

    fn identity(&mut self) -> Option<Arc<Identity>> {
        if self.identity.is_none() && self.identity_error.is_none() {
            match Identity::load_or_create(&self.data_dir.join("identity")) {
                Ok(id) => self.identity = Some(Arc::new(id)),
                Err(e) => self.identity_error = Some(e.to_string()),
            }
        }
        self.identity.clone()
    }

    fn start_sharing(&mut self) {
        if !can_share() {
            return;
        }
        let Some(id) = self.identity() else {
            return;
        };
        self.agent.start(&id, self.waker.clone(), DEFAULT_PORT);
        if self.agent.listening().is_none() {
            self.agent.message = None;
            self.agent.start(&id, self.waker.clone(), 0);
        }
        if let Some(addr) = self.agent.listening() {
            self.sync_relay(&id);
            if let Some(p) = &self.personal {
                p.set_service("desktop", Some(addr.port()));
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
                RelayService::Desktop,
                relay,
                token,
            );
        }
    }

    fn stop_sharing(&mut self) {
        self.agent.stop();
        if let Some(p) = &self.personal {
            p.set_service("desktop", None);
        }
        self.share_off = true;
        let path = share_off_path(&self.data_dir);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, b"");
    }

    /// 同一账号中提供远程桌面的设备。
    fn my_devices(&self) -> Vec<DeviceRecord> {
        let local_relay = Prefs::load(&prefs_path(&self.data_dir)).relay_addr();
        let mut d: Vec<DeviceRecord> = self
            .personal
            .as_ref()
            .map(|p| p.view().devices)
            .unwrap_or_default()
            .into_iter()
            .filter(|d| {
                d.services.contains_key("desktop")
                    && (!d.addrs.is_empty() || d.relay.is_some() || local_relay.is_some())
            })
            .collect();
        d.truncate(VIEW_DEVICE.len());
        d
    }

    fn busy(&self) -> bool {
        self.viewer.is_some() || self.connecting.is_some()
    }

    fn connect(&mut self, reverify: bool) {
        if self.busy() {
            return;
        }
        let Some(identity) = self.identity() else {
            return;
        };
        let Some(addr) = normalize_addr(&self.addr, DEFAULT_PORT) else {
            self.message = Some("请输入对方地址，例如 192.168.1.20".to_owned());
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
                self.message = None;
            }
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    fn connect_device(&mut self, index: usize) {
        if self.busy() {
            return;
        }
        let Some(device) = self.my_devices().into_iter().nth(index) else {
            return;
        };
        let (Some(identity), Ok(fp)) = (self.identity(), Fingerprint::parse(&device.fingerprint))
        else {
            return;
        };
        let port = device
            .services
            .get("desktop")
            .copied()
            .unwrap_or(DEFAULT_PORT);
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let targets = device
            .addrs
            .iter()
            .filter_map(|a| normalize_addr(&format!("{a}:{port}"), DEFAULT_PORT))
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
        match connect_with_relay(
            targets,
            relay,
            identity,
            Some(fp),
            self.waker.clone(),
            String::new(),
        ) {
            Ok(c) => {
                self.connecting = Some(c);
                self.message = None;
            }
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    fn disconnect(&mut self) {
        if let Some(mut v) = self.viewer.take() {
            v.disconnect();
        }
        self.connecting = None;
    }

    /// 本人的设备请求查看本机：本机允许时直接同意。
    fn accept_own_device(&mut self) {
        let Some(personal) = &self.personal else {
            return;
        };
        let Some(fp) = self
            .agent
            .conn
            .as_ref()
            .filter(|c| c.prompt.is_some())
            .map(|c| c.peer_fingerprint())
        else {
            return;
        };
        match personal.auto_accept(fp) {
            Some(device) => {
                if let Some(conn) = &mut self.agent.conn {
                    conn.trusted = Some(device.name);
                }
                let _ = self.agent.take_attention();
                self.agent.decide(true, &platform());
            }
            None if personal.same_account(fp).is_none() => {
                personal.sync_if_stale(Duration::from_secs(20));
            }
            None => {}
        }
    }

    fn viewer_tick(&mut self) {
        if let Some(pending) = &self.connecting {
            match pending.rx.try_recv() {
                Ok(Ok(link)) => {
                    self.session_addr = Some(pending.addr.clone()).filter(|a| !a.is_empty());
                    self.connecting = None;
                    let swap = rf_session::Prefs::load(&rf_session::prefs_path(&self.data_dir))
                        .swap_shortcut_keys;
                    self.viewer = Some(Viewer::new(Arc::new(link), self.decoder.clone(), swap));
                }
                Ok(Err(LinkError::FingerprintMismatch)) if pending.addr.is_empty() => {
                    self.connecting = None;
                    self.message = Some("该地址上现在是另一台设备，请稍后再试".to_owned());
                }
                Ok(Err(LinkError::FingerprintMismatch)) => {
                    self.mismatch = Some(pending.addr.clone());
                    self.connecting = None;
                }
                Ok(Err(e)) => {
                    self.connecting = None;
                    self.message = Some(e.to_string());
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        let Some(v) = &mut self.viewer else {
            return;
        };
        let p = platform();
        while let Some(event) = v.link().try_recv() {
            v.on_link(event, &p);
        }
        v.tick(&p);
        if v.active
            && let Some(addr) = self.session_addr.take()
            && let Err(e) = self.known.remember(&addr, v.link().peer_fingerprint())
        {
            self.message = Some(format!("无法保存已知设备：{e}"));
        }
        if let Some(reason) = v.closed.clone() {
            self.viewer = None;
            self.message = Some(reason);
        }
    }

    fn peer_name(&self, fp: Fingerprint, ip: String) -> String {
        self.personal
            .as_ref()
            .and_then(|p| p.same_account(fp))
            .map_or(ip, |d| d.name)
    }

    fn incoming(&self, mut view: View) -> View {
        if let Some(conn) = &self.agent.conn {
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
                    vec![("断开".to_owned(), DROP_PEER, false)],
                );
            }
        }
        if let Some(m) = &self.agent.message {
            view = view.notice(Tone::Neutral, m.clone(), "", None, vec![]);
        }
        if let Some(rx) = self.agent.conn.as_ref().and_then(|c| c.files.as_ref()) {
            for (name, got, total) in rx.progress() {
                let pct = (got * 100).checked_div(total).unwrap_or(100);
                view = view.summary(
                    Badge::new("接收中", Tone::Accent),
                    format!("{name} · {pct}%"),
                );
            }
        }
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

    /// 发送文件的进度与结果（最近 3 个）。
    fn transfers(&self, mut view: View) -> View {
        let Some(v) = &self.viewer else {
            return view;
        };
        if v.can_send_files() {
            view =
                view.text("把文件拖到窗口中即可发送给对方，保存在对方的 下载/RustFlows 文件夹。");
        }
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

    fn home(&self) -> View {
        let mut view = View::new();
        if let (None, Some(e)) = (&self.identity, &self.identity_error) {
            return view.notice(Tone::Negative, "无法读取本机身份", e.clone(), None, vec![]);
        }
        view = self.incoming(view);
        if let Some(v) = &self.viewer {
            let name = self.peer_name(
                v.link().peer_fingerprint(),
                v.link().remote_addr().ip().to_string(),
            );
            if v.active {
                let hint = if v.granted.contains(Capability::Input) {
                    "点击画面后可以用键盘和鼠标操作；点击画面外松开键盘。"
                } else {
                    "对方只允许查看。"
                };
                let codec = if v.h264_frames > 0 {
                    "H.264"
                } else {
                    "图块编码"
                };
                let path = v.link().path_kind().label();
                view = view.summary(
                    Badge::new(format!("已连接 · {path}"), Tone::Positive),
                    format!("{name} · {codec} · {hint}"),
                );
                if v.displays.len() > 1 {
                    for (i, s) in v.displays.iter().enumerate().take(DISPLAY.len()) {
                        let label = if s.primary {
                            format!("显示器 {}（主）", i + 1)
                        } else {
                            format!("显示器 {}", i + 1)
                        };
                        view = view.button(label, DISPLAY[i], v.display == Some(s.id));
                    }
                }
                view = view.button("断开", DISCONNECT, false);
                view = self.transfers(view).video(v.surface.clone());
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
            view = view.notice(Tone::Accent, "正在连接…", "", None, vec![]);
            return self.messages(view);
        }
        let devices = self.my_devices();
        view = view.section("我的设备");
        if devices.is_empty() {
            view = view.text(if self.personal.as_ref().is_some_and(|p| !p.view().accounts.is_empty()) {
                "同一账号中还没有其他可以查看的设备。在其他电脑上打开 RustFlows 后会出现在这里。"
            } else {
                "在这台电脑上用 git 或 gh 登录 GitHub / Gitee 后，同一账号的设备会出现在这里，可以直接查看。"
            });
        } else {
            let tiles = devices
                .iter()
                .enumerate()
                .map(|(i, d)| Tile {
                    kind: DeviceKind::guess(&d.os),
                    title: d.name.clone(),
                    detail: format!(
                        "{} · {}",
                        d.os,
                        d.addrs.first().cloned().unwrap_or_default()
                    ),
                    online: None,
                    badge: None,
                    action: Some(("查看".to_owned(), VIEW_DEVICE[i])),
                    highlight: false,
                })
                .collect();
            view = view.tiles(tiles);
        }
        view = view
            .section("连接其他设备")
            .field_button(
                ADDR,
                "",
                self.addr.clone(),
                "对方的 IP，例如 192.168.1.20",
                "连接",
                CONNECT,
            )
            .text("第一次连接时两边会显示同一个验证码，之后自动识别这台设备。");
        if let Some(addr) = &self.mismatch {
            view = view.notice(
                Tone::Negative,
                format!("{addr} 上的设备和上次不是同一台"),
                "如果对方重装过系统或换了设备，可以重新验证；否则可能有人在冒充对方。",
                None,
                vec![("重新验证".to_owned(), REVERIFY, false)],
            );
        }
        if let Some(addr) = self.agent.listening() {
            let ip = lan_addresses().into_iter().next().unwrap_or_default();
            let port = if addr.port() == DEFAULT_PORT {
                String::new()
            } else {
                format!("，端口 {}", addr.port())
            };
            view = view.text(format!("其他设备输入 {ip}{port} 可以请求查看这台电脑。"));
        }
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
            CONNECT => self.connect(false),
            REVERIFY => self.connect(true),
            DISCONNECT => self.disconnect(),
            ALLOW => {
                if let Some(fp) = self.agent.conn.as_ref().map(|c| c.peer_fingerprint())
                    && let Err(e) = self.allowed.insert(fp)
                {
                    self.agent.message = Some(format!("无法保存允许记录：{e}"));
                }
                self.agent.decide(true, &p);
            }
            DENY => self.agent.decide(false, &p),
            DROP_PEER => self.agent.disconnect(),
            other => {
                if let Some(i) = VIEW_DEVICE.iter().position(|a| *a == other) {
                    self.connect_device(i);
                } else if let Some(i) = DISPLAY.iter().position(|a| *a == other)
                    && let Some(v) = &mut self.viewer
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
        }
    }

    fn tick(&mut self, _now_ms: u64) {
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
        self.accept_own_device();
        if let Some(rx) = self.agent.conn.as_mut().and_then(|c| c.files.as_mut()) {
            self.received.append(&mut rx.saved);
        }
        self.viewer_tick();
    }

    fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn files_dropped(&mut self, _page: PageId, paths: Vec<PathBuf>) {
        let Some(v) = &mut self.viewer else {
            self.message = Some("连接到对方后，把文件拖到窗口中即可发送".to_owned());
            return;
        };
        for p in paths {
            if let Err(e) = v.send_file(&p) {
                self.message = Some(format!("无法发送 {}：{e}", p.display()));
            }
        }
    }

    fn video_input(&mut self, _page: PageId, input: VideoInput) {
        if let Some(v) = &mut self.viewer {
            v.input(input);
        }
    }

    fn wants_attention(&mut self) -> bool {
        self.agent.take_attention()
    }

    fn settings(&mut self) -> Option<(String, View)> {
        if !can_share() {
            return None;
        }
        let detail = match rf_platform::device_profile().form {
            FormFactor::Computer => "你的设备直接连接；其他设备需要你在这里同意",
            _ => "",
        };
        Some((
            "远程桌面".to_owned(),
            View::new().toggle(
                "允许其他设备查看这台电脑的屏幕",
                detail,
                self.agent.listening().is_some(),
                TOGGLE_SHARE,
            ),
        ))
    }

    fn settings_act(&mut self, action: ActionId) {
        if action == TOGGLE_SHARE {
            if self.agent.listening().is_some() {
                self.stop_sharing();
            } else {
                self.start_sharing();
            }
        }
    }

    fn stop(&mut self) {
        self.disconnect();
        self.agent.stop();
    }
}

#[cfg(test)]
mod tests;
