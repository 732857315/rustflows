//! 零信任密文中继与会合（Rendezvous + Blind Relay，README §9.2、§11.4）。
//!
//! 协议刻意保持极简、定长、无状态解析风险：
//!
//! - 请求帧固定 70 字节：`b"RFR1" || op(u8) || service(u8) || fingerprint([u8; 32]) || auth_tag([u8; 32])`
//!   - `op = 1`（Register）：被控端登记自己并保持待命，期间响应 `0xFE` 心跳；
//!   - `op = 2`（Connect）：控制端请求连接到目标指纹与服务；
//! - 配对成功后中继向双方各发 1 字节 `0x01`，随后退化为纯双向字节管道；
//! - 双方立即在管道内执行完整的 `rf-link` TLS 1.3 双向认证握手与公钥指纹固定；
//! - **安全边界**：中继永远只能看到密文；即使中继恶意撮合错误设备，TLS 1.3 握手期的公钥指纹固定
//!   也会立即失败关闭（[`LinkError::FingerprintMismatch`]）。

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::identity::{Fingerprint, Identity};
use crate::link::{PathKind, Waker, client_on_stream, server_config, server_on_stream};
use crate::{Link, LinkError};

/// 中继默认端口。
pub const DEFAULT_RELAY_PORT: u16 = 47800;

const MAGIC: &[u8; 4] = b"RFR1";
const REQ_LEN: usize = 4 + 1 + 1 + 32 + 32;

const OP_REGISTER: u8 = 1;
const OP_CONNECT: u8 = 2;

const STATUS_REGISTERED: u8 = 0x00;
const STATUS_PAIRED: u8 = 0x01;
const STATUS_ERR_AUTH: u8 = 0x02;
const STATUS_ERR_FULL: u8 = 0x03;
const STATUS_ERR_OFFLINE: u8 = 0x04;
const STATUS_ERR_BAD_REQ: u8 = 0x05;
const BYTE_KEEPALIVE: u8 = 0xFE;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const BRIDGE_BUF_SIZE: usize = 64 * 1024;

/// 经中继路由的服务类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RelayService {
    /// 软件 KVM。
    Kvm = 1,
    /// 远程桌面。
    Desktop = 2,
    /// SSH / 无图形终端转发。
    Terminal = 3,
}

impl RelayService {
    /// 服务名称（用于设备目录与日志）。
    pub const fn as_str(self) -> &'static str {
        match self {
            RelayService::Kvm => "kvm",
            RelayService::Desktop => "desktop",
            RelayService::Terminal => "terminal",
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(RelayService::Kvm),
            2 => Some(RelayService::Desktop),
            3 => Some(RelayService::Terminal),
            _ => None,
        }
    }
}

/// 由可选共享口令派生的定长认证标签（口令不以明文出现）。
fn auth_tag(token: Option<&str>) -> [u8; 32] {
    match token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => {
            let mut h = Sha256::new();
            h.update(b"rustflows/relay-auth/v1\0");
            h.update(t.as_bytes());
            h.finalize().into()
        }
        None => [0u8; 32],
    }
}

/// 常数时间比较 32 字节标签，避免时序侧信道。
fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn encode_req(op: u8, service: RelayService, fp: Fingerprint, tag: [u8; 32]) -> [u8; REQ_LEN] {
    let mut buf = [0u8; REQ_LEN];
    buf[..4].copy_from_slice(MAGIC);
    buf[4] = op;
    buf[5] = service as u8;
    buf[6..38].copy_from_slice(fp.as_bytes());
    buf[38..70].copy_from_slice(&tag);
    buf
}

fn decode_req(buf: &[u8; REQ_LEN]) -> Option<(u8, RelayService, Fingerprint, [u8; 32])> {
    if &buf[..4] != MAGIC {
        return None;
    }
    let op = buf[4];
    if !matches!(op, OP_REGISTER | OP_CONNECT) {
        return None;
    }
    let service = RelayService::from_byte(buf[5])?;
    let mut fp = [0u8; 32];
    fp.copy_from_slice(&buf[6..38]);
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&buf[38..70]);
    Some((op, service, Fingerprint::from_bytes(fp), tag))
}

fn dial_tcp(addr: &str, timeout: Duration) -> Result<TcpStream, LinkError> {
    let mut last = None;
    for a in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => {
                s.set_nodelay(true)?;
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) => Err(e.into()),
        None => Err(LinkError::Relay("中继地址无法解析".to_owned())),
    }
}

/// 通过中继连接到指定公钥指纹的设备。
///
/// 必须提供目标设备指纹：配对后立即在管道内做 TLS 1.3 双向握手并固定对方指纹，
/// 中继无法窃听，也无法把连接导向冒充者。
pub fn connect_via_relay(
    relay_addr: &str,
    target: Fingerprint,
    service: RelayService,
    token: Option<&str>,
    identity: &Identity,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    let mut tcp = dial_tcp(relay_addr, CONNECT_TIMEOUT)?;
    tcp.set_read_timeout(Some(CONTROL_TIMEOUT))?;
    tcp.set_write_timeout(Some(CONTROL_TIMEOUT))?;
    let req = encode_req(OP_CONNECT, service, target, auth_tag(token));
    tcp.write_all(&req)?;
    let mut reply = [0u8; 1];
    tcp.read_exact(&mut reply)?;
    match reply[0] {
        STATUS_PAIRED => client_on_stream(tcp, identity, Some(target), PathKind::Relay, waker),
        STATUS_ERR_AUTH => Err(LinkError::Relay("中继访问口令不正确".to_owned())),
        STATUS_ERR_OFFLINE => Err(LinkError::Relay("目标设备未在中继上在线".to_owned())),
        STATUS_ERR_FULL => Err(LinkError::Relay("中继服务器已达连接上限".to_owned())),
        _ => Err(LinkError::Relay("中继拒绝了连接请求".to_owned())),
    }
}

/// 被控端中继待命客户端：持续在中继上登记本机，配对后完成 TLS 1.3 握手并交给上层。
pub struct RelayStandby {
    stop: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    current: Arc<Mutex<Option<TcpStream>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RelayStandby {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayStandby")
            .field("connected", &self.is_connected())
            .finish_non_exhaustive()
    }
}

impl RelayStandby {
    /// 启动后台中继待命线程。
    pub fn start(
        relay_addr: String,
        service: RelayService,
        token: Option<String>,
        identity: Arc<Identity>,
        incoming: std::sync::mpsc::Sender<Link>,
        waker: Option<Waker>,
    ) -> Result<Self, LinkError> {
        let tls_cfg = server_config(&identity)?;
        let fp = identity.fingerprint();
        let tag = auth_tag(token.as_deref());
        let stop = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));
        let current: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));

        let s_flag = stop.clone();
        let c_flag = connected.clone();
        let cur_slot = current.clone();
        let thread = thread::Builder::new()
            .name(format!("rf-relay-{}", service.as_str()))
            .spawn(move || {
                let mut backoff_ms = 500u64;
                while !s_flag.load(Ordering::SeqCst) {
                    match wait_one(
                        &relay_addr,
                        service,
                        fp,
                        tag,
                        &s_flag,
                        &c_flag,
                        &cur_slot,
                    ) {
                        WaitOutcome::Paired(tcp) => {
                            backoff_ms = 500;
                            let cfg = tls_cfg.clone();
                            let tx = incoming.clone();
                            let w = waker.clone();
                            let _ = thread::Builder::new()
                                .name("rf-relay-handshake".to_owned())
                                .spawn(move || {
                                    if let Ok(link) = server_on_stream(tcp, cfg, PathKind::Relay, w.clone())
                                        && tx.send(link).is_ok()
                                        && let Some(wake) = w
                                    {
                                        wake();
                                    }
                                });
                        }
                        WaitOutcome::Stopped => break,
                        WaitOutcome::Retry => {
                            c_flag.store(false, Ordering::SeqCst);
                            sleep_interruptible(&s_flag, Duration::from_millis(backoff_ms));
                            backoff_ms = (backoff_ms * 2).min(15_000);
                        }
                    }
                }
                c_flag.store(false, Ordering::SeqCst);
            })?;

        Ok(Self {
            stop,
            connected,
            current,
            thread: Some(thread),
        })
    }

    /// 是否已与中继保持在线登记。
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }
}

impl Drop for RelayStandby {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.current.lock()
            && let Some(s) = guard.as_ref()
        {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(t) = self.thread.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while !t.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

enum WaitOutcome {
    Paired(TcpStream),
    Retry,
    Stopped,
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(100);
    let mut elapsed = Duration::ZERO;
    while elapsed < total && !stop.load(Ordering::SeqCst) {
        let d = step.min(total - elapsed);
        thread::sleep(d);
        elapsed += d;
    }
}

fn wait_one(
    relay_addr: &str,
    service: RelayService,
    fp: Fingerprint,
    tag: [u8; 32],
    stop: &AtomicBool,
    connected: &AtomicBool,
    current: &Mutex<Option<TcpStream>>,
) -> WaitOutcome {
    let Ok(mut tcp) = dial_tcp(relay_addr, CONNECT_TIMEOUT) else {
        return if stop.load(Ordering::SeqCst) {
            WaitOutcome::Stopped
        } else {
            WaitOutcome::Retry
        };
    };
    if let Ok(clone) = tcp.try_clone()
        && let Ok(mut guard) = current.lock()
    {
        *guard = Some(clone);
    }
    let result = (|| -> WaitOutcome {
        if tcp.set_read_timeout(Some(CONTROL_TIMEOUT)).is_err()
            || tcp.set_write_timeout(Some(CONTROL_TIMEOUT)).is_err()
        {
            return WaitOutcome::Retry;
        }
        let req = encode_req(OP_REGISTER, service, fp, tag);
        if tcp.write_all(&req).is_err() {
            return WaitOutcome::Retry;
        }
        let mut status = [0u8; 1];
        if tcp.read_exact(&mut status).is_err() || status[0] != STATUS_REGISTERED {
            return WaitOutcome::Retry;
        }
        connected.store(true, Ordering::SeqCst);
        // 待命期设置稍大于心跳间隔的读超时，感知静默断网。
        let _ = tcp.set_read_timeout(Some(KEEPALIVE_INTERVAL * 3));
        loop {
            if stop.load(Ordering::SeqCst) {
                return WaitOutcome::Stopped;
            }
            let mut b = [0u8; 1];
            match tcp.read_exact(&mut b) {
                Ok(()) if b[0] == BYTE_KEEPALIVE => {
                    if tcp.write_all(&[BYTE_KEEPALIVE]).is_err() {
                        return WaitOutcome::Retry;
                    }
                }
                Ok(()) if b[0] == STATUS_PAIRED => {
                    return WaitOutcome::Paired(tcp);
                }
                _ => {
                    return if stop.load(Ordering::SeqCst) {
                        WaitOutcome::Stopped
                    } else {
                        WaitOutcome::Retry
                    };
                }
            }
        }
    })();
    if let Ok(mut guard) = current.lock() {
        *guard = None;
    }
    result
}

/// 中继服务器配置。
#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// 监听地址。
    pub listen: SocketAddr,
    /// 可选访问口令（为空时不限制来源；建议公网部署时设置）。
    pub token: Option<String>,
    /// 最大待命设备槽位数。
    pub max_waiting: usize,
    /// 最大并发转发会话数。
    pub max_sessions: usize,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([0, 0, 0, 0], DEFAULT_RELAY_PORT)),
            token: None,
            max_waiting: 1024,
            max_sessions: 256,
        }
    }
}

/// 中继服务器运行统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelayStats {
    /// 当前在线待命的设备服务槽位数。
    pub waiting: usize,
    /// 当前活跃的密文转发会话数。
    pub active_sessions: usize,
    /// 累计成功配对次数。
    pub total_paired: u64,
}

type WaitingKey = (Fingerprint, RelayService);

struct WaitingTable {
    entries: HashMap<WaitingKey, TcpStream>,
    probing: HashSet<WaitingKey>,
}

struct ServerState {
    expected_tag: Option<[u8; 32]>,
    max_waiting: usize,
    max_sessions: usize,
    waiting: Mutex<WaitingTable>,
    waiting_cv: Condvar,
    active_sessions: AtomicUsize,
    total_paired: AtomicU64,
    stop: AtomicBool,
}

impl ServerState {
    fn check_auth(&self, tag: &[u8; 32]) -> bool {
        match &self.expected_tag {
            Some(expected) => ct_eq(expected, tag),
            None => true,
        }
    }
}

struct SessionGuard {
    state: Arc<ServerState>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.state.active_sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 独立的零信任密文中继与会合服务器（`rustflows server`）。
pub struct RelayServer {
    addr: SocketAddr,
    state: Arc<ServerState>,
    accept_thread: Option<JoinHandle<()>>,
    keepalive_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RelayServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayServer")
            .field("addr", &self.addr)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl RelayServer {
    /// 启动中继服务器。
    pub fn start(config: RelayConfig) -> Result<Self, LinkError> {
        let listener = TcpListener::bind(config.listen)?;
        let addr = listener.local_addr()?;
        let expected_tag = config
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| auth_tag(Some(t)));
        let state = Arc::new(ServerState {
            expected_tag,
            max_waiting: config.max_waiting.max(1),
            max_sessions: config.max_sessions.max(1),
            waiting: Mutex::new(WaitingTable {
                entries: HashMap::new(),
                probing: HashSet::new(),
            }),
            waiting_cv: Condvar::new(),
            active_sessions: AtomicUsize::new(0),
            total_paired: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });

        let accept_state = state.clone();
        let accept_thread = thread::Builder::new()
            .name("rf-relay-accept".to_owned())
            .spawn(move || {
                while !accept_state.stop.load(Ordering::SeqCst) {
                    let Ok((stream, _)) = listener.accept() else {
                        if accept_state.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    };
                    if accept_state.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let st = accept_state.clone();
                    let _ = thread::Builder::new()
                        .name("rf-relay-client".to_owned())
                        .spawn(move || handle_client(stream, st));
                }
            })?;

        let ka_state = state.clone();
        let keepalive_thread = thread::Builder::new()
            .name("rf-relay-keepalive".to_owned())
            .spawn(move || {
                while !ka_state.stop.load(Ordering::SeqCst) {
                    sleep_interruptible(&ka_state.stop, KEEPALIVE_INTERVAL);
                    if ka_state.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    keepalive_sweep(&ka_state);
                }
            })?;

        Ok(Self {
            addr,
            state,
            accept_thread: Some(accept_thread),
            keepalive_thread: Some(keepalive_thread),
        })
    }

    /// 实际监听地址。
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// 运行统计。
    pub fn stats(&self) -> RelayStats {
        let waiting = self
            .state
            .waiting
            .lock()
            .map(|t| t.entries.len() + t.probing.len())
            .unwrap_or(0);
        RelayStats {
            waiting,
            active_sessions: self.state.active_sessions.load(Ordering::SeqCst),
            total_paired: self.state.total_paired.load(Ordering::SeqCst),
        }
    }

    /// 停止服务器并关闭所有待命连接。
    pub fn stop(&mut self) {
        if self.state.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // 连接一次自己唤醒阻塞中的 accept。
        let _ = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], self.addr.port())));
        if let Ok(mut table) = self.state.waiting.lock() {
            for (_, s) in table.entries.drain() {
                let _ = s.shutdown(Shutdown::Both);
            }
            table.probing.clear();
            self.state.waiting_cv.notify_all();
        }
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.keepalive_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn keepalive_sweep(state: &ServerState) {
    // 取出快照避免持锁做网络 IO，同时在 probing 集合中登记正在心跳探测的键，
    // 避免并发 OP_CONNECT 在心跳 1–3 秒探测窗口内误判设备离线（心跳配对竞态修复）。
    let keys: Vec<WaitingKey> = state
        .waiting
        .lock()
        .map(|t| t.entries.keys().copied().collect())
        .unwrap_or_default();
    for key in keys {
        let popped = state.waiting.lock().ok().and_then(|mut t| {
            let s = t.entries.remove(&key)?;
            t.probing.insert(key);
            Some(s)
        });
        let Some(mut s) = popped else {
            continue;
        };
        let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let mut pong = [0u8; 1];
        let alive = s.write_all(&[BYTE_KEEPALIVE]).is_ok()
            && s.read_exact(&mut pong).is_ok()
            && pong[0] == BYTE_KEEPALIVE;
        if let Ok(mut t) = state.waiting.lock() {
            t.probing.remove(&key);
            if alive && !state.stop.load(Ordering::SeqCst) {
                // 只在期间没有新注册覆盖时放回。
                t.entries.entry(key).or_insert(s);
            } else {
                let _ = s.shutdown(Shutdown::Both);
            }
            state.waiting_cv.notify_all();
        } else {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

fn handle_client(mut stream: TcpStream, state: Arc<ServerState>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CONTROL_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONTROL_TIMEOUT));
    let mut req = [0u8; REQ_LEN];
    if stream.read_exact(&mut req).is_err() {
        return;
    }
    let Some((op, service, fp, tag)) = decode_req(&req) else {
        let _ = stream.write_all(&[STATUS_ERR_BAD_REQ]);
        return;
    };
    if !state.check_auth(&tag) {
        let _ = stream.write_all(&[STATUS_ERR_AUTH]);
        return;
    }
    let key = (fp, service);
    match op {
        OP_REGISTER => {
            let Ok(mut table) = state.waiting.lock() else {
                return;
            };
            if !table.entries.contains_key(&key)
                && (table.entries.len() + table.probing.len()) >= state.max_waiting
            {
                drop(table);
                let _ = stream.write_all(&[STATUS_ERR_FULL]);
                return;
            }
            if stream.write_all(&[STATUS_REGISTERED]).is_err() {
                return;
            }
            // 同设备重新注册时关闭旧槽位并唤醒可能正在等待的配对请求。
            if let Some(old) = table.entries.insert(key, stream) {
                let _ = old.shutdown(Shutdown::Both);
            }
            state.waiting_cv.notify_all();
        }
        OP_CONNECT => {
            // 原子检查会话上限。
            let prev = state.active_sessions.fetch_add(1, Ordering::SeqCst);
            if prev >= state.max_sessions {
                state.active_sessions.fetch_sub(1, Ordering::SeqCst);
                let _ = stream.write_all(&[STATUS_ERR_FULL]);
                return;
            }
            let guard = SessionGuard {
                state: state.clone(),
            };
            // 若目标设备恰好处于 keepalive_sweep 探测中，短暂等待探测归还槽位，避免误报离线。
            let agent = (|| -> Option<TcpStream> {
                let mut table = state.waiting.lock().ok()?;
                let deadline = Instant::now() + Duration::from_secs(4);
                loop {
                    if let Some(s) = table.entries.remove(&key) {
                        return Some(s);
                    }
                    if !table.probing.contains(&key) || state.stop.load(Ordering::SeqCst) {
                        return None;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return None;
                    }
                    match state.waiting_cv.wait_timeout(table, rem) {
                        Ok((t, _)) => table = t,
                        Err(_) => return None,
                    }
                }
            })();
            let Some(mut agent_stream) = agent else {
                let _ = stream.write_all(&[STATUS_ERR_OFFLINE]);
                return;
            };
            let _ = agent_stream.set_write_timeout(Some(CONTROL_TIMEOUT));
            if agent_stream.write_all(&[STATUS_PAIRED]).is_err() {
                let _ = agent_stream.shutdown(Shutdown::Both);
                let _ = stream.write_all(&[STATUS_ERR_OFFLINE]);
                return;
            }
            if stream.write_all(&[STATUS_PAIRED]).is_err() {
                let _ = agent_stream.shutdown(Shutdown::Both);
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            state.total_paired.fetch_add(1, Ordering::SeqCst);
            let _ = agent_stream.set_read_timeout(None);
            let _ = agent_stream.set_write_timeout(Some(Duration::from_secs(30)));
            let _ = stream.set_read_timeout(None);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
            bridge_streams(stream, agent_stream, guard);
        }
        _ => {
            let _ = stream.write_all(&[STATUS_ERR_BAD_REQ]);
        }
    }
}

/// 盲转发两条 TCP 流中的密文，任一端关闭时同步关闭另一端。
fn bridge_streams(a: TcpStream, b: TcpStream, _guard: SessionGuard) {
    let Ok(a_read) = a.try_clone() else {
        return;
    };
    let Ok(b_write) = b.try_clone() else {
        return;
    };
    let forward = thread::Builder::new()
        .name("rf-relay-pipe".to_owned())
        .spawn(move || copy_half(a_read, b_write));
    copy_half(b, a);
    if let Ok(handle) = forward {
        let _ = handle.join();
    }
}

fn copy_half(mut src: TcpStream, mut dst: TcpStream) {
    let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
    loop {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if dst.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = dst.shutdown(Shutdown::Both);
    let _ = src.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::LinkEvent;
    use rf_proto::ChannelKind;

    fn start_relay(token: Option<&str>) -> RelayServer {
        RelayServer::start(RelayConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            token: token.map(str::to_owned),
            ..RelayConfig::default()
        })
        .unwrap()
    }

    fn wait_until(cond: impl Fn() -> bool) {
        for _ in 0..100 {
            if cond() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(cond(), "等待超时");
    }

    #[test]
    fn end_to_end_tls_over_blind_relay() {
        let relay = start_relay(Some("team-secret"));
        let addr = relay.local_addr().to_string();
        let agent_id = Arc::new(Identity::generate().unwrap());
        let ctl_id = Identity::generate().unwrap();
        let (tx, rx) = mpsc::channel();
        let standby = RelayStandby::start(
            addr.clone(),
            RelayService::Desktop,
            Some("team-secret".to_owned()),
            agent_id.clone(),
            tx,
            None,
        )
        .unwrap();
        wait_until(|| standby.is_connected());
        assert_eq!(relay.stats().waiting, 1);

        let ctl = connect_via_relay(
            &addr,
            agent_id.fingerprint(),
            RelayService::Desktop,
            Some("team-secret"),
            &ctl_id,
            None,
        )
        .unwrap();
        let agent = rx.recv_timeout(Duration::from_secs(5)).unwrap();

        assert_eq!(ctl.path_kind(), PathKind::Relay);
        assert_eq!(agent.path_kind(), PathKind::Relay);
        assert_eq!(ctl.peer_fingerprint(), agent_id.fingerprint());
        assert_eq!(agent.peer_fingerprint(), ctl_id.fingerprint());
        assert_eq!(ctl.verification_code(), agent.verification_code());

        ctl.send(ChannelKind::Control, b"via-relay".to_vec())
            .unwrap();
        let ev = agent.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(ev, LinkEvent::Frame { kind: ChannelKind::Control, payload } if payload == b"via-relay")
        );
        assert_eq!(relay.stats().total_paired, 1);
    }

    #[test]
    fn relay_token_and_offline_are_enforced() {
        let relay = start_relay(Some("right-token"));
        let addr = relay.local_addr().to_string();
        let ctl_id = Identity::generate().unwrap();
        let missing = Identity::generate().unwrap().fingerprint();

        let err = connect_via_relay(
            &addr,
            missing,
            RelayService::Kvm,
            Some("wrong-token"),
            &ctl_id,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, LinkError::Relay(m) if m.contains("口令")));

        let err = connect_via_relay(
            &addr,
            missing,
            RelayService::Kvm,
            Some("right-token"),
            &ctl_id,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, LinkError::Relay(m) if m.contains("在线")));
    }

    /// 即使恶意中继把连接导向另一台冒充设备，TLS 1.3 指纹固定仍会立即拒绝。
    #[test]
    fn lying_relay_cannot_impersonate_target() {
        let victim = Identity::generate().unwrap();
        let attacker = Identity::generate().unwrap();
        let ctl_id = Identity::generate().unwrap();
        let attacker_cfg = server_config(&attacker).unwrap();

        // 模拟一个“说谎的中继”：收到任意 CONNECT 后都回复 PAIRED，然后连到攻击者的 TLS 端。
        let fake_relay = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = fake_relay.local_addr().unwrap().to_string();
        let server_thread = thread::spawn(move || {
            let (mut s, _) = fake_relay.accept().unwrap();
            let mut req = [0u8; REQ_LEN];
            s.read_exact(&mut req).unwrap();
            s.write_all(&[STATUS_PAIRED]).unwrap();
            let _ = server_on_stream(s, attacker_cfg, PathKind::Relay, None);
        });

        let err = connect_via_relay(
            &addr,
            victim.fingerprint(),
            RelayService::Desktop,
            None,
            &ctl_id,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, LinkError::FingerprintMismatch), "{err}");
        server_thread.join().unwrap();
    }

    /// 回归：中继 keepalive 心跳巡检与并发 OP_CONNECT 配对竞态时，绝不能把在线待命设备误判为离线。
    #[test]
    fn keepalive_sweep_concurrent_with_connect_never_drops_online_standby() {
        let relay = start_relay(None);
        let addr = relay.local_addr().to_string();
        let agent_id = Arc::new(Identity::generate().unwrap());
        let ctl_id = Identity::generate().unwrap();
        let (tx, rx) = mpsc::channel();
        let standby = RelayStandby::start(
            addr.clone(),
            RelayService::Desktop,
            None,
            agent_id.clone(),
            tx,
            None,
        )
        .unwrap();

        // 1. 确定性命中 probing 窗口：把在线待命流移入 probing 150ms，期间并发 OP_CONNECT 必须等待归还并配对成功。
        wait_until(|| standby.is_connected());
        let key = (agent_id.fingerprint(), RelayService::Desktop);
        let held_stream = {
            let mut t = relay.state.waiting.lock().unwrap();
            let s = t.entries.remove(&key).expect("standby must be registered");
            t.probing.insert(key);
            s
        };
        let state_bg = relay.state.clone();
        let return_h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            let mut t = state_bg.waiting.lock().unwrap();
            t.probing.remove(&key);
            t.entries.entry(key).or_insert(held_stream);
            state_bg.waiting_cv.notify_all();
        });
        let ctl = connect_via_relay(
            &addr,
            agent_id.fingerprint(),
            RelayService::Desktop,
            None,
            &ctl_id,
            None,
        )
        .expect("probing 期间到达的 OP_CONNECT 绝不能误报离线");
        let agent = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        return_h.join().unwrap();
        assert_eq!(ctl.path_kind(), PathKind::Relay);
        assert_eq!(ctl.peer_fingerprint(), agent_id.fingerprint());
        assert_eq!(agent.peer_fingerprint(), ctl_id.fingerprint());

        // 2. 连续 8 轮并发触发真实 keepalive_sweep 与 OP_CONNECT 配对。
        for _round in 0..8 {
            wait_until(|| standby.is_connected());
            let st = relay.state.clone();
            let sweep_h = thread::spawn(move || keepalive_sweep(&st));
            let ctl = connect_via_relay(
                &addr,
                agent_id.fingerprint(),
                RelayService::Desktop,
                None,
                &ctl_id,
                None,
            )
            .expect("并发 keepalive_sweep 不应影响配对");
            let agent = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            sweep_h.join().unwrap();
            assert_eq!(ctl.path_kind(), PathKind::Relay);
            assert_eq!(ctl.peer_fingerprint(), agent_id.fingerprint());
            assert_eq!(agent.peer_fingerprint(), ctl_id.fingerprint());
        }
    }
}
