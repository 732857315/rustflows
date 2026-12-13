//! 被控端：监听加密连接，每个连接都需要本机同意（或由上层按账号直接同意），同意后按授予的
//! 能力服务对方：注入键鼠、提供屏幕画面。
//!
//! - 同一时间只服务一个控制端；已有会话时新的连接直接关闭；
//! - 输入经 rf-core 会话的序号检查、看门狗和按键账本后才注入；断线、超时或会话结束时释放全部按键；
//! - 授予的能力 = 对方请求 ∩ 本机系统允许 ∩ 本服务可授予；缺少本服务必需的能力时拒绝；
//! - 会话激活后告知对方本机的全部显示器，变化时再次告知；授予画面时由上层提供的
//!   [`ViewStarter`] 开始推送画面，会话结束时停止。

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_core::{AgentOutput, AgentSession, ConsentDecision, LeaseArbiter, SessionId};
use rf_input::InputEvent;
use rf_link::{
    ChannelKind, Fingerprint, Identity, Link, LinkEvent, Listener, PathKind, RelayService,
    RelayStandby, Waker,
};
use rf_platform::{InputInjector, Os, PlatformBackend};
use rf_proto::msg::CloseReason;
use rf_proto::{Capability, CapabilitySet};

use crate::clipboard::{ClipboardSync, is_clipboard_message};
use crate::close_text;
use crate::file_browser::{
    FileBrowserMsg, decode_file_browser, encode_list_resp, is_file_browser_message, list_local_dir,
};
use crate::files::{FileReceiver, Outbox};
use crate::prefs::Prefs;
use crate::remote_settings::{
    RemoteSettingsHost, RemoteSettingsMsg, apply_local_patch, build_local_snapshot,
    decode_remote_settings, encode_remote_settings_state, encode_remote_settings_update_resp,
    is_remote_settings_message,
};
use crate::screen::{Screen, local_screens};
use crate::ssh_tunnel::{AgentSshForwarder, LoopbackAddr};
use crate::wire;

/// 被控期间检查本机显示器变化的间隔。
const DISPLAY_POLL: Duration = Duration::from_secs(2);

/// 正在向控制端推送的画面。丢弃即停止。
pub trait ViewStream: Send {
    /// 控制端在数据通道上发来的消息（例如切换显示器）。
    fn on_data(&mut self, _payload: &[u8]) {}
}

/// 授予画面后开始推送：参数为连接与本机显示器。
pub type ViewStarter =
    Box<dyn FnMut(Arc<Link>, &[Screen]) -> Result<Box<dyn ViewStream>, String> + Send>;

/// 一项被控服务的配置。
#[derive(Debug, Clone, Copy)]
pub struct AgentOptions {
    /// 本服务可以授予的能力。
    pub grantable: CapabilitySet,
    /// 本服务必需的能力：不能授予时拒绝连接。
    pub required: Capability,
    /// 监听线程名。
    pub thread_name: &'static str,
}

struct ListenerHandle {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    has_v6: bool,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 连接一次自己，唤醒阻塞在 accept 上的线程。
        let _ = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], self.addr.port())));
        if self.has_v6 {
            let _ = TcpStream::connect(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], self.addr.port())));
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// 一个控制端连接。
pub struct AgentConn {
    link: Arc<Link>,
    session: AgentSession,
    start: Instant,
    injector: Option<Box<dyn InputInjector>>,
    view: Option<Box<dyn ViewStream>>,
    /// 等待本机同意的能力请求。
    pub prompt: Option<CapabilitySet>,
    /// 会话已激活。
    pub active: bool,
    /// 授予的能力。
    pub granted: CapabilitySet,
    /// 已注入的输入事件数。
    pub injected: u64,
    /// 对方是本人的设备时为它的名称（已直接同意）。
    pub trusted: Option<String>,
    /// 对方是否属于同一 Git 账号下的本人设备（由上层按已认证公钥指纹设置；跨账号共享设备必须为 false）。
    pub same_account: bool,
    /// 承载断开的原因，用于提示。
    lost: Option<String>,
    /// 本机全部显示器。
    displays: Vec<Screen>,
    displays_polled: Instant,
    /// 剪贴板同步（授予剪贴板能力时）。
    clipboard: Option<ClipboardSync>,
    /// 接收文件（授予文件能力时）。
    pub files: Option<FileReceiver>,
    /// 向控制端回传文件（授予 `FileOut` 能力时响应远端文件下载）。
    outbox: Outbox,
    /// 受限回环 SSH 转发器（授予 `SshForward` 且配置了回环目标时）。
    ssh: Option<AgentSshForwarder>,
}

impl std::fmt::Debug for AgentConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConn")
            .field("peer", &self.link.peer_fingerprint())
            .field("active", &self.active)
            .field("granted", &self.granted)
            .finish_non_exhaustive()
    }
}

impl AgentConn {
    /// 对方的公钥指纹。
    pub fn peer_fingerprint(&self) -> Fingerprint {
        self.link.peer_fingerprint()
    }

    /// 本连接的验证码，与控制端显示的相同。
    pub fn code(&self) -> String {
        self.link.verification_code()
    }

    /// 对方地址（IP）或跨网路径标识。
    pub fn remote(&self) -> String {
        match self.link.path_kind() {
            PathKind::Direct => self.link.remote_addr().ip().to_string(),
            PathKind::P2p => format!("P2P {}", self.link.remote_addr().ip()),
            PathKind::Relay => format!("经中继 {}", self.link.remote_addr().ip()),
            PathKind::Git => "经 Git 密文通道".to_owned(),
        }
    }

    /// 连接路径（直连或中继）。
    pub fn path_kind(&self) -> PathKind {
        self.link.path_kind()
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }
}

/// 被控端状态。
pub struct Agent {
    options: AgentOptions,
    view_starter: Option<ViewStarter>,
    /// 偏好文件与接收文件的目录。
    prefs_path: Option<std::path::PathBuf>,
    files_dir: Option<std::path::PathBuf>,
    /// 远程设置管理宿主回调（提供本机名、账号自动同意开关读写与中继变更通知）。
    remote_settings_host: Option<Arc<dyn RemoteSettingsHost>>,
    /// 允许转发的本机回环 SSH 目标（默认关闭）。
    ssh_forward: Option<LoopbackAddr>,
    listener: Option<ListenerHandle>,
    incoming_tx: Option<Sender<Link>>,
    incoming: Option<Receiver<Link>>,
    external_incoming: Option<Receiver<Link>>,
    relay: Option<RelayStandby>,
    relay_spec: Option<(String, Option<String>, RelayService)>,
    /// 当前连接。
    pub conn: Option<AgentConn>,
    arbiter: LeaseArbiter,
    next_session: u64,
    /// 需要提示用户的消息。
    pub message: Option<String>,
    /// 瞬态提示（如对方断开连接）的自动过期时刻。
    message_expires: Option<Instant>,
    attention: bool,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("options", &self.options)
            .field("listening", &self.listening())
            .field("conn", &self.conn)
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// 创建一项被控服务。
    pub fn new(options: AgentOptions) -> Self {
        Self {
            options,
            view_starter: None,
            prefs_path: None,
            files_dir: None,
            remote_settings_host: None,
            ssh_forward: None,
            listener: None,
            incoming_tx: None,
            incoming: None,
            external_incoming: None,
            relay: None,
            relay_spec: None,
            conn: None,
            arbiter: LeaseArbiter::default(),
            next_session: 0,
            message: None,
            message_expires: None,
            attention: false,
        }
    }

    /// 授予画面时用于开始推送画面。
    #[must_use]
    pub fn with_view(mut self, starter: ViewStarter) -> Self {
        self.view_starter = Some(starter);
        self
    }

    /// 按本机偏好授予剪贴板与文件能力；接收的文件保存到 `files_dir`。
    #[must_use]
    pub fn with_transfers(
        mut self,
        prefs_path: std::path::PathBuf,
        files_dir: std::path::PathBuf,
    ) -> Self {
        self.prefs_path = Some(prefs_path);
        self.files_dir = Some(files_dir);
        self
    }

    /// 注册远程设置管理回调（仅当本机显式允许且对方为同账号设备时才响应修改）。
    #[must_use]
    pub fn with_remote_settings_host(mut self, host: Arc<dyn RemoteSettingsHost>) -> Self {
        self.remote_settings_host = Some(host);
        self
    }

    /// 显式允许经 RustFlows 路径把 `SshForward` 会话转发到本机回环 SSH 端口（README §7.2）。
    #[must_use]
    pub fn with_ssh_forward(mut self, target: LoopbackAddr) -> Self {
        self.ssh_forward = Some(target);
        self
    }

    /// 正在监听的地址。
    pub fn listening(&self) -> Option<SocketAddr> {
        self.listener.as_ref().map(|l| l.addr)
    }

    /// 是否已在中继服务器上在线待命。
    pub fn relay_connected(&self) -> bool {
        self.relay.as_ref().is_some_and(RelayStandby::is_connected)
    }

    /// 启用或更新中继待命（需先 [`Agent::start`]）。地址为空时关闭中继待命。
    pub fn sync_relay(
        &mut self,
        identity: Arc<Identity>,
        waker: Option<Waker>,
        service: RelayService,
        relay_addr: Option<String>,
        relay_token: Option<String>,
    ) {
        let desired = relay_addr
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
            .map(|a| (a, relay_token, service));
        if desired == self.relay_spec {
            return;
        }
        self.relay = None;
        self.relay_spec = desired.clone();
        let (Some((addr, token, svc)), Some(tx)) = (desired, self.incoming_tx.clone()) else {
            return;
        };
        if let Ok(standby) = RelayStandby::start(addr, svc, token, identity, tx, waker) {
            self.relay = Some(standby);
        }
    }

    /// 挂载额外的跨网接入连接源（例如 `rf-personal` 的 Git Issue 打洞 / 密文通道监听）。
    pub fn set_external_incoming(&mut self, rx: Option<Receiver<Link>>) {
        self.external_incoming = rx;
    }

    /// 是否已挂载外部接入连接源。
    pub fn has_external_incoming(&self) -> bool {
        self.external_incoming.is_some()
    }

    /// 开始监听（自动尝试 IPv4 + IPv6 双栈监听，以便公网 IPv6 直连）。
    pub fn start(&mut self, identity: &Identity, waker: Option<Waker>, port: u16) {
        if self.listener.is_some() {
            return;
        }
        let mut listeners = Vec::new();
        let mut has_v6 = false;
        let primary = {
            #[cfg(target_os = "linux")]
            {
                // Linux 默认允许 [::] 双栈同时接收 IPv4 和 IPv6。
                match Listener::bind(SocketAddr::from(([0u16; 8], port)), identity) {
                    Ok(l) => {
                        has_v6 = true;
                        l
                    }
                    Err(_) => match Listener::bind(SocketAddr::from(([0, 0, 0, 0], port)), identity) {
                        Ok(l) => l,
                        Err(e) => {
                            self.message = Some(format!("无法监听端口 {port}：{e}"));
                            return;
                        }
                    },
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                match Listener::bind(SocketAddr::from(([0, 0, 0, 0], port)), identity) {
                    Ok(l) => l,
                    Err(e) => {
                        self.message = Some(format!("无法监听端口 {port}：{e}"));
                        return;
                    }
                }
            }
        };
        let addr = match primary.local_addr() {
            Ok(a) => a,
            Err(e) => {
                self.message = Some(e.to_string());
                return;
            }
        };
        listeners.push(primary);
        #[cfg(not(target_os = "linux"))]
        if let Ok(v6) = Listener::bind(SocketAddr::from(([0u16; 8], addr.port())), identity) {
            has_v6 = true;
            listeners.push(v6);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let mut threads = Vec::new();
        for (idx, listener) in listeners.into_iter().enumerate() {
            let accept_tx = tx.clone();
            let flag = stop.clone();
            let w = waker.clone();
            let name = if idx == 0 {
                self.options.thread_name.to_owned()
            } else {
                format!("{}-v6", self.options.thread_name)
            };
            match thread::Builder::new().name(name).spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    if let Ok(link) = listener.accept(w.clone()) {
                        if flag.load(Ordering::SeqCst) || accept_tx.send(link).is_err() {
                            break;
                        }
                        if let Some(w) = &w {
                            w();
                        }
                    }
                }
            }) {
                Ok(t) => threads.push(t),
                Err(e) if idx == 0 => {
                    self.message = Some(e.to_string());
                    return;
                }
                Err(_) => {}
            }
        }
        self.listener = Some(ListenerHandle {
            stop,
            addr,
            has_v6,
            threads,
        });
        self.incoming_tx = Some(tx);
        self.incoming = Some(rx);
        self.message = None;
    }

    /// 停止监听并断开当前连接。
    pub fn stop(&mut self) {
        self.disconnect();
        self.relay = None;
        self.relay_spec = None;
        self.external_incoming = None;
        self.listener = None;
        self.incoming_tx = None;
        self.incoming = None;
    }

    /// 本机用户（或上层按账号）的决定。
    pub fn decide(&mut self, allow: bool, platform: &dyn PlatformBackend) {
        let Some(conn) = &mut self.conn else {
            return;
        };
        let Some(requested) = conn.prompt.take() else {
            return;
        };
        conn.displays = local_screens(platform);
        conn.displays_polled = Instant::now();
        if !allow {
            let now = conn.now();
            let _ = conn.session.consent(now, ConsentDecision::Deny);
            self.pump(platform);
            return;
        }
        let mut granted = requested
            .intersection(Os::current().agent_capability_ceiling())
            .intersection(self.options.grantable);
        // 剪贴板与文件按本机偏好授予；没有配置时不授予。
        let prefs = self.prefs_path.as_deref().map(Prefs::load);
        if !prefs.as_ref().is_some_and(|p| p.clipboard) {
            granted = granted
                .without(Capability::ClipboardIn)
                .without(Capability::ClipboardOut);
        }
        if !prefs.as_ref().is_some_and(|p| p.receive_files) || self.files_dir.is_none() {
            granted = granted
                .without(Capability::FileIn)
                .without(Capability::FileOut);
        }
        if self.ssh_forward.is_none() {
            granted = granted.without(Capability::SshForward);
        }
        if granted.contains(Capability::Input) {
            match platform.input_injector() {
                Ok(i) => conn.injector = Some(i),
                Err(e) => {
                    granted = granted.without(Capability::Input);
                    self.message = Some(format!("无法注入键鼠：{e}"));
                }
            }
        }
        // 创建注入器可能较慢：在它之后再取时间，避免看门狗以过时的时间起算而误触发。
        let now = conn.now();
        if !granted.contains(self.options.required) {
            conn.injector = None;
            let _ = conn.session.consent(now, ConsentDecision::Deny);
            self.pump(platform);
            return;
        }
        let lease = if granted.contains(Capability::Input) {
            match self.arbiter.try_acquire(conn.session.id()) {
                Ok(l) => Some(l),
                Err(_) => {
                    granted = granted.without(Capability::Input);
                    conn.injector = None;
                    None
                }
            }
        } else {
            None
        };
        if !granted.contains(self.options.required) {
            let _ = conn.session.consent(now, ConsentDecision::Deny);
        } else {
            conn.granted = granted;
            if let Err(e) = conn.session.consent(
                now,
                ConsentDecision::Accept {
                    granted,
                    input_lease: lease,
                },
            ) {
                if let Some(l) = e.lease {
                    self.arbiter.release(l);
                }
                conn.injector = None;
                let _ = conn.session.consent(now, ConsentDecision::Deny);
            }
        }
        self.pump(platform);
    }

    /// 本机主动断开当前控制端。
    pub fn disconnect(&mut self) {
        if let Some(conn) = &mut self.conn {
            conn.session.close(CloseReason::LocalDisconnect);
            conn.view = None;
            conn.ssh = None;
        }
        self.drain_outputs();
        if let Some(conn) = self.conn.take() {
            conn.link.close();
        }
    }

    /// 新的同意请求出现过（只返回一次）。
    pub fn take_attention(&mut self) -> bool {
        std::mem::take(&mut self.attention)
    }

    /// 处理新连接、收到的消息、超时，并注入输入。
    pub fn tick(&mut self, platform: &dyn PlatformBackend) {
        if self.message_expires.is_some_and(|exp| Instant::now() >= exp) {
            self.message = None;
            self.message_expires = None;
        }
        let mut arrived = Vec::new();
        if let Some(rx) = &self.incoming {
            while let Ok(link) = rx.try_recv() {
                arrived.push(link);
            }
        }
        if let Some(rx) = &self.external_incoming {
            while let Ok(link) = rx.try_recv() {
                arrived.push(link);
            }
        }
        for link in arrived {
            if self.conn.is_some() {
                // 已有控制端：直接关闭新的连接。
                link.close();
                continue;
            }
            self.next_session += 1;
            self.message = None;
            let config = crate::agent_config_for(
                link.path_kind(),
                Os::current()
                    .agent_capability_ceiling()
                    .intersection(self.options.grantable),
            );
            self.conn = Some(AgentConn {
                link: Arc::new(link),
                session: AgentSession::new(SessionId(self.next_session), config, 0),
                start: Instant::now(),
                injector: None,
                view: None,
                prompt: None,
                active: false,
                granted: CapabilitySet::EMPTY,
                injected: 0,
                trusted: None,
                same_account: false,
                lost: None,
                displays: Vec::new(),
                displays_polled: Instant::now(),
                clipboard: None,
                files: None,
                outbox: Outbox::default(),
                ssh: None,
            });
        }
        if let Some(conn) = &mut self.conn {
            while let Some(event) = conn.link.try_recv() {
                let now = conn.now();
                match event {
                    LinkEvent::Frame {
                        kind: ChannelKind::Control,
                        payload,
                    } => {
                        if let Some(m) = wire::decode_control(&payload) {
                            conn.session.handle_control(now, m);
                        }
                    }
                    LinkEvent::Frame {
                        kind: ChannelKind::Input,
                        payload,
                    } => {
                        if let Some(m) = wire::decode_input(&payload) {
                            conn.session.handle_input(now, m);
                        }
                    }
                    LinkEvent::Frame {
                        kind: ChannelKind::Data,
                        payload,
                    } => {
                        if is_clipboard_message(&payload) {
                            if conn.granted.contains(Capability::ClipboardIn)
                                && let Some(c) = &mut conn.clipboard
                            {
                                c.apply(platform, &payload);
                            }
                        } else if is_file_browser_message(&payload) {
                            if conn.granted.contains(Capability::FileOut)
                                && let Some(msg) = decode_file_browser(&payload)
                            {
                                match msg {
                                    FileBrowserMsg::ListReq(path) => {
                                        let listing = list_local_dir(&path);
                                        let _ = conn.link.send(
                                            ChannelKind::Data,
                                            encode_list_resp(&listing),
                                        );
                                    }
                                    FileBrowserMsg::DownloadReq(path) => {
                                        let p = std::path::PathBuf::from(path);
                                        if p.is_file() {
                                            let _ = conn.outbox.send(conn.link.clone(), &p);
                                        }
                                    }
                                    FileBrowserMsg::ListResp(_) => {}
                                }
                            }
                        } else if is_remote_settings_message(&payload) {
                            if conn.active
                                && let Some(msg) = decode_remote_settings(&payload)
                            {
                                let host_ref = self.remote_settings_host.as_deref();
                                match msg {
                                    RemoteSettingsMsg::GetReq => {
                                        let snap = build_local_snapshot(
                                            self.prefs_path.as_deref(),
                                            conn.same_account,
                                            host_ref,
                                        );
                                        let _ = conn.link.send(
                                            ChannelKind::Data,
                                            encode_remote_settings_state(&snap),
                                        );
                                    }
                                    RemoteSettingsMsg::UpdateReq(patch) => {
                                        let peer_label = conn
                                            .trusted
                                            .clone()
                                            .unwrap_or_else(|| conn.remote());
                                        let (ok, reply, audit, snap) = apply_local_patch(
                                            self.prefs_path.as_deref(),
                                            conn.same_account,
                                            &peer_label,
                                            host_ref,
                                            &patch,
                                        );
                                        if let Some(note) = audit {
                                            self.message = Some(note);
                                        }
                                        let _ = conn.link.send(
                                            ChannelKind::Data,
                                            encode_remote_settings_update_resp(
                                                ok,
                                                &reply,
                                                Some(&snap),
                                            ),
                                        );
                                    }
                                    RemoteSettingsMsg::StateResp(_)
                                    | RemoteSettingsMsg::UpdateResp { .. } => {}
                                }
                            }
                        } else if crate::files::is_file_ack(&payload) {
                            conn.outbox.on_ack(&payload);
                        } else if let Some(v) = &mut conn.view {
                            v.on_data(&payload);
                        }
                    }
                    LinkEvent::Frame {
                        kind: ChannelKind::File,
                        payload,
                    } => {
                        if conn.granted.contains(Capability::FileIn)
                            && let Some(rx) = &mut conn.files
                            && let Some(ack) = rx.on_message(&payload)
                        {
                            let _ = conn.link.send(ChannelKind::Data, ack);
                        }
                    }
                    LinkEvent::Frame {
                        kind: ChannelKind::Terminal,
                        payload,
                    } => {
                        if conn.granted.contains(Capability::SshForward)
                            && let Some(fwd) = &mut conn.ssh
                        {
                            fwd.on_bytes(&payload);
                        }
                    }
                    LinkEvent::Frame { .. } => {}
                    LinkEvent::Closed(reason) => {
                        conn.lost = Some(reason);
                        conn.session.transport_lost();
                    }
                }
            }
            let now = conn.now();
            conn.session.handle_timeout(now);
            if conn.active
                && conn.granted.contains(Capability::ClipboardOut)
                && let Some(c) = &mut conn.clipboard
                && let Some(msg) = c.poll(platform)
            {
                let _ = conn.link.send(ChannelKind::Data, msg);
            }
            if conn.active && conn.displays_polled.elapsed() >= DISPLAY_POLL {
                conn.displays_polled = Instant::now();
                let screens = local_screens(platform);
                if !screens.is_empty() && screens != conn.displays {
                    conn.displays = screens;
                    let _ = conn
                        .link
                        .send(ChannelKind::Data, wire::encode_displays(&conn.displays));
                }
            }
        }
        self.pump(platform);
    }

    fn pump(&mut self, platform: &dyn PlatformBackend) {
        self.drain_outputs();
        // 会话刚激活：按授予的能力开始剪贴板同步与文件接收。
        if let Some(conn) = &mut self.conn
            && conn.active
        {
            let clip = conn.granted.contains(Capability::ClipboardIn)
                || conn.granted.contains(Capability::ClipboardOut);
            if clip && conn.clipboard.is_none() {
                conn.clipboard = ClipboardSync::new(platform);
            }
            if conn.granted.contains(Capability::FileIn)
                && conn.files.is_none()
                && let Some(dir) = &self.files_dir
            {
                conn.files = Some(FileReceiver::new(dir.clone()));
            }
            if conn.granted.contains(Capability::SshForward)
                && conn.ssh.is_none()
                && let Some(target) = self.ssh_forward
            {
                match AgentSshForwarder::connect(target, conn.link.clone()) {
                    Ok(fwd) => conn.ssh = Some(fwd),
                    Err(e) => {
                        self.message = Some(format!("无法连接本机回环 SSH {target:?}：{e}"));
                        conn.session.close(CloseReason::Normal);
                    }
                }
            }
        }
    }

    fn drain_outputs(&mut self) {
        let mut finished: Option<(CloseReason, Option<String>)> = None;
        if let Some(conn) = &mut self.conn {
            while let Some(out) = conn.session.poll_output() {
                match out {
                    AgentOutput::SendControl(m) => wire::send_control(&conn.link, &m),
                    AgentOutput::PromptConsent { requested } => {
                        conn.prompt = Some(requested);
                        self.attention = true;
                    }
                    AgentOutput::DismissConsent => conn.prompt = None,
                    AgentOutput::Activated { .. } => {
                        conn.active = true;
                        self.message = None;
                        if !conn.displays.is_empty() {
                            let _ = conn
                                .link
                                .send(ChannelKind::Data, wire::encode_displays(&conn.displays));
                        }
                        if conn.granted.contains(Capability::View)
                            && let Some(start) = &mut self.view_starter
                        {
                            match start(conn.link.clone(), &conn.displays) {
                                Ok(v) => conn.view = Some(v),
                                Err(e) => {
                                    self.message = Some(format!("无法提供画面：{e}"));
                                    conn.session.close(CloseReason::Normal);
                                }
                            }
                        }
                    }
                    AgentOutput::Inject(event) => {
                        if let Some(inj) = &mut conn.injector {
                            inject(inj.as_mut(), event);
                            conn.injected += 1;
                            if let Some(err) = inj.last_error() {
                                self.message = Some(err);
                                self.message_expires =
                                    Some(Instant::now() + Duration::from_secs(8));
                            }
                        }
                    }
                    AgentOutput::ReturnLease(lease) => {
                        self.arbiter.release(lease);
                    }
                    AgentOutput::Closed { reason } => finished = Some((reason, conn.lost.clone())),
                }
            }
        }
        if let Some((reason, lost)) = finished {
            self.message = Some(match lost {
                Some(detail) if reason == CloseReason::TransportLost => {
                    format!("连接中断：{detail}")
                }
                _ => close_text(reason),
            });
            self.message_expires = Some(Instant::now() + Duration::from_secs(6));
            if let Some(mut conn) = self.conn.take() {
                conn.view = None;
                conn.link.close();
            }
        }
    }
}

fn inject(inj: &mut dyn InputInjector, event: InputEvent) {
    match event {
        InputEvent::Key { usage, pressed } => inj.key(usage.get(), pressed),
        InputEvent::Button { button, pressed } => inj.button(button.to_wire() as u8, pressed),
        InputEvent::PointerAbsolute { display, x, y } => inj.pointer_absolute(display.0, x, y),
        InputEvent::PointerRelative { dx, dy } => inj.pointer_relative(dx, dy),
        InputEvent::Wheel { dx, dy } => inj.wheel(dx, dy),
    }
}
