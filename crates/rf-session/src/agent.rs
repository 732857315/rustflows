//! 被控端：监听加密连接，每个连接都需要本机同意（或由上层按账号直接同意），同意后按授予的
//! 能力服务对方：注入键鼠、提供屏幕画面。
//!
//! - 同一时间只服务一个控制端；已有会话时新的连接直接关闭；
//! - 输入经 rf-core 会话的序号检查、看门狗和按键账本后才注入；断线、超时或会话结束时释放全部按键；
//! - 授予的能力 = 对方请求 ∩ 本机系统允许 ∩ 本服务可授予；缺少本服务必需的能力时拒绝；
//! - 会话激活后告知对方本机的全部显示器，变化时再次告知；授予画面时由上层提供的
//!   [`ViewStarter`] 开始推送画面，会话结束时停止。

use std::collections::HashSet;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_core::{AgentOutput, AgentSession, ConsentDecision, LeaseArbiter, SessionId};
use rf_input::InputEvent;
use rf_link::{
    ChannelKind, Fingerprint, Identity, Link, LinkEvent, Listener, PathKind, RelayService,
    RelayStandby, Waker,
};
use rf_platform::{AudioVolume, InputInjector, Os, PlatformBackend, SystemAction};
use rf_proto::msg::CloseReason;
use rf_proto::{Capability, CapabilitySet};

use crate::clipboard::{ClipboardSync, is_clipboard_message};
use crate::close_text;
use crate::audio::{AudioStream, decode_audio_set};
use crate::file_browser::{
    FileBrowserMsg, OP_DELETE_REQ, OP_DOWNLOAD_REQ, OP_MKDIR_REQ, OP_RENAME_REQ, OP_SET_UPLOAD_DIR,
    decode_file_browser, delete_local, encode_list_resp, encode_op_resp, is_file_browser_message,
    list_local_dir_in, mkdir_local, rename_local,
};
use crate::files::{FileReceiver, Outbox};
use crate::prefs::Prefs;
use crate::remote_settings::{
    RemoteSettingsHost, RemoteSettingsMsg, apply_local_patch, build_local_snapshot,
    decode_remote_settings, encode_remote_settings_state, encode_remote_settings_update_resp,
    is_remote_settings_message,
};
use crate::screen::{Screen, local_screens};
use crate::shell::{AgentShellHub, decode_shell, is_shell_message};
use crate::ssh_tunnel::{AgentSshForwarder, LoopbackAddr};
use crate::system_ctl::{
    SystemCtlMsg, decode_system_ctl, encode_system_ctl, is_system_ctl_message,
};
use crate::tunnel::{TunnelHub, decode_tunnel, is_tunnel_message};
use crate::video::{
    PrivacyRequest, decode_privacy_set_request, decode_sleep_on_disconnect_set,
    encode_privacy_state, encode_sleep_on_disconnect_state,
};
use crate::wire;

/// 持久手动模式（例如 `rustflows ctl privacy on`）使用的特殊持有者编号。
const PERSISTENT_PRIVACY_OWNER: u64 = 0;

static NEXT_PRIVACY_OWNER: AtomicU64 = AtomicU64::new(1);

fn next_privacy_owner_id() -> u64 {
    NEXT_PRIVACY_OWNER.fetch_add(1, Ordering::Relaxed).max(1)
}

/// 跨插件（KVM 47801 + 桌面 47802 + CLI 辅助会话）隐私黑屏所有权协调器：
/// - 多个并发会话同时开启隐私防窥时各自登记持有者编号，单一会话断开不会误杀其他活跃会话的黑屏；
/// - 控制端显式关闭隐私防窥或本机按下紧急热键时清空全部持有者并立即恢复屏幕；
/// - 单元测试中隔离在各 `Agent` 实例内部，避免并行测试互相干扰。
#[derive(Default)]
struct PrivacyCoordinator {
    #[cfg(test)]
    local_owners: HashSet<u64>,
}

impl PrivacyCoordinator {
    #[cfg(not(test))]
    fn global() -> &'static Mutex<HashSet<u64>> {
        static OWNERS: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();
        OWNERS.get_or_init(|| Mutex::new(HashSet::new()))
    }

    fn acquire(&mut self, owner_id: u64, platform: &dyn PlatformBackend) -> bool {
        #[cfg(not(test))]
        let mut owners = Self::global()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        let owners = &mut self.local_owners;

        if platform.set_privacy_screen(true).is_ok() && platform.privacy_screen_active() {
            owners.insert(owner_id);
            true
        } else {
            false
        }
    }

    fn release_owner(&mut self, owner_id: u64, platform: Option<&dyn PlatformBackend>) {
        #[cfg(not(test))]
        let mut owners = Self::global()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        let owners = &mut self.local_owners;

        if !owners.remove(&owner_id) {
            return;
        }
        if owners.is_empty() {
            if let Some(p) = platform {
                let _ = p.set_privacy_screen(false);
            } else {
                #[cfg(not(test))]
                let _ = rf_platform::platform_backend().set_privacy_screen(false);
            }
        }
    }

    fn release_explicit(&mut self, platform: &dyn PlatformBackend) -> bool {
        #[cfg(not(test))]
        let mut owners = Self::global()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        let owners = &mut self.local_owners;

        let ok = platform.set_privacy_screen(false).is_ok();
        if ok || !platform.privacy_screen_active() {
            owners.clear();
        }
        !platform.privacy_screen_active()
    }

    fn clear_on_external_off(&mut self) {
        #[cfg(not(test))]
        let mut owners = Self::global()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        let owners = &mut self.local_owners;

        owners.clear();
    }
}

fn can_control_privacy(conn: &AgentConn) -> bool {
    conn.active
        && (conn.granted.contains(Capability::Input)
            || (conn.same_account
                && (conn.granted.contains(Capability::View)
                    || conn.granted.contains(Capability::DeviceAdmin))))
}

/// 被控期间检查本机显示器变化的间隔。
const DISPLAY_POLL: Duration = Duration::from_secs(2);

/// 控制端完全无任何入站帧（包括心跳 / PING）超过该时长后判定为半开死连接并自动释放被控租约。
fn dead_peer_timeout(path: PathKind) -> Duration {
    match path {
        PathKind::Direct | PathKind::Relay => Duration::from_secs(12),
        PathKind::P2p => Duration::from_secs(20),
        PathKind::Git => Duration::from_secs(90),
    }
}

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

/// 在有限时间内等待后台线程结束；若底层驱动/COM 调用卡死则放弃 `join` 并分离线程，
/// 防止断开会话或退出重启时把 GUI 主线程永久锁死。
pub(crate) fn join_bounded(handle: JoinHandle<()>, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
}

/// 将可能阻塞的会话流/句柄交给后台守护线程异步回收（先已在调用方发出关闭信号）。
fn drop_async<T: Send + 'static>(value: T) {
    let _ = thread::Builder::new()
        .name("rf-drop".to_owned())
        .spawn(move || drop(value));
}

fn drop_conn_async(conn: AgentConn) {
    let _ = thread::Builder::new()
        .name("rf-drop".to_owned())
        .spawn(move || {
            conn.link.close();
            drop(conn);
        });
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 连接一次自己，唤醒阻塞在 accept 上的线程。
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.addr.port())),
            Duration::from_millis(300),
        );
        if self.has_v6 {
            let _ = TcpStream::connect_timeout(
                &SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], self.addr.port())),
                Duration::from_millis(300),
            );
        }
        for t in self.threads.drain(..) {
            join_bounded(t, Duration::from_millis(400));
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
    /// 最近一次收到对端任意帧（含心跳 / PING）或会话激活的时刻，用于自动回收半开僵尸连接。
    last_peer_rx: Instant,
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
    /// 内置受控远程命令行（PTY 交互与单次命令执行，仅同账号且开启 `allow_remote_shell` 时启用）。
    shell: Option<AgentShellHub>,
    /// 实时系统音频环回推流器（按需在收到 `encode_audio_set(true)` 且授予 `Audio` 时启用）。
    audio: Option<AudioStream>,
    /// 端到端加密多路复用端口转发 / 反向隧道中枢（`RFTN`，仅同账号或显式允许时按需创建）。
    tunnel: Option<Arc<TunnelHub>>,
    /// 本会话是否开启了本机「隐私黑屏防窥」。
    pub privacy_enabled: bool,
    /// 本会话在跨插件隐私协调器中的唯一持有者编号。
    privacy_owner_id: u64,
    /// 本会话结束（远端解除控制）后是否自动熄灭本机物理屏幕。
    pub sleep_on_disconnect: bool,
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
    fn start_download(&mut self, path: &str) {
        // 成功时由文件通道回传数据。启动失败时也要立即答复，避免控制端一直等待首块。
        let error = if !self.granted.contains(Capability::FileOut) {
            "对方未允许读取文件".to_owned()
        } else {
            match self.outbox.send(self.link.clone(), std::path::Path::new(path)) {
                Ok(()) => return,
                Err(e) => format!("无法下载文件：{e}"),
            }
        };
        let _ = self.link.send(
            ChannelKind::Data,
            encode_op_resp(false, OP_DOWNLOAD_REQ, &error),
        );
    }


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
    /// 是否允许 `RFTN` 加密隧道转发至非回环目标（安全默认关闭，仅回环）。
    allow_non_loopback_tunnel: bool,
    /// 允许并发接入的辅助会话上限（0 = 传统严格单连接模式；> 0 时允许人机/AI/隧道并发协同，共享单一输入租约）。
    max_aux_sessions: usize,
    listeners: Vec<ListenerHandle>,
    incoming_tx: Option<Sender<Link>>,
    incoming: Option<Receiver<Link>>,
    external_incomings: Vec<Receiver<Link>>,
    relay: Option<RelayStandby>,
    relay_spec: Option<(String, Option<String>, RelayService)>,
    /// 主连接（优先用于界面展示与输入控制）。
    pub conn: Option<AgentConn>,
    /// 并发辅助连接（供常驻控制总线、AI/SI 自动化、终端、文件与加密隧道并行使用，共享单一 `arbiter`）。
    aux_conns: Vec<AgentConn>,
    privacy: PrivacyCoordinator,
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
            allow_non_loopback_tunnel: false,
            max_aux_sessions: 0,
            listeners: Vec::new(),
            incoming_tx: None,
            incoming: None,
            external_incomings: Vec::new(),
            relay: None,
            relay_spec: None,
            conn: None,
            aux_conns: Vec::new(),
            privacy: PrivacyCoordinator::default(),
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

    /// 启用并发辅助会话（支持人类 GUI、AI MCP、SI 编排与加密隧道同时访问同一设备，共享单一输入租约）。
    #[must_use]
    pub fn with_concurrent_sessions(mut self, max_aux: usize) -> Self {
        self.max_aux_sessions = max_aux;
        self
    }

    /// 控制是否允许 `RFTN` 加密隧道转发至非回环地址（默认 `false`，仅允许本机回环）。
    #[must_use]
    pub fn with_non_loopback_tunnel(mut self, allow: bool) -> Self {
        self.allow_non_loopback_tunnel = allow;
        self
    }

    /// 主监听地址（首个成功绑定的监听地址）。
    pub fn listening(&self) -> Option<SocketAddr> {
        self.listeners.first().map(|l| l.addr)
    }

    /// 全部正在监听的地址列表（支持多端口、多网卡并发监听）。
    pub fn listening_addrs(&self) -> Vec<SocketAddr> {
        self.listeners.iter().map(|l| l.addr).collect()
    }

    /// 当前活跃或待同意的并发辅助会话数量。
    pub fn aux_count(&self) -> usize {
        self.aux_conns.len()
    }

    /// 当前所有活跃辅助会话的公钥指纹与授予能力摘要（供审计与 UI 展示）。
    pub fn aux_summaries(&self) -> Vec<(Fingerprint, bool, CapabilitySet)> {
        self.aux_conns
            .iter()
            .map(|c| (c.peer_fingerprint(), c.active, c.granted))
            .collect()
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

    /// 切换网络接口 / 变更局域网 IP 后强制重建中继待命 TCP，避免旧 NAT 映射上的半开连接长时间失效。
    pub fn force_reconnect_relay(&mut self, identity: Arc<Identity>, waker: Option<Waker>) {
        let Some((addr, token, svc)) = self.relay_spec.clone() else {
            return;
        };
        let Some(tx) = self.incoming_tx.clone() else {
            return;
        };
        self.relay = None;
        if let Ok(standby) = RelayStandby::start(addr, svc, token, identity, tx, waker) {
            self.relay = Some(standby);
        }
    }

    /// 设置额外的跨网/局域网接入连接源（替换已有列表；传 `None` 清空）。
    pub fn set_external_incoming(&mut self, rx: Option<Receiver<Link>>) {
        self.external_incomings.clear();
        if let Some(rx) = rx {
            self.external_incomings.push(rx);
        }
    }

    /// 追加一条外部接入连接源（例如 Git Issue 监听与局域网反向驻留 `RFLR` 并行接收）。
    pub fn add_external_incoming(&mut self, rx: Receiver<Link>) {
        self.external_incomings.push(rx);
    }

    /// 是否已挂载外部接入连接源。
    pub fn has_external_incoming(&self) -> bool {
        !self.external_incomings.is_empty()
    }

    /// 开始监听（自动尝试 IPv4 + IPv6 双栈监听，以便公网 IPv6 直连）。
    pub fn start(&mut self, identity: &Identity, waker: Option<Waker>, port: u16) {
        if !self.listeners.is_empty() {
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

        let (tx, rx) = mpsc::channel();
        let Some(handle) = self.spawn_listener_handle(addr, has_v6, listeners, &tx, waker) else {
            return;
        };
        self.listeners.push(handle);
        self.incoming_tx = Some(tx);
        self.incoming = Some(rx);
        self.message = None;
    }

    /// 同时绑定多个监听地址/端口（支持多网卡、多端口并发接入，全部汇入同一事件循环）。
    pub fn start_addrs(&mut self, identity: &Identity, waker: Option<Waker>, addrs: &[SocketAddr]) {
        if addrs.is_empty() {
            self.start(identity, waker, 0);
            return;
        }
        let tx = if let Some(existing) = &self.incoming_tx {
            existing.clone()
        } else {
            let (tx, rx) = mpsc::channel();
            self.incoming_tx = Some(tx.clone());
            self.incoming = Some(rx);
            tx
        };
        let mut errors = Vec::new();
        for &target_addr in addrs {
            match Listener::bind(target_addr, identity) {
                Ok(listener) => {
                    let Ok(bound) = listener.local_addr() else {
                        continue;
                    };
                    let has_v6 = bound.is_ipv6();
                    if let Some(handle) =
                        self.spawn_listener_handle(bound, has_v6, vec![listener], &tx, waker.clone())
                    {
                        self.listeners.push(handle);
                    }
                }
                Err(e) => errors.push(format!("{target_addr} ({e})")),
            }
        }
        if self.listeners.is_empty() {
            self.incoming_tx = None;
            self.incoming = None;
            self.message = Some(format!("无法监听指定地址：{}", errors.join("；")));
        } else if !errors.is_empty() {
            self.message = Some(format!("部分监听地址绑定失败：{}", errors.join("；")));
        } else {
            self.message = None;
        }
    }

    /// 在端口区间 `[start_port, end_port]` 中顺序探测并绑定首个可用端口（支持多实例无冲突自启动）。
    pub fn start_range(
        &mut self,
        identity: &Identity,
        waker: Option<Waker>,
        start_port: u16,
        end_port: u16,
    ) -> Option<SocketAddr> {
        let lo = start_port.min(end_port);
        let hi = start_port.max(end_port);
        for port in lo..=hi {
            self.start(identity, waker.clone(), port);
            if let Some(bound) = self.listening() {
                return Some(bound);
            }
        }
        self.message = Some(format!("端口区间 {lo}–{hi} 内无可用端口"));
        None
    }

    fn spawn_listener_handle(
        &mut self,
        addr: SocketAddr,
        has_v6: bool,
        listeners: Vec<Listener>,
        tx: &Sender<Link>,
        waker: Option<Waker>,
    ) -> Option<ListenerHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for (idx, listener) in listeners.into_iter().enumerate() {
            let accept_tx = tx.clone();
            let flag = stop.clone();
            let w = waker.clone();
            let name = if idx == 0 {
                format!("{}-{}", self.options.thread_name, addr.port())
            } else {
                format!("{}-{}-v6", self.options.thread_name, addr.port())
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
                    return None;
                }
                Err(_) => {}
            }
        }
        Some(ListenerHandle {
            stop,
            addr,
            has_v6,
            threads,
        })
    }

    /// 停止监听并断开主连接与全部并发辅助连接。
    pub fn stop(&mut self) {
        self.disconnect_internal(false);
        self.disconnect_aux_all();
        self.relay = None;
        self.relay_spec = None;
        self.external_incomings.clear();
        self.listeners.clear();
        self.incoming_tx = None;
        self.incoming = None;
    }

    /// 立即断开全部并发辅助会话（人类一键接管 / 紧急暂停自动化）。
    pub fn disconnect_aux_all(&mut self) {
        let mut drained = Vec::new();
        std::mem::swap(&mut drained, &mut self.aux_conns);
        for mut conn in drained {
            let owner = conn.privacy_owner_id;
            let had_privacy = conn.privacy_enabled;
            conn.privacy_enabled = false;
            conn.session.close(CloseReason::LocalDisconnect);
            while let Some(out) = conn.session.poll_output() {
                match out {
                    AgentOutput::SendControl(m) => wire::send_control(&conn.link, &m),
                    AgentOutput::ReturnLease(l) => {
                        self.arbiter.release(l);
                    }
                    _ => {}
                }
            }
            if let Some(t) = conn.tunnel.take() {
                t.shutdown();
            }
            let old = (
                conn.view.take(),
                conn.ssh.take(),
                conn.shell.take(),
                conn.audio.take(),
            );
            drop_async(old);
            conn.injector = None;
            drop_conn_async(conn);
            if had_privacy {
                self.privacy.release_owner(owner, None);
            }
        }
    }

    /// 对待决的并发辅助会话执行同账号/白名单策略审批：`predicate(peer_fp)` 返回 `(allow, same_account, trusted_label)`。
    pub fn approve_aux_where<F>(&mut self, platform: &dyn PlatformBackend, mut predicate: F)
    where
        F: FnMut(Fingerprint) -> (bool, bool, Option<String>),
    {
        let count = self.aux_conns.len();
        for idx in 0..count {
            let peer = match self.aux_conns.get(idx) {
                Some(c) if c.prompt.is_some() => c.peer_fingerprint(),
                _ => continue,
            };
            let (allow, same_account, trusted) = predicate(peer);
            if let Some(c) = self.aux_conns.get_mut(idx) {
                c.same_account = same_account;
                c.trusted = trusted;
            }
            self.decide_aux(idx, allow, platform);
        }
    }

    /// 对指定下标的辅助会话执行同意/拒绝（共享同一 `LeaseArbiter`，确保输入租约严格唯一）。
    fn decide_aux(&mut self, idx: usize, allow: bool, platform: &dyn PlatformBackend) {
        let Some(conn) = self.aux_conns.get_mut(idx) else {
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
            return;
        }
        let mut granted = requested
            .intersection(Os::current().agent_capability_ceiling())
            .intersection(self.options.grantable);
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
        let allow_shell = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows",
            target_os = "android"
        )) && conn.same_account
            && prefs.as_ref().is_some_and(|p| p.allow_remote_shell);
        if !allow_shell {
            granted = granted.without(Capability::Terminal);
        }
        if !conn.same_account {
            granted = granted.without(Capability::DeviceAdmin);
        }
        // 辅助会话尝试获取输入租约：若主会话已持有，则优雅降级为无输入控制（仍保留 View/Terminal/File/Tunnel）。
        let lease = if granted.contains(Capability::Input) {
            match self.arbiter.try_acquire(conn.session.id()) {
                Ok(l) => match platform.input_injector() {
                    Ok(i) => {
                        conn.injector = Some(i);
                        Some(l)
                    }
                    Err(_) => {
                        self.arbiter.release(l);
                        granted = granted.without(Capability::Input);
                        None
                    }
                },
                Err(_) => {
                    granted = granted.without(Capability::Input);
                    None
                }
            }
        } else {
            None
        };
        let now = conn.now();
        if granted.is_empty() {
            if let Some(l) = lease {
                self.arbiter.release(l);
            }
            conn.injector = None;
            let _ = conn.session.consent(now, ConsentDecision::Deny);
            return;
        }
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
        // 内置受控命令行（PTY / ctl exec）：仅同账号本人设备且本机显式开启 allow_remote_shell 时授予。
        let allow_shell = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows",
            target_os = "android"
        )) && conn.same_account
            && prefs.as_ref().is_some_and(|p| p.allow_remote_shell);
        if !allow_shell {
            granted = granted.without(Capability::Terminal);
        }
        if !conn.same_account {
            granted = granted.without(Capability::DeviceAdmin);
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
        self.disconnect_internal(false);
    }

    fn disconnect_internal(&mut self, trigger_sleep: bool) {
        let mut release_owner: Option<u64> = None;
        let mut do_sleep = false;
        if let Some(conn) = &mut self.conn {
            if conn.privacy_enabled {
                release_owner = Some(conn.privacy_owner_id);
            }
            do_sleep = trigger_sleep && conn.active && conn.sleep_on_disconnect;
            conn.privacy_enabled = false;
            conn.session.close(CloseReason::LocalDisconnect);
            if let Some(t) = conn.tunnel.take() {
                t.shutdown();
            }
            let old = (
                conn.view.take(),
                conn.ssh.take(),
                conn.shell.take(),
                conn.audio.take(),
            );
            drop_async(old);
        }
        self.drain_outputs(None, trigger_sleep);
        if let Some(mut conn) = self.conn.take() {
            conn.injector = None;
            drop_conn_async(conn);
        }
        if let Some(owner) = release_owner {
            self.privacy.release_owner(owner, None);
        }
        if do_sleep {
            schedule_display_sleep(None);
        }
    }

    /// 同设备重新建连时回收旧的僵尸/残留连接：释放所有按住的键、归还输入租约并关闭旧链路。
    fn preempt_current(&mut self, platform: &dyn PlatformBackend) {
        let mut release_owner: Option<u64> = None;
        if let Some(conn) = &mut self.conn {
            if conn.privacy_enabled {
                release_owner = Some(conn.privacy_owner_id);
            }
            conn.privacy_enabled = false;
            if let Some(t) = conn.tunnel.take() {
                t.shutdown();
            }
            let old = (
                conn.view.take(),
                conn.ssh.take(),
                conn.shell.take(),
                conn.audio.take(),
            );
            drop_async(old);
            conn.lost = Some("同一设备重新连接，已替换旧会话".to_owned());
            conn.session.transport_lost();
        }
        self.drain_outputs(Some(platform), false);
        if let Some(mut conn) = self.conn.take() {
            conn.injector = None;
            drop_conn_async(conn);
        }
        if let Some(owner) = release_owner {
            self.privacy.release_owner(owner, Some(platform));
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
        for rx in &self.external_incomings {
            while let Ok(link) = rx.try_recv() {
                arrived.push(link);
            }
        }
        for link in arrived {
            if link.is_closed() {
                drop_async(link);
                continue;
            }
            let place_in_aux = if let Some(existing) = &self.conn {
                if self.max_aux_sessions > 0 && self.aux_conns.len() < self.max_aux_sessions {
                    true
                } else if existing.link.peer_fingerprint() == link.peer_fingerprint() {
                    // 同一认证设备重连（例如断网恢复或更新重启后旧 TCP 仍处于半开状态）：
                    // 先安全释放旧会话按键与输入租约，再立即接管新连接，防止被控端永久卡在「被控中」。
                    self.preempt_current(platform);
                    false
                } else {
                    // 已有其他控制端：严格保持单控制端独占，异步关闭新的连接避免阻塞主线程。
                    drop_async(link);
                    continue;
                }
            } else {
                false
            };
            self.next_session += 1;
            self.message = None;
            let config = crate::agent_config_for(
                link.path_kind(),
                Os::current()
                    .agent_capability_ceiling()
                    .intersection(self.options.grantable),
            );
            let now_inst = Instant::now();
            let new_conn = AgentConn {
                link: Arc::new(link),
                session: AgentSession::new(SessionId(self.next_session), config, 0),
                start: now_inst,
                injector: None,
                view: None,
                prompt: None,
                active: false,
                granted: CapabilitySet::EMPTY,
                injected: 0,
                trusted: None,
                same_account: false,
                lost: None,
                last_peer_rx: now_inst,
                displays: Vec::new(),
                displays_polled: now_inst,
                clipboard: None,
                files: None,
                outbox: Outbox::default(),
                ssh: None,
                shell: None,
                audio: None,
                tunnel: None,
                privacy_enabled: false,
                privacy_owner_id: next_privacy_owner_id(),
                sleep_on_disconnect: false,
            };
            if place_in_aux {
                self.aux_conns.push(new_conn);
            } else {
                self.conn = Some(new_conn);
            }
        }
        if let Some(conn) = &mut self.conn {
            while let Some(event) = conn.link.try_recv() {
                let now = conn.now();
                if matches!(event, LinkEvent::Frame { .. }) {
                    conn.last_peer_rx = Instant::now();
                }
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
                            if conn.active
                                && let Some(msg) = decode_file_browser(&payload)
                            {
                                match msg {
                                    FileBrowserMsg::ListReq(path) => {
                                        if conn.granted.contains(Capability::FileOut) {
                                            let listing = list_local_dir_in(
                                                &path,
                                                self.files_dir.as_deref(),
                                            );
                                            let _ = conn.link.send(
                                                ChannelKind::Data,
                                                encode_list_resp(&listing),
                                            );
                                        }
                                    }
                                    FileBrowserMsg::DownloadReq(path) => {
                                        conn.start_download(&path);
                                    }
                                    FileBrowserMsg::SetUploadDir(path) => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_SET_UPLOAD_DIR, "对方未允许写入文件")
                                        } else if let Some(rx) = &mut conn.files {
                                            match rx.set_target_dir(&path) {
                                                Ok(p) => encode_op_resp(
                                                    true,
                                                    OP_SET_UPLOAD_DIR,
                                                    &format!("上传目录已设为：{}", p.display()),
                                                ),
                                                Err(e) => encode_op_resp(false, OP_SET_UPLOAD_DIR, &e),
                                            }
                                        } else {
                                            encode_op_resp(false, OP_SET_UPLOAD_DIR, "未启用文件接收目录")
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::MkdirReq(path) => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_MKDIR_REQ, "对方未允许写入文件")
                                        } else {
                                            match mkdir_local(&path) {
                                                Ok(m) => encode_op_resp(true, OP_MKDIR_REQ, &m),
                                                Err(e) => encode_op_resp(false, OP_MKDIR_REQ, &e),
                                            }
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::DeleteReq(path) => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_DELETE_REQ, "对方未允许写入文件")
                                        } else {
                                            match delete_local(&path) {
                                                Ok(m) => encode_op_resp(true, OP_DELETE_REQ, &m),
                                                Err(e) => encode_op_resp(false, OP_DELETE_REQ, &e),
                                            }
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::RenameReq { from, to } => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_RENAME_REQ, "对方未允许写入文件")
                                        } else {
                                            match rename_local(&from, &to) {
                                                Ok(m) => encode_op_resp(true, OP_RENAME_REQ, &m),
                                                Err(e) => encode_op_resp(false, OP_RENAME_REQ, &e),
                                            }
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::ListResp(_) | FileBrowserMsg::OpResp { .. } => {}
                                }
                            }
                        } else if let Some(on) = decode_audio_set(&payload) {
                            if conn.active && conn.granted.contains(Capability::Audio) {
                                if on {
                                    if conn.audio.is_none() {
                                        conn.audio = AudioStream::start(Arc::clone(&conn.link));
                                    }
                                    if let Some(a) = &conn.audio {
                                        a.set_enabled(true);
                                    }
                                } else if let Some(a) = conn.audio.take() {
                                    drop_async(a);
                                }
                            }
                        } else if is_system_ctl_message(&payload) {
                            if conn.active
                                && let Some(msg) = decode_system_ctl(&payload)
                            {
                                let resp = match msg {
                                    SystemCtlMsg::ActionReq(action) => {
                                        let power_op = matches!(
                                            action,
                                            SystemAction::Reboot | SystemAction::Shutdown
                                        );
                                        if !conn.granted.contains(Capability::Input) {
                                            SystemCtlMsg::ActionResp {
                                                action,
                                                ok: false,
                                                message: "当前会话未授予输入控制权限".to_owned(),
                                            }
                                        } else if power_op && !conn.same_account {
                                            SystemCtlMsg::ActionResp {
                                                action,
                                                ok: false,
                                                message: "仅同一账号的本人设备可执行重启或关机"
                                                    .to_owned(),
                                            }
                                        } else {
                                            match platform.perform_system_action(action) {
                                                Ok(()) => SystemCtlMsg::ActionResp {
                                                    action,
                                                    ok: true,
                                                    message: format!("已执行：{}", action.label()),
                                                },
                                                Err(e) => SystemCtlMsg::ActionResp {
                                                    action,
                                                    ok: false,
                                                    message: format!(
                                                        "{}失败：{e}",
                                                        action.label()
                                                    ),
                                                },
                                            }
                                        }
                                    }
                                    SystemCtlMsg::VolumeGetReq => match platform.system_volume() {
                                        Some(volume) => SystemCtlMsg::VolumeResp {
                                            ok: true,
                                            volume,
                                            message: String::new(),
                                        },
                                        None => SystemCtlMsg::VolumeResp {
                                            ok: false,
                                            volume: AudioVolume::default(),
                                            message: "当前系统不支持读取主音量".to_owned(),
                                        },
                                    },
                                    SystemCtlMsg::VolumeSetReq { percent, muted } => {
                                        if !conn.granted.contains(Capability::Input)
                                            && !conn.granted.contains(Capability::Audio)
                                        {
                                            SystemCtlMsg::VolumeResp {
                                                ok: false,
                                                volume: AudioVolume::default(),
                                                message: "当前会话未授予音量控制权限".to_owned(),
                                            }
                                        } else {
                                            match platform.set_system_volume(percent, muted) {
                                                Ok(volume) => SystemCtlMsg::VolumeResp {
                                                    ok: true,
                                                    volume,
                                                    message: String::new(),
                                                },
                                                Err(e) => SystemCtlMsg::VolumeResp {
                                                    ok: false,
                                                    volume: AudioVolume::default(),
                                                    message: format!("调整音量失败：{e}"),
                                                },
                                            }
                                        }
                                    }
                                    SystemCtlMsg::InfoReq => {
                                        let info = platform.info();
                                        let prefs = self
                                            .prefs_path
                                            .as_deref()
                                            .map(Prefs::load)
                                            .unwrap_or_default();
                                        let name = self
                                            .remote_settings_host
                                            .as_deref()
                                            .map(RemoteSettingsHost::device_name)
                                            .unwrap_or_default();
                                        let esc = |s: &str| {
                                            s.replace('\\', "\\\\").replace('"', "\\\"")
                                        };
                                        let json = format!(
                                            r#"{{"version":"{}","os":"{}","name":"{}","backend":"{}","terminal_granted":{},"allow_remote_shell":{},"allow_remote_settings":{},"privacy_active":{},"displays":{}}}"#,
                                            env!("CARGO_PKG_VERSION"),
                                            Os::current().id(),
                                            esc(&name),
                                            esc(info.name),
                                            conn.granted.contains(Capability::Terminal),
                                            prefs.allow_remote_shell,
                                            prefs.allow_remote_settings,
                                            platform.privacy_screen_active(),
                                            conn.displays.len(),
                                        );
                                        SystemCtlMsg::InfoResp(json)
                                    }
                                    SystemCtlMsg::ActionResp { .. }
                                    | SystemCtlMsg::VolumeResp { .. }
                                    | SystemCtlMsg::InfoResp(_) => continue,
                                };
                                let _ = conn
                                    .link
                                    .send(ChannelKind::Data, encode_system_ctl(&resp));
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
                        } else if let Some(req) = decode_privacy_set_request(&payload) {
                            if can_control_privacy(conn) {
                                let supported = platform.info().capabilities.privacy_screen;
                                match req {
                                    PrivacyRequest::SessionOn => {
                                        if self.privacy.acquire(conn.privacy_owner_id, platform) {
                                            conn.privacy_enabled = true;
                                            self.message = Some(
                                                "远端已开启本机隐私黑屏防窥（本机按 Ctrl+Alt+Esc / ⌃⌥Esc 可随时解除）"
                                                    .to_owned(),
                                            );
                                            self.message_expires =
                                                Some(Instant::now() + Duration::from_secs(5));
                                        } else {
                                            conn.privacy_enabled = platform.privacy_screen_active();
                                        }
                                    }
                                    PrivacyRequest::PersistentOn => {
                                        if self.privacy.acquire(PERSISTENT_PRIVACY_OWNER, platform) {
                                            conn.privacy_enabled = true;
                                            self.message = Some(
                                                "远端已开启本机隐私黑屏防窥（本机按 Ctrl+Alt+Esc / ⌃⌥Esc 可随时解除）"
                                                    .to_owned(),
                                            );
                                            self.message_expires =
                                                Some(Instant::now() + Duration::from_secs(5));
                                        } else {
                                            conn.privacy_enabled = platform.privacy_screen_active();
                                        }
                                    }
                                    PrivacyRequest::Off => {
                                        let _ = self.privacy.release_explicit(platform);
                                        conn.privacy_enabled = platform.privacy_screen_active();
                                        if !conn.privacy_enabled {
                                            self.message =
                                                Some("已关闭本机隐私黑屏防窥".to_owned());
                                            self.message_expires =
                                                Some(Instant::now() + Duration::from_secs(5));
                                        }
                                    }
                                }
                                let active = platform.privacy_screen_active();
                                conn.privacy_enabled = active;
                                let _ = conn
                                    .link
                                    .send(ChannelKind::Data, encode_privacy_state(supported, active));
                            }
                        } else if let Some(want) = decode_sleep_on_disconnect_set(&payload) {
                            if can_control_privacy(conn) {
                                conn.sleep_on_disconnect = want;
                                let _ = conn.link.send(
                                    ChannelKind::Data,
                                    encode_sleep_on_disconnect_state(conn.sleep_on_disconnect),
                                );
                            }
                        } else if is_tunnel_message(&payload) {
                            let allow_tun = conn.active
                                && (conn.same_account
                                    || conn.granted.contains(Capability::Terminal)
                                    || conn.granted.contains(Capability::DeviceAdmin)
                                    || conn.granted.contains(Capability::SshForward));
                            if allow_tun && let Some(msg) = decode_tunnel(&payload) {
                                let allow_non_lo = self.allow_non_loopback_tunnel;
                                let hub = conn.tunnel.get_or_insert_with(|| {
                                    Arc::new(TunnelHub::with_policy(
                                        conn.link.clone(),
                                        allow_non_lo,
                                    ))
                                });
                                hub.on_message(msg);
                            }
                        } else if let Some(req) = decode_privacy_set_request(&payload) {
                            if can_control_privacy(conn) {
                                let supported = platform.info().capabilities.privacy_screen;
                                match req {
                                    PrivacyRequest::SessionOn => {
                                        let _ = self.privacy.acquire(conn.privacy_owner_id, platform);
                                    }
                                    PrivacyRequest::PersistentOn => {
                                        let _ =
                                            self.privacy.acquire(PERSISTENT_PRIVACY_OWNER, platform);
                                    }
                                    PrivacyRequest::Off => {
                                        let _ = self.privacy.release_explicit(platform);
                                    }
                                }
                                let active = platform.privacy_screen_active();
                                conn.privacy_enabled = active;
                                let _ = conn
                                    .link
                                    .send(ChannelKind::Data, encode_privacy_state(supported, active));
                            }
                        } else if let Some(want) = decode_sleep_on_disconnect_set(&payload) {
                            if can_control_privacy(conn) {
                                conn.sleep_on_disconnect = want;
                                let _ = conn.link.send(
                                    ChannelKind::Data,
                                    encode_sleep_on_disconnect_state(conn.sleep_on_disconnect),
                                );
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
                        } else if conn.granted.contains(Capability::Terminal)
                            && is_shell_message(&payload)
                            && let Some(msg) = decode_shell(&payload)
                        {
                            let hub = conn
                                .shell
                                .get_or_insert_with(|| AgentShellHub::new(conn.link.clone()));
                            hub.on_message(msg);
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
            let tracks_liveness = conn.granted.contains(Capability::Input)
                || conn.granted.contains(Capability::View);
            if conn.active
                && tracks_liveness
                && conn.last_peer_rx.elapsed() >= dead_peer_timeout(conn.link.path_kind())
            {
                conn.lost = Some("控制端心跳超时，已自动释放被控状态".to_owned());
                conn.session.transport_lost();
            }
            if conn.active
                && conn.granted.contains(Capability::ClipboardOut)
                && let Some(c) = &mut conn.clipboard
            {
                for msg in c.poll_frames(platform) {
                    let _ = conn.link.send(ChannelKind::Data, msg);
                }
            }
            if conn.active {
                let actual = platform.privacy_screen_active();
                if conn.privacy_enabled != actual {
                    if !actual {
                        // 本机紧急热键（Ctrl+Alt+Esc / Control+Option+Esc）或其他控制端解除了隐私黑屏：同步通知控制端。
                        self.privacy.clear_on_external_off();
                        self.message = Some("本机隐私黑屏已解除".to_owned());
                        self.message_expires = Some(Instant::now() + Duration::from_secs(5));
                    }
                    conn.privacy_enabled = actual;
                    let supported = platform.info().capabilities.privacy_screen;
                    let _ = conn
                        .link
                        .send(ChannelKind::Data, encode_privacy_state(supported, actual));
                }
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
        self.tick_aux_conns(platform);
    }

    /// 驱动所有并发辅助会话（共享 `arbiter` 输入租约，互不干扰地提供终端、文件、系统信息与加密隧道）。
    fn tick_aux_conns(&mut self, platform: &dyn PlatformBackend) {
        if self.aux_conns.is_empty() {
            return;
        }
        let allow_non_lo = self.allow_non_loopback_tunnel;
        let prefs_path = self.prefs_path.clone();
        let files_dir = self.files_dir.clone();
        let remote_settings_host = self.remote_settings_host.clone();
        let ssh_forward = self.ssh_forward;
        let mut closed_indices = Vec::new();

        for (idx, conn) in self.aux_conns.iter_mut().enumerate() {
            while let Some(event) = conn.link.try_recv() {
                let now = conn.now();
                if matches!(event, LinkEvent::Frame { .. }) {
                    conn.last_peer_rx = Instant::now();
                }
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
                        if is_tunnel_message(&payload) {
                            let allow_tun = conn.active
                                && (conn.same_account
                                    || conn.granted.contains(Capability::Terminal)
                                    || conn.granted.contains(Capability::DeviceAdmin)
                                    || conn.granted.contains(Capability::SshForward));
                            if allow_tun && let Some(msg) = decode_tunnel(&payload) {
                                let hub = conn.tunnel.get_or_insert_with(|| {
                                    Arc::new(TunnelHub::with_policy(
                                        conn.link.clone(),
                                        allow_non_lo,
                                    ))
                                });
                                hub.on_message(msg);
                            }
                        } else if is_file_browser_message(&payload) {
                            if conn.active && let Some(msg) = decode_file_browser(&payload) {
                                match msg {
                                    FileBrowserMsg::ListReq(path) => {
                                        if conn.granted.contains(Capability::FileOut) {
                                            let listing = list_local_dir_in(
                                                &path,
                                                files_dir.as_deref(),
                                            );
                                            let _ = conn.link.send(
                                                ChannelKind::Data,
                                                encode_list_resp(&listing),
                                            );
                                        }
                                    }
                                    FileBrowserMsg::DownloadReq(path) => {
                                        conn.start_download(&path);
                                    }
                                    FileBrowserMsg::SetUploadDir(path) => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_SET_UPLOAD_DIR, "对方未允许写入文件")
                                        } else if let Some(rx) = &mut conn.files {
                                            match rx.set_target_dir(&path) {
                                                Ok(p) => encode_op_resp(
                                                    true,
                                                    OP_SET_UPLOAD_DIR,
                                                    &format!("上传目录已设为：{}", p.display()),
                                                ),
                                                Err(e) => encode_op_resp(false, OP_SET_UPLOAD_DIR, &e),
                                            }
                                        } else {
                                            encode_op_resp(false, OP_SET_UPLOAD_DIR, "未启用文件接收目录")
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::MkdirReq(path) => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_MKDIR_REQ, "对方未允许写入文件")
                                        } else {
                                            match mkdir_local(&path) {
                                                Ok(m) => encode_op_resp(true, OP_MKDIR_REQ, &m),
                                                Err(e) => encode_op_resp(false, OP_MKDIR_REQ, &e),
                                            }
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::DeleteReq(path) => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_DELETE_REQ, "对方未允许写入文件")
                                        } else {
                                            match delete_local(&path) {
                                                Ok(m) => encode_op_resp(true, OP_DELETE_REQ, &m),
                                                Err(e) => encode_op_resp(false, OP_DELETE_REQ, &e),
                                            }
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::RenameReq { from, to } => {
                                        let resp = if !conn.granted.contains(Capability::FileIn) {
                                            encode_op_resp(false, OP_RENAME_REQ, "对方未允许写入文件")
                                        } else {
                                            match rename_local(&from, &to) {
                                                Ok(m) => encode_op_resp(true, OP_RENAME_REQ, &m),
                                                Err(e) => encode_op_resp(false, OP_RENAME_REQ, &e),
                                            }
                                        };
                                        let _ = conn.link.send(ChannelKind::Data, resp);
                                    }
                                    FileBrowserMsg::ListResp(_) | FileBrowserMsg::OpResp { .. } => {}
                                }
                            }
                        } else if is_system_ctl_message(&payload) {
                            if conn.active && let Some(msg) = decode_system_ctl(&payload) {
                                let resp = match msg {
                                    SystemCtlMsg::InfoReq => {
                                        let info = platform.info();
                                        let prefs = prefs_path
                                            .as_deref()
                                            .map(Prefs::load)
                                            .unwrap_or_default();
                                        let name = remote_settings_host
                                            .as_deref()
                                            .map(RemoteSettingsHost::device_name)
                                            .unwrap_or_default();
                                        let esc = |s: &str| {
                                            s.replace('\\', "\\\\").replace('"', "\\\"")
                                        };
                                        let json = format!(
                                            r#"{{"version":"{}","os":"{}","name":"{}","backend":"{}","terminal_granted":{},"allow_remote_shell":{},"allow_remote_settings":{},"privacy_active":{},"displays":{}}}"#,
                                            env!("CARGO_PKG_VERSION"),
                                            Os::current().id(),
                                            esc(&name),
                                            esc(info.name),
                                            conn.granted.contains(Capability::Terminal),
                                            prefs.allow_remote_shell,
                                            prefs.allow_remote_settings,
                                            platform.privacy_screen_active(),
                                            conn.displays.len(),
                                        );
                                        SystemCtlMsg::InfoResp(json)
                                    }
                                    SystemCtlMsg::VolumeGetReq => match platform.system_volume() {
                                        Some(volume) => SystemCtlMsg::VolumeResp {
                                            ok: true,
                                            volume,
                                            message: String::new(),
                                        },
                                        None => SystemCtlMsg::VolumeResp {
                                            ok: false,
                                            volume: AudioVolume::default(),
                                            message: "当前系统不支持读取主音量".to_owned(),
                                        },
                                    },
                                    SystemCtlMsg::ActionReq(action) => {
                                        let power_op = matches!(
                                            action,
                                            SystemAction::Reboot | SystemAction::Shutdown
                                        );
                                        if !conn.same_account {
                                            SystemCtlMsg::ActionResp {
                                                action,
                                                ok: false,
                                                message: "仅同账号本人设备可执行系统操作".to_owned(),
                                            }
                                        } else if power_op && !conn.granted.contains(Capability::DeviceAdmin) {
                                            SystemCtlMsg::ActionResp {
                                                action,
                                                ok: false,
                                                message: "辅助会话缺少设备管理权限".to_owned(),
                                            }
                                        } else {
                                            match platform.perform_system_action(action) {
                                                Ok(()) => SystemCtlMsg::ActionResp {
                                                    action,
                                                    ok: true,
                                                    message: format!("已执行：{}", action.label()),
                                                },
                                                Err(e) => SystemCtlMsg::ActionResp {
                                                    action,
                                                    ok: false,
                                                    message: format!("{}失败：{e}", action.label()),
                                                },
                                            }
                                        }
                                    }
                                    SystemCtlMsg::VolumeSetReq { percent, muted } => {
                                        match platform.set_system_volume(percent, muted) {
                                            Ok(volume) => SystemCtlMsg::VolumeResp {
                                                ok: true,
                                                volume,
                                                message: String::new(),
                                            },
                                            Err(e) => SystemCtlMsg::VolumeResp {
                                                ok: false,
                                                volume: AudioVolume::default(),
                                                message: format!("调整音量失败：{e}"),
                                            },
                                        }
                                    }
                                    SystemCtlMsg::ActionResp { .. }
                                    | SystemCtlMsg::VolumeResp { .. }
                                    | SystemCtlMsg::InfoResp(_) => continue,
                                };
                                let _ = conn
                                    .link
                                    .send(ChannelKind::Data, encode_system_ctl(&resp));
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
                        } else if let Some(req) = decode_privacy_set_request(&payload) {
                            if can_control_privacy(conn) {
                                let supported = platform.info().capabilities.privacy_screen;
                                match req {
                                    PrivacyRequest::SessionOn => {
                                        let _ = self.privacy.acquire(conn.privacy_owner_id, platform);
                                    }
                                    PrivacyRequest::PersistentOn => {
                                        let _ =
                                            self.privacy.acquire(PERSISTENT_PRIVACY_OWNER, platform);
                                    }
                                    PrivacyRequest::Off => {
                                        let _ = self.privacy.release_explicit(platform);
                                    }
                                }
                                let active = platform.privacy_screen_active();
                                conn.privacy_enabled = active;
                                let _ = conn
                                    .link
                                    .send(ChannelKind::Data, encode_privacy_state(supported, active));
                            }
                        } else if let Some(want) = decode_sleep_on_disconnect_set(&payload) {
                            if can_control_privacy(conn) {
                                conn.sleep_on_disconnect = want;
                                let _ = conn.link.send(
                                    ChannelKind::Data,
                                    encode_sleep_on_disconnect_state(conn.sleep_on_disconnect),
                                );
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
                        } else if conn.granted.contains(Capability::Terminal)
                            && is_shell_message(&payload)
                            && let Some(msg) = decode_shell(&payload)
                        {
                            let hub = conn
                                .shell
                                .get_or_insert_with(|| AgentShellHub::new(conn.link.clone()));
                            hub.on_message(msg);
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
            let mut is_closed = false;
            while let Some(out) = conn.session.poll_output() {
                match out {
                    AgentOutput::SendControl(m) => wire::send_control(&conn.link, &m),
                    AgentOutput::PromptConsent { requested } => conn.prompt = Some(requested),
                    AgentOutput::DismissConsent => conn.prompt = None,
                    AgentOutput::Activated { .. } => {
                        conn.active = true;
                        conn.last_peer_rx = Instant::now();
                        let supported = platform.info().capabilities.privacy_screen;
                        let actual = platform.privacy_screen_active();
                        conn.privacy_enabled = actual;
                        let _ = conn
                            .link
                            .send(ChannelKind::Data, encode_privacy_state(supported, actual));
                        let _ = conn.link.send(
                            ChannelKind::Data,
                            encode_sleep_on_disconnect_state(conn.sleep_on_disconnect),
                        );
                        if !conn.displays.is_empty() {
                            let _ = conn
                                .link
                                .send(ChannelKind::Data, wire::encode_displays(&conn.displays));
                        }
                        if conn.granted.contains(Capability::View)
                            && let Some(start) = &mut self.view_starter
                            && let Ok(v) = start(conn.link.clone(), &conn.displays)
                        {
                            conn.view = Some(v);
                        }
                    }
                    AgentOutput::Inject(event) => {
                        if let Some(inj) = &mut conn.injector {
                            inject(inj.as_mut(), event);
                            conn.injected += 1;
                        }
                    }
                    AgentOutput::ReturnLease(lease) => {
                        self.arbiter.release(lease);
                    }
                    AgentOutput::Closed { .. } => is_closed = true,
                }
            }
            if conn.active {
                let actual = platform.privacy_screen_active();
                if conn.privacy_enabled != actual {
                    if !actual {
                        self.privacy.clear_on_external_off();
                    }
                    conn.privacy_enabled = actual;
                    let supported = platform.info().capabilities.privacy_screen;
                    let _ = conn
                        .link
                        .send(ChannelKind::Data, encode_privacy_state(supported, actual));
                }
                if conn.granted.contains(Capability::FileIn)
                    && conn.files.is_none()
                    && let Some(dir) = &files_dir
                {
                    conn.files = Some(FileReceiver::new(dir.clone()));
                }
                if conn.granted.contains(Capability::SshForward)
                    && conn.ssh.is_none()
                    && let Some(target) = ssh_forward
                    && let Ok(fwd) = AgentSshForwarder::connect(target, conn.link.clone())
                {
                    conn.ssh = Some(fwd);
                }
            }
            if is_closed {
                closed_indices.push(idx);
            }
        }
        for idx in closed_indices.into_iter().rev() {
            let mut conn = self.aux_conns.swap_remove(idx);
            let owner = conn.privacy_owner_id;
            let had_privacy = conn.privacy_enabled;
            conn.privacy_enabled = false;
            if let Some(t) = conn.tunnel.take() {
                t.shutdown();
            }
            let old = (
                conn.view.take(),
                conn.ssh.take(),
                conn.shell.take(),
                conn.audio.take(),
            );
            drop_async(old);
            conn.injector = None;
            drop_conn_async(conn);
            if had_privacy {
                self.privacy.release_owner(owner, Some(platform));
            }
        }
    }

    fn pump(&mut self, platform: &dyn PlatformBackend) {
        self.drain_outputs(Some(platform), true);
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

    fn drain_outputs(&mut self, platform: Option<&dyn PlatformBackend>, allow_sleep: bool) {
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
                        conn.last_peer_rx = Instant::now();
                        self.message = None;
                        let prefs = self.prefs_path.as_deref().map(Prefs::load).unwrap_or_default();
                        conn.sleep_on_disconnect = prefs.sleep_display_on_disconnect;
                        if let Some(p) = platform {
                            let supported = p.info().capabilities.privacy_screen;
                            let interactive = conn.granted.contains(Capability::View)
                                || conn.granted.contains(Capability::Input);
                            if prefs.privacy_screen_on_remote
                                && supported
                                && interactive
                                && self.privacy.acquire(conn.privacy_owner_id, p)
                            {
                                conn.privacy_enabled = true;
                            } else {
                                conn.privacy_enabled = p.privacy_screen_active();
                            }
                            // 若上一次断开曾自动熄屏，在（可选）挂起隐私黑屏之后立即唤醒显示管线，
                            // 确保远端采集不会卡在息屏黑帧，同时开启隐私防窥时物理屏保持全黑。
                            if interactive {
                                let _ = p.wake_display();
                            }
                            let _ = conn.link.send(
                                ChannelKind::Data,
                                encode_privacy_state(supported, conn.privacy_enabled),
                            );
                        }
                        let _ = conn.link.send(
                            ChannelKind::Data,
                            encode_sleep_on_disconnect_state(conn.sleep_on_disconnect),
                        );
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
                                    if self.options.required == Capability::View {
                                        conn.session.close(CloseReason::Normal);
                                    }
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
                let was_active = conn.active;
                let owner = conn.privacy_owner_id;
                let restore_privacy = conn.privacy_enabled;
                let do_sleep = allow_sleep
                    && was_active
                    && conn.sleep_on_disconnect
                    && reason != CloseReason::LocalDisconnect;
                conn.privacy_enabled = false;
                // 先同步释放输入注入器（立刻松开所有按住按键），其余流/ConPTY 与连接关闭交给后台异步回收，
                // 避免 DXGI / MF / WASAPI / ConPTY / TCP 关闭卡顿冻结主界面。
                conn.injector = None;
                drop_conn_async(conn);
                if restore_privacy {
                    self.privacy.release_owner(owner, platform);
                }
                if do_sleep {
                    schedule_display_sleep(platform);
                }
            }
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let mut owners = Vec::new();
        if let Some(conn) = &mut self.conn
            && conn.privacy_enabled
        {
            conn.privacy_enabled = false;
            owners.push(conn.privacy_owner_id);
        }
        for conn in &mut self.aux_conns {
            if conn.privacy_enabled {
                conn.privacy_enabled = false;
                owners.push(conn.privacy_owner_id);
            }
        }
        for owner in owners {
            self.privacy.release_owner(owner, None);
        }
    }
}

fn schedule_display_sleep(platform: Option<&dyn PlatformBackend>) {
    #[cfg(test)]
    {
        if let Some(p) = platform {
            let _ = p.sleep_display();
        }
    }
    #[cfg(not(test))]
    {
        let _ = platform;
        let _ = thread::Builder::new()
            .name("rf-sleep-display".to_owned())
            .spawn(|| {
                thread::sleep(Duration::from_millis(180));
                let _ = rf_platform::platform_backend().sleep_display();
            });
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

#[derive(PartialEq, Eq)]
struct AgentUiDigest {
    listening: Option<SocketAddr>,
    relay: bool,
    conn: Option<(
        Fingerprint,
        bool,
        Option<CapabilitySet>,
        usize,
        bool,
        bool,
    )>,
    message: Option<String>,
    attention: bool,
}

impl AgentUiDigest {
    fn capture(agent: &Agent) -> (Self, u64) {
        let injected = agent.conn.as_ref().map_or(0, |c| c.injected);
        let digest = Self {
            listening: agent.listening(),
            relay: agent.relay_connected(),
            conn: agent.conn.as_ref().map(|c| {
                (
                    c.peer_fingerprint(),
                    c.active,
                    c.prompt,
                    c.files.as_ref().map_or(0, |f| f.saved.len()),
                    c.privacy_enabled,
                    c.sleep_on_disconnect,
                )
            }),
            message: agent.message.clone(),
            attention: agent.attention,
        };
        (digest, injected)
    }
}

/// 在独立后台线程驱动 [`Agent::tick`] 与同账号自动同意回调，把远端键鼠注入、画面推流与会话握手彻底从 GUI 主线程解耦。
///
/// 即使 GUI 主线程正处于系统模态循环中（例如 Windows 下远端鼠标点击本程序窗口的最小化/最大化/关闭按钮
/// 或拖动标题栏进入 `DefWindowProcW` 模态追踪循环等待 `WM_LBUTTONUP`），本后台线程仍能以亚毫秒延迟注入
/// 松键与移动事件并响应 `rustflows ctl`，彻底杜绝同线程模态循环自死锁。
pub struct AgentWorker {
    agent: Arc<Mutex<Agent>>,
    wake_flag: Arc<AtomicBool>,
    wake_lock: Arc<Mutex<()>>,
    wake_cv: Arc<Condvar>,
    stop: Arc<AtomicBool>,
    ui_waker: Arc<Mutex<Option<Waker>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AgentWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentWorker")
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl AgentWorker {
    /// 包装一个 [`Agent`]（初始不拉起后台线程，测试或离屏截图零额外线程开销）。
    pub fn new(agent: Agent) -> Self {
        Self {
            agent: Arc::new(Mutex::new(agent)),
            wake_flag: Arc::new(AtomicBool::new(false)),
            wake_lock: Arc::new(Mutex::new(())),
            wake_cv: Arc::new(Condvar::new()),
            stop: Arc::new(AtomicBool::new(false)),
            ui_waker: Arc::new(Mutex::new(None)),
            thread: None,
        }
    }

    /// 供底层网络 `Link` / `Listener` / `Relay` 使用的唤醒器：毫秒级唤醒后台驱动线程。
    pub fn waker(&self) -> Waker {
        let flag = self.wake_flag.clone();
        let lock = self.wake_lock.clone();
        let cv = self.wake_cv.clone();
        Arc::new(move || {
            flag.store(true, Ordering::Release);
            let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            cv.notify_one();
        })
    }

    /// 主动唤醒后台驱动线程一次（例如界面修改设置、投递外部连接或点击同意/拒绝后）。
    pub fn notify(&self) {
        self.wake_flag.store(true, Ordering::Release);
        let _guard = self.wake_lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.wake_cv.notify_one();
    }

    /// 绑定界面唤醒器：当被控端状态发生变化时按需通知 GUI 重绘（高频键鼠计数按 60ms 节流）。
    pub fn set_ui_waker(&self, waker: Option<Waker>) {
        *self
            .ui_waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = waker;
    }

    /// 后台驱动线程是否已启动。
    pub fn is_running(&self) -> bool {
        self.thread.is_some()
    }

    /// 启动独立后台驱动线程（幂等：已启动时直接返回）。
    pub fn start_driver<F>(&mut self, thread_name: &str, post_tick: F)
    where
        F: Fn(&mut Agent, &dyn PlatformBackend) + Send + Sync + 'static,
    {
        self.start_driver_with_platform(thread_name, rf_platform::platform_backend, post_tick);
    }

    fn start_driver_with_platform<B, P, F>(&mut self, thread_name: &str, make_platform: P, post_tick: F)
    where
        B: PlatformBackend,
        P: Fn() -> B + Send + 'static,
        F: Fn(&mut Agent, &dyn PlatformBackend) + Send + Sync + 'static,
    {
        if self.thread.is_some() {
            return;
        }
        self.stop.store(false, Ordering::Release);
        let agent = self.agent.clone();
        let wake_flag = self.wake_flag.clone();
        let wake_lock = self.wake_lock.clone();
        let wake_cv = self.wake_cv.clone();
        let stop = self.stop.clone();
        let ui_waker = self.ui_waker.clone();
        self.thread = thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                let backend = make_platform();
                let mut last_counter_wake = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    let (active, notify_ui) = {
                        let mut a = agent.lock().unwrap_or_else(PoisonError::into_inner);
                        let (before, before_inj) = AgentUiDigest::capture(&a);
                        a.tick(&backend);
                        post_tick(&mut a, &backend);
                        let (after, after_inj) = AgentUiDigest::capture(&a);
                        let active = a.conn.is_some() || a.aux_count() > 0;
                        let important = before != after;
                        let counter = before_inj != after_inj
                            && last_counter_wake.elapsed() >= Duration::from_millis(60);
                        if counter {
                            last_counter_wake = Instant::now();
                        }
                        (active, important || counter)
                    };
                    if notify_ui
                        && let Some(w) = ui_waker
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone()
                    {
                        w();
                    }
                    let wait = if active {
                        Duration::from_millis(8)
                    } else {
                        Duration::from_millis(100)
                    };
                    if !wake_flag.swap(false, Ordering::AcqRel) && !stop.load(Ordering::Acquire) {
                        let guard = wake_lock.lock().unwrap_or_else(PoisonError::into_inner);
                        if !wake_flag.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                            let _ = wake_cv.wait_timeout(guard, wait);
                        }
                        wake_flag.store(false, Ordering::Release);
                    }
                }
            })
            .ok();
    }

    /// 停止后台驱动线程（有界等待 300ms，绝不阻塞退出）。
    pub fn stop_driver(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake_flag.store(true, Ordering::Release);
        {
            let _guard = self.wake_lock.lock().unwrap_or_else(PoisonError::into_inner);
            self.wake_cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            join_bounded(t, Duration::from_millis(300));
        }
    }

    /// 停止后台驱动线程并关闭底层 [`Agent`] 监听与连接。
    pub fn stop(&mut self) {
        self.stop_driver();
        self.with(|a| a.stop());
    }

    /// 短期加锁读取或修改底层 [`Agent`]（仅做内存操作，绝不在闭包内长耗时阻塞）。
    pub fn with<R>(&self, f: impl FnOnce(&mut Agent) -> R) -> R {
        let mut guard = self.agent.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut guard)
    }

    /// 短期加锁只读访问底层 [`Agent`]。
    pub fn read<R>(&self, f: impl FnOnce(&Agent) -> R) -> R {
        let guard = self.agent.lock().unwrap_or_else(PoisonError::into_inner);
        f(&guard)
    }

    /// 当前监听地址（未启动监听返回 `None`）。
    pub fn listening(&self) -> Option<SocketAddr> {
        self.read(Agent::listening)
    }

    /// 中继是否已就绪。
    pub fn relay_connected(&self) -> bool {
        self.read(Agent::relay_connected)
    }
}

impl Drop for AgentWorker {
    fn drop(&mut self) {
        self.stop_driver();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Mutex;

    use rf_core::{ControllerConfig, ControllerOutput, ControllerSession};
    use rf_input::HidUsage;
    use rf_platform::{BackendInfo, Permission, PermissionState, PlatformError};

    use super::*;

    #[derive(Default)]
    struct DummyInjector(Arc<Mutex<Vec<(u16, bool)>>>);

    impl InputInjector for DummyInjector {
        fn pointer_absolute(&mut self, _display: u32, _x: u16, _y: u16) {}
        fn pointer_relative(&mut self, _dx: i32, _dy: i32) {}
        fn button(&mut self, _button: u8, _pressed: bool) {}
        fn wheel(&mut self, _dx: i32, _dy: i32) {}
        fn key(&mut self, usage: u16, pressed: bool) {
            if let Ok(mut g) = self.0.lock() {
                g.push((usage, pressed));
            }
        }
    }

    #[derive(Clone, Default)]
    struct MockPlatform {
        keys: Arc<Mutex<Vec<(u16, bool)>>>,
        privacy_supported: bool,
        privacy_active: Arc<AtomicBool>,
        sleep_calls: Arc<Mutex<u32>>,
        wake_calls: Arc<Mutex<u32>>,
        wake_saw_privacy: Arc<AtomicBool>,
    }

    impl PlatformBackend for MockPlatform {
        fn info(&self) -> BackendInfo {
            let mut info = BackendInfo::unimplemented("mock");
            info.capabilities.privacy_screen = self.privacy_supported;
            info
        }
        fn permission(&self, _p: Permission) -> PermissionState {
            PermissionState::Granted
        }
        fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
            Ok(Box::new(DummyInjector(self.keys.clone())))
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
        fn sleep_display(&self) -> Result<(), PlatformError> {
            *self.sleep_calls.lock().unwrap() += 1;
            Ok(())
        }
        fn wake_display(&self) -> Result<(), PlatformError> {
            *self.wake_calls.lock().unwrap() += 1;
            self.wake_saw_privacy
                .store(self.privacy_active.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        }
    }

    fn kvm_agent() -> Agent {
        Agent::new(AgentOptions {
            grantable: CapabilitySet::EMPTY.with(Capability::Input),
            required: Capability::Input,
            thread_name: "rf-agent-test",
        })
    }

    fn drive_controller(ctl: &mut ControllerSession, link: &Link) -> bool {
        while let Some(ev) = link.try_recv() {
            if let LinkEvent::Frame {
                kind: ChannelKind::Control,
                payload,
            } = ev
                && let Some(m) = wire::decode_control(&payload)
            {
                ctl.handle_control(0, m);
            }
        }
        while let Some(out) = ctl.poll_output() {
            match out {
                ControllerOutput::SendControl(m) => wire::send_control(link, &m),
                ControllerOutput::SendInput(m) => wire::send_input(link, &m),
                _ => {}
            }
        }
        ctl.is_active()
    }

    #[test]
    fn missing_download_gets_an_error_without_waiting_for_file_data() {
        let dir = std::env::temp_dir().join(format!("rf-agent-download-{}", std::process::id()));
        let p = MockPlatform::default();
        let mut agent = Agent::new(AgentOptions {
            grantable: CapabilitySet::EMPTY.with(Capability::FileOut),
            required: Capability::FileOut,
            thread_name: "rf-download-test",
        })
        .with_transfers(crate::prefs_path(&dir), dir.join("files"));
        let id = Identity::generate().unwrap();
        agent.start(&id, None, 0);
        let port = agent.listening().unwrap().port();
        let link = rf_link::connect(
            &format!("127.0.0.1:{port}"),
            &Identity::generate().unwrap(),
            Some(id.fingerprint()),
            None,
        )
        .unwrap();
        let mut ctl = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::FileOut),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !drive_controller(&mut ctl, &link) && Instant::now() < deadline {
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &p);
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl.is_active());
        let missing = dir.join("nonexistent.txt");
        link.send(
            ChannelKind::Data,
            crate::file_browser::encode_download_req(&missing.to_string_lossy()),
        )
        .unwrap();
        let mut error = None;
        while Instant::now() < deadline {
            agent.tick(&p);
            if let Some(LinkEvent::Frame { kind: ChannelKind::Data, payload }) =
                link.recv_timeout(Duration::from_millis(10))
                && let Some(FileBrowserMsg::OpResp { op: OP_DOWNLOAD_REQ, ok: false, message }) =
                    decode_file_browser(&payload)
            {
                error = Some(message);
                break;
            }
        }
        link.close();
        agent.stop();
        assert!(error.is_some_and(|msg| msg.contains("无法下载文件")));
    }

    #[test]
    fn same_peer_reconnect_preempts_stale_active_session_and_releases_keys() {
        let p = MockPlatform::default();
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let mut agent = kvm_agent();
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();

        // 第一次连接并激活，按下 A 键（模拟旧连接半开卡住、尚未松键）。
        let link1 =
            rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut ctl1 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl1, &link1);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &p);
            }
            if ctl1.is_active() && agent.conn.as_ref().is_some_and(|c| c.active) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl1.is_active());
        ctl1.send_input(10, InputEvent::key_down(HidUsage::A))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            drive_controller(&mut ctl1, &link1);
            agent.tick(&p);
            if p.keys.lock().unwrap().contains(&(HidUsage::A.get(), true)) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(p.keys.lock().unwrap().contains(&(HidUsage::A.get(), true)));

        // 不关闭 link1（模拟网络半开僵尸连接），同一设备发起新连接 link2。
        let link2 =
            rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut ctl2 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl2, &link2);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &p);
            }
            if ctl2.is_active() && agent.conn.as_ref().is_some_and(|c| c.active) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl2.is_active(), "同一设备重连应无缝接管被控端");
        assert!(
            p.keys.lock().unwrap().contains(&(HidUsage::A.get(), false)),
            "替换旧会话时必须先释放按住的键"
        );
        link1.close();
        link2.close();
        agent.stop();
    }

    #[test]
    fn different_peer_still_rejected_while_active() {
        let p = MockPlatform::default();
        let agent_id = Identity::generate().unwrap();
        let ctl1_id = Identity::generate().unwrap();
        let ctl2_id = Identity::generate().unwrap();
        let mut agent = kvm_agent();
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();

        let link1 =
            rf_link::connect(&format!("127.0.0.1:{port}"), &ctl1_id, None, None).unwrap();
        let mut ctl1 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl1, &link1);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &p);
            }
            if ctl1.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl1.is_active());

        // 另一台不同设备尝试连接：必须被拒绝，原有会话不受影响。
        let link2 =
            rf_link::connect(&format!("127.0.0.1:{port}"), &ctl2_id, None, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut closed = false;
        while Instant::now() < deadline {
            agent.tick(&p);
            if matches!(link2.try_recv(), Some(LinkEvent::Closed(_))) || link2.is_closed() {
                closed = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(closed, "已有其他控制端时，第三方设备连接必须被关闭");
        assert_eq!(
            agent.conn.as_ref().map(|c| c.peer_fingerprint()),
            Some(ctl1_id.fingerprint())
        );
        link1.close();
        agent.stop();
    }

    #[test]
    fn silent_dead_peer_auto_releases_agent_session() {
        let p = MockPlatform::default();
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let mut agent = kvm_agent();
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();

        let link =
            rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut ctl = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl, &link);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &p);
            }
            if ctl.is_active() && agent.conn.as_ref().is_some_and(|c| c.active) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(agent.conn.as_ref().is_some_and(|c| c.active));

        // 模拟控制端无任何入站帧超过 dead_peer_timeout（例如突然断网 / 休眠 / 强杀）。
        agent.conn.as_mut().unwrap().last_peer_rx =
            Instant::now() - dead_peer_timeout(PathKind::Direct) - Duration::from_secs(1);
        agent.tick(&p);
        assert!(
            agent.conn.is_none(),
            "超过死对端超时后应自动释放被控连接，不再卡在被控中"
        );
        assert!(
            agent.arbiter.holder().is_none(),
            "释放被控连接时必须归还输入租约"
        );
        link.close();
        agent.stop();
    }

    #[test]
    fn privacy_curtain_and_auto_sleep_lifecycle() {
        let dir = std::env::temp_dir().join(format!("rf-agent-privacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs_file = crate::prefs_path(&dir);
        let prefs = Prefs {
            privacy_screen_on_remote: true,
            sleep_display_on_disconnect: false,
            ..Prefs::default()
        };
        prefs.save(&prefs_file).unwrap();

        let p = MockPlatform {
            privacy_supported: true,
            ..MockPlatform::default()
        };
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let mut agent = kvm_agent().with_transfers(prefs_file.clone(), dir.join("files"));
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();

        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut ctl = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl, &link);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.decide(true, &p);
            }
            if ctl.is_active() && agent.conn.as_ref().is_some_and(|c| c.active) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(p.privacy_screen_active(), "本地偏好开启时激活后应自动进入隐私黑屏");
        assert_eq!(*p.wake_calls.lock().unwrap(), 1, "激活后应主动唤醒可能已熄灭的显示管线");
        assert!(
            p.wake_saw_privacy.load(Ordering::SeqCst),
            "唤醒显示器前必须已先开启隐私黑屏，防止泄露物理画面"
        );

        // 模拟控制端动态开启「解除控制后自动熄灭屏幕」并关闭黑屏。
        link.send(
            ChannelKind::Data,
            crate::video::encode_sleep_on_disconnect_set(true),
        )
        .unwrap();
        link.send(ChannelKind::Data, crate::video::encode_privacy_set(false))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            agent.tick(&p);
            if !p.privacy_screen_active()
                && agent
                    .conn
                    .as_ref()
                    .is_some_and(|c| c.sleep_on_disconnect)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!p.privacy_screen_active());
        assert!(agent.conn.as_ref().unwrap().sleep_on_disconnect);

        // 再次开启隐私黑屏，然后远端主动断开：必须先解除黑屏，再触发自动熄屏。
        link.send(ChannelKind::Data, crate::video::encode_privacy_set(true))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !p.privacy_screen_active() {
            agent.tick(&p);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(p.privacy_screen_active());

        ctl.close(CloseReason::Normal);
        drive_controller(&mut ctl, &link);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && agent.conn.is_some() {
            agent.tick(&p);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(agent.conn.is_none());
        assert!(!p.privacy_screen_active(), "断开连接后必须立即解除隐私黑屏");
        assert_eq!(
            *p.sleep_calls.lock().unwrap(),
            1,
            "开启断开自动熄屏时远端解除控制应触发一次熄屏"
        );
        link.close();
        agent.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_worker_drives_session_on_background_thread() {
        let p = MockPlatform::default();
        let p_bg = p.clone();
        let mut worker = AgentWorker::new(kvm_agent());
        let agent_id = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let w = worker.waker();
        worker.with(|a| a.start(&agent_id, Some(w), 0));
        let port = worker.listening().unwrap().port();
        worker.start_driver_with_platform(
            "rf-agent-test",
            move || p_bg.clone(),
            |agent, platform| {
                if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                    agent.decide(true, platform);
                }
            },
        );

        let link = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl_id, None, None).unwrap();
        let mut ctl = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY.with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        drive_controller(&mut ctl, &link);

        // 主线程不调用 agent.tick()，仅驱动控制端侧：后台线程应自动完成握手并激活会话。
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !ctl.is_active() {
            drive_controller(&mut ctl, &link);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl.is_active(), "后台 AgentWorker 应在主线程不参与的情况下自动激活会话");

        // 发送按下与松开，验证后台线程在主线程完全不调用 agent.tick() 时直接完成注入。
        let a_key = HidUsage::new(0x04).unwrap();
        let _ = ctl.send_input(20, InputEvent::Key { usage: a_key, pressed: true });
        let _ = ctl.send_input(25, InputEvent::Key { usage: a_key, pressed: false });
        drive_controller(&mut ctl, &link);

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && p.keys.lock().unwrap().len() < 2 {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            *p.keys.lock().unwrap(),
            vec![(0x04, true), (0x04, false)],
            "即使 GUI 主线程阻塞于模态循环，后台线程也必须完整注入按下与松开"
        );
        link.close();
        worker.stop();
    }

    #[test]
    fn multi_port_listener_and_concurrent_aux_session_share_single_input_lease() {
        let p = MockPlatform::default();
        let agent_id = Identity::generate().unwrap();
        let human_id = Identity::generate().unwrap();
        let ai_id = Identity::generate().unwrap();

        let mut agent = Agent::new(AgentOptions {
            grantable: CapabilitySet::EMPTY
                .with(Capability::Input)
                .with(Capability::DeviceAdmin)
                .with(Capability::Terminal),
            required: Capability::Input,
            thread_name: "rf-multi-test",
        })
        .with_concurrent_sessions(8);

        // 同时绑定两个独立端口。
        agent.start_addrs(
            &agent_id,
            None,
            &[
                "127.0.0.1:0".parse().unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            ],
        );
        let addrs = agent.listening_addrs();
        assert_eq!(addrs.len(), 2, "应同时成功监听 2 个不同端口");
        assert_ne!(addrs[0].port(), addrs[1].port());

        // 人类主会话连接端口 0（持有唯一输入租约）。
        let link1 = rf_link::connect(&addrs[0].to_string(), &human_id, None, None).unwrap();
        let mut ctl1 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY
                    .with(Capability::Input)
                    .with(Capability::DeviceAdmin),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl1, &link1);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.conn.as_mut().unwrap().same_account = true;
                agent.decide(true, &p);
            }
            if ctl1.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl1.is_active());

        // AI 并发辅助会话连接端口 1：必须成功并行激活，且 Input 租约被安全降级不抢占人类输入！
        let link2 = rf_link::connect(&addrs[1].to_string(), &ai_id, None, None).unwrap();
        let mut ctl2 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY
                    .with(Capability::Input)
                    .with(Capability::DeviceAdmin),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            drive_controller(&mut ctl2, &link2);
            agent.tick(&p);
            agent.approve_aux_where(&p, |_| (true, true, Some("AI-Agent".to_owned())));
            if ctl2.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl2.is_active(), "并发辅助会话应在第二个端口上同时激活");
        assert_eq!(agent.aux_count(), 1);
        let aux_caps = agent.aux_summaries()[0].2;
        assert!(
            !aux_caps.contains(Capability::Input),
            "主会话持有输入租约时，并发辅助会话绝不可抢占输入权"
        );
        assert!(aux_caps.contains(Capability::DeviceAdmin));

        // 人类一键接管断开所有辅助会话后，主会话保持不受影响。
        agent.disconnect_aux_all();
        assert_eq!(agent.aux_count(), 0);
        assert!(agent.conn.as_ref().is_some_and(|c| c.active));

        link1.close();
        link2.close();
        agent.stop();
    }

    #[test]
    fn privacy_aux_conn_and_persistent_owner_sync_without_bounce() {
        let p = MockPlatform {
            privacy_supported: true,
            ..MockPlatform::default()
        };
        let agent_id = Identity::generate().unwrap();
        let ctl1_id = Identity::generate().unwrap();
        let ctl2_id = Identity::generate().unwrap();

        let mut agent = Agent::new(AgentOptions {
            grantable: CapabilitySet::EMPTY
                .with(Capability::Input)
                .with(Capability::View)
                .with(Capability::DeviceAdmin),
            required: Capability::View,
            thread_name: "rf-priv-test",
        })
        .with_concurrent_sessions(4);
        agent.start(&agent_id, None, 0);
        let port = agent.listening().unwrap().port();

        let poll_privacy = |ctl: &mut ControllerSession, link: &Link| -> Option<(bool, bool)> {
            let mut got = None;
            while let Some(ev) = link.try_recv() {
                match ev {
                    LinkEvent::Frame {
                        kind: ChannelKind::Control,
                        payload,
                    } => {
                        if let Some(m) = wire::decode_control(&payload) {
                            ctl.handle_control(0, m);
                        }
                    }
                    LinkEvent::Frame {
                        kind: ChannelKind::Data,
                        payload,
                    } => {
                        if let Some(st) = crate::video::decode_privacy_state(&payload) {
                            got = Some(st);
                        }
                    }
                    _ => {}
                }
            }
            while let Some(out) = ctl.poll_output() {
                if let ControllerOutput::SendControl(m) = out {
                    wire::send_control(link, &m);
                }
            }
            got
        };

        // 主会话激活。
        let link1 = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl1_id, None, None).unwrap();
        let mut ctl1 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY
                    .with(Capability::View)
                    .with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = poll_privacy(&mut ctl1, &link1);
            agent.tick(&p);
            if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                agent.conn.as_mut().unwrap().same_account = true;
                agent.decide(true, &p);
            }
            if ctl1.is_active() && agent.conn.as_ref().is_some_and(|c| c.active) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl1.is_active());

        // 辅助会话（模拟并发 ctl / 另一控制端）接入并发送持久开启指令。
        let link2 = rf_link::connect(&format!("127.0.0.1:{port}"), &ctl2_id, None, None).unwrap();
        let mut ctl2 = ControllerSession::new(
            ControllerConfig {
                requested: CapabilitySet::EMPTY
                    .with(Capability::View)
                    .with(Capability::Input),
                ..ControllerConfig::default()
            },
            0,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let _ = poll_privacy(&mut ctl2, &link2);
            let _ = poll_privacy(&mut ctl1, &link1);
            agent.tick(&p);
            agent.approve_aux_where(&p, |_| (true, true, Some("AuxCtl".to_owned())));
            if ctl2.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl2.is_active());
        assert_eq!(agent.aux_count(), 1);

        // 辅助会话发送持久开启指令：必须生效且同步通知主会话。
        let _ = link2.send(
            ChannelKind::Data,
            crate::video::encode_privacy_set_persistent(true),
        );
        let mut ctl1_saw_on = false;
        let mut ctl2_saw_on = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !(ctl1_saw_on && ctl2_saw_on) {
            agent.tick(&p);
            if poll_privacy(&mut ctl1, &link1) == Some((true, true)) {
                ctl1_saw_on = true;
            }
            if poll_privacy(&mut ctl2, &link2) == Some((true, true)) {
                ctl2_saw_on = true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(p.privacy_screen_active());
        assert!(ctl1_saw_on, "主会话应收到跨连接隐私开启状态同步");
        assert!(ctl2_saw_on, "辅助会话应收到开启回执");

        // 并发辅助会话发送远程设置读取请求（模拟另一 GUI 在线时执行 `ctl settings get`）：必须即时响应！
        let _ = link2.send(
            ChannelKind::Data,
            crate::remote_settings::encode_remote_settings_get(),
        );
        let mut aux_got_settings = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !aux_got_settings {
            agent.tick(&p);
            while let Some(ev) = link2.try_recv() {
                if let LinkEvent::Frame {
                    kind: ChannelKind::Data,
                    payload,
                } = ev
                    && crate::remote_settings::is_remote_settings_message(&payload)
                    && let Some(crate::remote_settings::RemoteSettingsMsg::StateResp(_)) =
                        crate::remote_settings::decode_remote_settings(&payload)
                {
                    aux_got_settings = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            aux_got_settings,
            "主会话在线时，并发辅助连接必须正常响应 RemoteSettingsMsg::GetReq"
        );

        // 断开短连接辅助会话（模拟 ctl.close()）：持久开启的隐私黑屏绝不能被误关！
        link2.close();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && agent.aux_count() > 0 {
            agent.tick(&p);
            let _ = poll_privacy(&mut ctl1, &link1);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(agent.aux_count(), 0);
        assert!(
            p.privacy_screen_active(),
            "持久开启的黑屏在短连接断开后必须保持开启"
        );

        // 主会话显式关闭隐私黑屏：立即关闭并回传状态 false。
        let _ = link1.send(ChannelKind::Data, crate::video::encode_privacy_set(false));
        let mut ctl1_saw_off = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            agent.tick(&p);
            if poll_privacy(&mut ctl1, &link1) == Some((true, false)) {
                ctl1_saw_off = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ctl1_saw_off);
        assert!(!p.privacy_screen_active());

        link1.close();
        agent.stop();
    }
}
