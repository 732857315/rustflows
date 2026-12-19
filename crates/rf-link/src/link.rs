//! 连接：握手、帧格式与读写线程。
//!
//! 帧格式（在 TLS 之内）：`通道号 u8 || 长度 u32（大端）|| 载荷`，长度按通道上限检查。
//! 控制与输入走高优先级队列，视频等大流量走低优先级队列；低优先级队列很短，
//! 发送方应在编码前查看 [`Link::bulk_backlog`]，积压时跳过这一帧（README §5.5）。

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rf_proto::ChannelKind;
use rustls::client::Resumption;
use rustls::pki_types::ServerName;
use rustls::server::NoServerSessionStorage;
use rustls::{ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection};
use sha2::{Digest, Sha256};

use crate::LinkError;
use crate::identity::{DEVICE_NAME, Fingerprint, Identity};
use crate::verify::{AnyClient, ServerVerifier, provider};

/// 有新数据或连接关闭时调用，可以从任意线程调用。
pub type Waker = Arc<dyn Fn() + Send + Sync>;

const HEADER: usize = 5;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HIGH_FRAMES: usize = 4096;
const MAX_BULK_FRAMES: usize = 16;
/// 单次 TLS 记录写合批目标上限（不引入等待延迟，仅把队列中已就绪的连续小帧合入单次 TLS 加密与单次系统调用）。
const MAX_TLS_COALESCE_BYTES: usize = 16 * 1024;
/// 读写复用缓冲区收缩阈值，避免偶发大帧后长期占用多余堆内存。
const REUSABLE_BUF_SHRINK_CAP: usize = 256 * 1024;

/// 底层传输控制句柄（用于并发关闭与写出 TLS `close_notify`）。
pub trait StreamControl: Send + Sync {
    /// 立即中断底层读写。
    fn shutdown(&self);
    /// 关闭前尽量写出少量收尾密文（如 TLS `close_notify`）；失败可忽略。
    fn write_close_bytes(&self, _data: &[u8]) {}
}

/// 拆分后的读端、写端与控制句柄三元组。
pub type SplitStream = (
    Box<dyn Read + Send>,
    Box<dyn Write + Send>,
    Arc<dyn StreamControl>,
);

/// 底层双向字节流（TCP 直连、中继连接、UDP P2P 可靠流、Git 密文通道及未来 QUIC 传输）。
///
/// `rf-link` 在任何实现之上均运行完全相同的端到端 TLS 1.3 + SPKI SHA-256 指纹固定
/// 与 6 位承诺验证码流程；底层传输始终只能看到密文。
pub trait ByteStream: Read + Write + Send + 'static {
    /// 对端网络地址（非 IP 传输如 Git 通道可返回未指定地址）。
    fn peer_addr(&self) -> SocketAddr;
    /// 设置读超时（`None` 表示阻塞直到收到数据或关闭）。
    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()>;
    /// 设置写超时。
    fn set_write_timeout(&mut self, dur: Option<Duration>) -> io::Result<()>;
    /// 拆分为独立读端、写端与控制句柄，供并发读写线程使用。
    fn split(self: Box<Self>) -> io::Result<SplitStream>;
}

struct TcpControl(TcpStream);

impl StreamControl for TcpControl {
    fn shutdown(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }

    fn write_close_bytes(&self, data: &[u8]) {
        // 限定极短写超时，避免半开/满缓冲 TCP 在关闭阶段阻塞线程。
        let _ = self.0.set_write_timeout(Some(Duration::from_millis(20)));
        let _ = (&self.0).write(data);
    }
}

impl ByteStream for TcpStream {
    fn peer_addr(&self) -> SocketAddr {
        TcpStream::peer_addr(self)
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)))
    }

    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, dur)
    }

    fn set_write_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        TcpStream::set_write_timeout(self, dur)
    }

    fn split(self: Box<Self>) -> io::Result<SplitStream> {
        let reader = self.try_clone()?;
        let writer = self.try_clone()?;
        Ok((Box::new(reader), Box::new(writer), Arc::new(TcpControl(*self))))
    }
}

fn kind_code(kind: ChannelKind) -> u8 {
    ChannelKind::ALL
        .iter()
        .position(|k| *k == kind)
        .unwrap_or(0) as u8
}

fn kind_from(code: u8) -> Option<ChannelKind> {
    ChannelKind::ALL.get(usize::from(code)).copied()
}

fn is_bulk(kind: ChannelKind) -> bool {
    matches!(
        kind,
        ChannelKind::Video | ChannelKind::Audio | ChannelKind::File
    )
}

/// 连接事件。
#[derive(Debug)]
pub enum LinkEvent {
    /// 收到一帧。
    Frame {
        /// 通道。
        kind: ChannelKind,
        /// 载荷。
        payload: Vec<u8>,
    },
    /// 连接已关闭，附原因。
    Closed(String),
}

#[derive(Default)]
struct Outbox {
    high: VecDeque<(ChannelKind, Vec<u8>)>,
    bulk: VecDeque<(ChannelKind, Vec<u8>)>,
}

struct Shared {
    conn: Mutex<Connection>,
    outbox: Mutex<Outbox>,
    ready: Condvar,
    closed: AtomicBool,
    tls_pending: AtomicBool,
}

impl Shared {
    fn conn(&self) -> Result<MutexGuard<'_, Connection>, String> {
        self.conn.lock().map_err(|_| "内部锁失效".to_owned())
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.ready.notify_all();
    }
}

/// 连接经过的网络路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// 局域网、VPN 或公网 IPv4 / IPv6 直连。
    Direct,
    /// 经 STUN + Git 信令打洞的端到端 UDP P2P 直连。
    P2p,
    /// 经零信任密文中继转发。
    Relay,
    /// 经 Git Issue 评论端到端密文通道兜底（零服务器、任意 NAT 可用）。
    Git,
}

impl PathKind {
    /// 界面显示标签。
    pub const fn label(self) -> &'static str {
        match self {
            PathKind::Direct => "直连",
            PathKind::P2p => "P2P 打洞",
            PathKind::Relay => "中继",
            PathKind::Git => "Git 通道",
        }
    }

    fn handshake_timeout(self) -> Duration {
        match self {
            PathKind::Git => GIT_HANDSHAKE_TIMEOUT,
            PathKind::Direct | PathKind::P2p | PathKind::Relay => HANDSHAKE_TIMEOUT,
        }
    }

    fn write_timeout(self) -> Duration {
        match self {
            PathKind::Git => Duration::from_secs(60),
            PathKind::Direct | PathKind::P2p | PathKind::Relay => Duration::from_secs(30),
        }
    }
}

/// 一条已认证的加密连接。
pub struct Link {
    shared: Arc<Shared>,
    /// 放在互斥锁中，使 `Link` 可以在线程间共享。
    inbound: Mutex<Receiver<LinkEvent>>,
    control: Arc<dyn StreamControl>,
    peer: Fingerprint,
    remote: SocketAddr,
    path: PathKind,
    code: u32,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("peer", &self.peer)
            .field("remote", &self.remote)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn tls_error(e: &io::Error) -> LinkError {
    let text = e.to_string();
    if text.contains("ApplicationVerificationFailure") {
        LinkError::FingerprintMismatch
    } else {
        LinkError::Tls(text)
    }
}

fn handshake(
    conn: &mut Connection,
    stream: &mut Box<dyn ByteStream>,
    path: PathKind,
    timeout_override: Option<Duration>,
) -> Result<(), LinkError> {
    let ht = timeout_override.unwrap_or_else(|| path.handshake_timeout());
    stream.set_read_timeout(Some(ht))?;
    stream.set_write_timeout(Some(ht))?;
    while conn.is_handshaking() {
        conn.complete_io(stream).map_err(|e| tls_error(&e))?;
    }
    while conn.wants_write() {
        conn.write_tls(stream)?;
    }
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(path.write_timeout()))?;
    Ok(())
}

fn peer_fingerprint(
    certs: Option<&[rustls::pki_types::CertificateDer<'static>]>,
) -> Result<Fingerprint, LinkError> {
    let cert = certs
        .and_then(|c| c.first())
        .ok_or_else(|| LinkError::Tls("对方没有出示证书".to_owned()))?;
    Fingerprint::of_certificate(cert)
}

/// 生成 8 字节密码学安全随机标识（用于 P2P / Git 会话隔离）。
pub fn random_id() -> [u8; 8] {
    let mut out = [0u8; 8];
    let _ = provider().secure_random.fill(&mut out);
    out
}

/// 轻量级密码学在线探测：通过 1-RTT TLS 1.3 握手验证目标端口确实由持有 `expected` 私钥的
/// RustFlows 设备监听，且**不出示客户端证书**、**不进入验证码交换与会话层**。
///
/// - 代理 TUN / 虚拟网卡（如 Clash / Mihomo / v2rayN）对离线 IP 秒回的假 TCP SYN-ACK 无法完成
///   TLS 握手与指纹签名校验，必定返回 `false`；
/// - 与其他设备共享的虚拟网卡 IP（如 VMware `192.168.84.1`）若连回本机，证书指纹不匹配，
///   同样返回 `false`；
/// - 被控端 `Listener::accept` 因 `client_auth_mandatory = true` 会在握手阶段直接丢弃连接，
///   不会唤醒界面、不会弹出同意框，也不会创建任何会话。
pub fn probe_peer(addr: SocketAddr, expected: Fingerprint, timeout: Duration) -> bool {
    let start = Instant::now();
    let deadline = start + timeout;
    let connect_timeout = (timeout / 2)
        .max(Duration::from_millis(150))
        .min(timeout);
    let Ok(mut tcp) = TcpStream::connect_timeout(&addr, connect_timeout) else {
        return false;
    };
    let _ = tcp.set_nodelay(true);
    let provider = provider();
    let algorithms = provider.signature_verification_algorithms;
    let Ok(builder) = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
    else {
        let _ = tcp.shutdown(Shutdown::Both);
        return false;
    };
    let mut config = builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ServerVerifier {
            expected: Some(expected),
            algorithms,
        }))
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    config.enable_early_data = false;
    let Ok(name) = ServerName::try_from(DEVICE_NAME) else {
        let _ = tcp.shutdown(Shutdown::Both);
        return false;
    };
    let Ok(mut client) = ClientConnection::new(Arc::new(config), name.to_owned()) else {
        let _ = tcp.shutdown(Shutdown::Both);
        return false;
    };
    while client.is_handshaking() {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            let _ = tcp.shutdown(Shutdown::Both);
            return false;
        };
        if rem.is_zero() {
            let _ = tcp.shutdown(Shutdown::Both);
            return false;
        }
        let _ = tcp.set_read_timeout(Some(rem));
        let _ = tcp.set_write_timeout(Some(rem));
        if client.complete_io(&mut tcp).is_err() {
            let _ = tcp.shutdown(Shutdown::Both);
            return false;
        }
    }
    let matched = peer_fingerprint(client.peer_certificates()).is_ok_and(|fp| fp == expected);
    let _ = tcp.shutdown(Shutdown::Both);
    matched
}

/// 连接到被控端（可指定 TCP 建连超时）。
pub fn connect_with_timeout(
    addr: &str,
    timeout: Duration,
    identity: &Identity,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    let mut last = None;
    let mut tcp = None;
    for a in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let tcp = match (tcp, last) {
        (Some(t), _) => t,
        (None, Some(e)) => return Err(e.into()),
        (None, None) => return Err(LinkError::Tls("地址无法解析".to_owned())),
    };
    let hs_timeout = timeout
        .max(Duration::from_millis(1500))
        .min(HANDSHAKE_TIMEOUT);
    client_on_stream_with_timeout(
        tcp,
        identity,
        expected,
        PathKind::Direct,
        waker,
        Some(hs_timeout),
    )
}

/// 连接到被控端。
///
/// 给定 `expected` 时只接受该公钥指纹的设备（已知设备）；为 `None` 时用于首次连接：
/// 接受任何能证明持有私钥的设备，调用方必须让用户核对 [`Link::verification_code`]
/// 与对方屏幕上显示的一致，之后可以记住 [`Link::peer_fingerprint`]。
pub fn connect(
    addr: &str,
    identity: &Identity,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    connect_with_timeout(addr, CONNECT_TIMEOUT, identity, expected, waker)
}

/// 在任意双向字节流上作为控制端建立端到端 TLS 1.3 + 公钥指纹固定连接。
pub fn connect_on_stream(
    stream: Box<dyn ByteStream>,
    identity: &Identity,
    expected: Option<Fingerprint>,
    path: PathKind,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    connect_on_stream_with_timeout(stream, identity, expected, path, waker, None)
}

fn connect_on_stream_with_timeout(
    mut stream: Box<dyn ByteStream>,
    identity: &Identity,
    expected: Option<Fingerprint>,
    path: PathKind,
    waker: Option<Waker>,
    handshake_timeout: Option<Duration>,
) -> Result<Link, LinkError> {
    let provider = provider();
    let algorithms = provider.signature_verification_algorithms;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ServerVerifier {
            expected,
            algorithms,
        }))
        .with_client_auth_cert(vec![identity.cert.clone()], identity.key_der())
        .map_err(|e| LinkError::Tls(e.to_string()))?;
    config.resumption = Resumption::disabled();
    config.enable_early_data = false;
    let name = ServerName::try_from(DEVICE_NAME)
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .to_owned();
    let mut client =
        ClientConnection::new(Arc::new(config), name).map_err(|e| LinkError::Tls(e.to_string()))?;
    client.set_buffer_limit(None);
    let mut conn = Connection::Client(client);
    handshake(&mut conn, &mut stream, path, handshake_timeout)?;
    let peer = peer_fingerprint(conn.peer_certificates())?;
    if expected.is_some_and(|e| e != peer) {
        return Err(LinkError::FingerprintMismatch);
    }
    let code = exchange_code(&mut conn, &mut stream, Role::Initiator, path, handshake_timeout)?;
    Link::start(conn, stream, peer, path, code, waker)
}

pub(crate) fn client_on_stream(
    tcp: TcpStream,
    identity: &Identity,
    expected: Option<Fingerprint>,
    path: PathKind,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    client_on_stream_with_timeout(tcp, identity, expected, path, waker, None)
}

fn client_on_stream_with_timeout(
    tcp: TcpStream,
    identity: &Identity,
    expected: Option<Fingerprint>,
    path: PathKind,
    waker: Option<Waker>,
    handshake_timeout: Option<Duration>,
) -> Result<Link, LinkError> {
    tcp.set_nodelay(true)?;
    connect_on_stream_with_timeout(
        Box::new(tcp),
        identity,
        expected,
        path,
        waker,
        handshake_timeout,
    )
}

/// 生成被控端 TLS 1.3 服务端配置（用于监听器、中继待命或外部字节流接入）。
pub fn server_config(identity: &Identity) -> Result<Arc<ServerConfig>, LinkError> {
    let provider = provider();
    let algorithms = provider.signature_verification_algorithms;
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .with_client_cert_verifier(Arc::new(AnyClient { algorithms }))
        .with_single_cert(vec![identity.cert.clone()], identity.key_der())
        .map_err(|e| LinkError::Tls(e.to_string()))?;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
    Ok(Arc::new(config))
}

/// 在任意双向字节流上作为被控端完成端到端 TLS 1.3 握手。
pub fn accept_on_stream(
    mut stream: Box<dyn ByteStream>,
    config: Arc<ServerConfig>,
    path: PathKind,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    let mut server =
        ServerConnection::new(config).map_err(|e| LinkError::Tls(e.to_string()))?;
    server.set_buffer_limit(None);
    let mut conn = Connection::Server(server);
    handshake(&mut conn, &mut stream, path, None)?;
    let peer = peer_fingerprint(conn.peer_certificates())?;
    let code = exchange_code(&mut conn, &mut stream, Role::Responder, path, None)?;
    Link::start(conn, stream, peer, path, code, waker)
}

pub(crate) fn server_on_stream(
    tcp: TcpStream,
    config: Arc<ServerConfig>,
    path: PathKind,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    tcp.set_nodelay(true)?;
    accept_on_stream(Box::new(tcp), config, path, waker)
}

/// 被控端监听器。
pub struct Listener {
    tcp: TcpListener,
    config: Arc<ServerConfig>,
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener")
            .field("addr", &self.tcp.local_addr().ok())
            .finish_non_exhaustive()
    }
}

impl Listener {
    /// 在 `addr` 上监听。
    pub fn bind(addr: SocketAddr, identity: &Identity) -> Result<Self, LinkError> {
        let config = server_config(identity)?;
        Ok(Self {
            tcp: TcpListener::bind(addr)?,
            config,
        })
    }

    /// 实际监听地址。
    pub fn local_addr(&self) -> Result<SocketAddr, LinkError> {
        Ok(self.tcp.local_addr()?)
    }

    /// 接受一个连接并完成握手。对方指纹见 [`Link::peer_fingerprint`]，是否信任由调用方决定。
    pub fn accept(&self, waker: Option<Waker>) -> Result<Link, LinkError> {
        let (tcp, _) = self.tcp.accept()?;
        server_on_stream(tcp, self.config.clone(), PathKind::Direct, waker)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Initiator,
    Responder,
}

const CODE_LABEL: &[u8] = b"EXPORTER-RustFlows-verification-code";
const NONCE: usize = 32;

fn commit(nonce: &[u8; NONCE]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"rustflows/code-commit/v1");
    h.update(nonce);
    h.finalize().into()
}

/// 握手后交换验证码（数值比对，类似蓝牙的 Numeric Comparison）：
///
/// 1. 被连接方先发送随机数 Nr 的承诺 H(Nr)；
/// 2. 连接方发送随机数 Ni；
/// 3. 被连接方公开 Nr，连接方核对承诺；
/// 4. 验证码 = H(TLS 导出密钥 ‖ Ni ‖ Nr) 取 6 位十进制。
///
/// 导出密钥把验证码绑定到这条 TLS 会话（含双方证书）；承诺让中间人在两条会话里都只有
/// 一次机会碰撞，无法离线反复尝试，因此 6 位数字足以发现中间人（概率 10⁻⁶）。
fn exchange_code(
    conn: &mut Connection,
    stream: &mut Box<dyn ByteStream>,
    role: Role,
    path: PathKind,
    timeout_override: Option<Duration>,
) -> Result<u32, LinkError> {
    stream.set_read_timeout(Some(
        timeout_override.unwrap_or_else(|| path.handshake_timeout()),
    ))?;
    let mut mine = [0u8; NONCE];
    provider()
        .secure_random
        .fill(&mut mine)
        .map_err(|_| LinkError::Tls("无法生成随机数".to_owned()))?;
    let (ni, nr) = match role {
        Role::Responder => {
            send_plain(conn, stream, &commit(&mine))?;
            let ni = recv_plain::<NONCE>(conn, stream)?;
            send_plain(conn, stream, &mine)?;
            (ni, mine)
        }
        Role::Initiator => {
            let promised = recv_plain::<32>(conn, stream)?;
            send_plain(conn, stream, &mine)?;
            let nr = recv_plain::<NONCE>(conn, stream)?;
            if commit(&nr) != promised {
                return Err(LinkError::Tls("验证码交换失败：对方承诺不符".to_owned()));
            }
            (mine, nr)
        }
    };
    stream.set_read_timeout(None)?;
    let exported = conn
        .export_keying_material([0u8; 32], CODE_LABEL, None)
        .map_err(|e| LinkError::Tls(e.to_string()))?;
    let mut h = Sha256::new();
    h.update(b"rustflows/code/v1");
    h.update(exported);
    h.update(ni);
    h.update(nr);
    let digest: [u8; 32] = h.finalize().into();
    let value = u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    Ok((value % 1_000_000) as u32)
}

fn send_plain(
    conn: &mut Connection,
    stream: &mut Box<dyn ByteStream>,
    data: &[u8],
) -> Result<(), LinkError> {
    conn.writer().write_all(data)?;
    while conn.wants_write() {
        conn.write_tls(stream)?;
    }
    Ok(())
}

fn recv_plain<const N: usize>(
    conn: &mut Connection,
    stream: &mut Box<dyn ByteStream>,
) -> Result<[u8; N], LinkError> {
    let mut out = [0u8; N];
    let mut got = 0;
    while got < N {
        match conn.reader().read(&mut out[got..]) {
            Ok(0) => return Err(LinkError::Closed),
            Ok(n) => {
                got += n;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
        if conn.read_tls(stream)? == 0 {
            return Err(LinkError::Closed);
        }
        conn.process_new_packets()
            .map_err(|e| LinkError::Tls(e.to_string()))?;
        while conn.wants_write() {
            conn.write_tls(stream)?;
        }
    }
    Ok(out)
}

/// 增量帧解析：使用读游标避免每解一帧就 `drain` 搬移尾部内存，空时及时回收过大缓冲。
#[derive(Default)]
struct FrameParser {
    buf: Vec<u8>,
    pos: usize,
}

impl FrameParser {
    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    fn next(&mut self) -> Result<Option<(ChannelKind, Vec<u8>)>, String> {
        let avail = &self.buf[self.pos..];
        if avail.len() < HEADER {
            return Ok(None);
        }
        let kind = kind_from(avail[0]).ok_or("未知通道")?;
        let len = u32::from_be_bytes([avail[1], avail[2], avail[3], avail[4]]) as usize;
        if len > kind.max_frame_len() as usize {
            return Err(format!("{kind:?} 帧长度 {len} 超过上限"));
        }
        if avail.len() < HEADER + len {
            return Ok(None);
        }
        let payload = avail[HEADER..HEADER + len].to_vec();
        self.pos += HEADER + len;
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if self.buf.capacity() > REUSABLE_BUF_SHRINK_CAP * 2 {
                self.buf.shrink_to(64 * 1024);
            }
        } else if self.pos >= 64 * 1024 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        Ok(Some((kind, payload)))
    }
}

/// 把收到的 TLS 字节交给 rustls，取出明文。返回（对方是否已正常关闭，是否有待发送的 TLS 数据）。
fn ingest(shared: &Shared, mut input: &[u8], plain: &mut Vec<u8>) -> Result<(bool, bool), String> {
    let mut conn = shared.conn()?;
    let mut scratch = [0u8; 16 * 1024];
    while !input.is_empty() {
        conn.read_tls(&mut input)
            .map_err(|e| format!("TLS 读取失败：{e}"))?;
        conn.process_new_packets()
            .map_err(|e| format!("TLS 错误：{e}"))?;
        loop {
            match conn.reader().read(&mut scratch) {
                Ok(0) => return Ok((true, conn.wants_write())),
                Ok(n) => plain.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(format!("TLS 读取失败：{e}")),
            }
        }
    }
    Ok((false, conn.wants_write()))
}

fn reader_loop(
    shared: Arc<Shared>,
    mut reader: Box<dyn Read + Send>,
    control: Arc<dyn StreamControl>,
    tx: Sender<LinkEvent>,
    waker: Option<Waker>,
) {
    let wake = |w: &Option<Waker>| {
        if let Some(w) = w {
            w();
        }
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut plain = Vec::with_capacity(16 * 1024);
    let mut parser = FrameParser::default();
    // 握手和验证码交换期间可能已有明文缓存在 TLS 状态中，先取出。
    if let Ok(mut conn) = shared.conn() {
        let mut scratch = [0u8; 16 * 1024];
        while let Ok(n @ 1..) = conn.reader().read(&mut scratch) {
            plain.extend_from_slice(&scratch[..n]);
        }
    }
    parser.push(&plain);
    plain.clear();
    let reason = 'outer: loop {
        let mut delivered = false;
        loop {
            match parser.next() {
                Ok(Some((kind, payload))) => {
                    if tx.send(LinkEvent::Frame { kind, payload }).is_err() {
                        break 'outer "连接已丢弃".to_owned();
                    }
                    delivered = true;
                }
                Ok(None) => break,
                Err(e) => break 'outer e,
            }
        }
        if delivered {
            wake(&waker);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break "对方关闭了连接".to_owned(),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if shared.closed.load(Ordering::SeqCst) {
                    break "连接已关闭".to_owned();
                }
                break format!("读取失败：{e}");
            }
        };
        plain.clear();
        let (peer_closed, wants_write) = match ingest(&shared, &buf[..n], &mut plain) {
            Ok(r) => r,
            Err(e) => break e,
        };
        if wants_write {
            // 在发送队列的锁内置位，避免写线程检查后、等待前错过这次唤醒。
            if let Ok(_outbox) = shared.outbox.lock() {
                shared.tls_pending.store(true, Ordering::SeqCst);
            }
            shared.ready.notify_all();
        }
        parser.push(&plain);
        if plain.capacity() > REUSABLE_BUF_SHRINK_CAP {
            plain.clear();
            plain.shrink_to(32 * 1024);
        }
        if peer_closed {
            // 先把已收到的完整帧交出去，再报告关闭。
            while let Ok(Some((kind, payload))) = parser.next() {
                let _ = tx.send(LinkEvent::Frame { kind, payload });
            }
            break "对方关闭了连接".to_owned();
        }
    };
    shared.close();
    control.shutdown();
    let _ = tx.send(LinkEvent::Closed(reason));
    wake(&waker);
}

fn writer_loop(
    shared: Arc<Shared>,
    mut writer: Box<dyn Write + Send>,
    control: Arc<dyn StreamControl>,
) {
    let mut batch: Vec<(ChannelKind, Vec<u8>)> = Vec::with_capacity(16);
    let mut wire: Vec<u8> = Vec::with_capacity(32 * 1024);
    loop {
        batch.clear();
        {
            let Ok(mut outbox) = shared.outbox.lock() else {
                return;
            };
            loop {
                if shared.closed.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(first) = outbox.high.pop_front() {
                    let mut bytes = HEADER + first.1.len();
                    batch.push(first);
                    // 零额外等待：把高优先级队列中已就绪的小帧合并写入同一条 TLS 记录，
                    // 显著减少键鼠突发期间的 TLS 记录头与 TCP 小包系统调用。
                    while bytes < MAX_TLS_COALESCE_BYTES
                        && let Some(next) = outbox.high.front()
                    {
                        if bytes + HEADER + next.1.len() > MAX_TLS_COALESCE_BYTES {
                            break;
                        }
                        if let Some(f) = outbox.high.pop_front() {
                            bytes += HEADER + f.1.len();
                            batch.push(f);
                        }
                    }
                    break;
                }
                if let Some(first) = outbox.bulk.pop_front() {
                    let mut bytes = HEADER + first.1.len();
                    batch.push(first);
                    while bytes < MAX_TLS_COALESCE_BYTES
                        && outbox.high.is_empty()
                        && let Some(next) = outbox.bulk.front()
                    {
                        if bytes + HEADER + next.1.len() > MAX_TLS_COALESCE_BYTES {
                            break;
                        }
                        if let Some(f) = outbox.bulk.pop_front() {
                            bytes += HEADER + f.1.len();
                            batch.push(f);
                        }
                    }
                    break;
                }
                if shared.tls_pending.swap(false, Ordering::SeqCst) {
                    break;
                }
                outbox = match shared.ready.wait(outbox) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        }
        // 在锁内只做加密，网络写出放在锁外，避免大帧发送期间阻塞读线程处理对方的输入。
        wire.clear();
        {
            let Ok(mut conn) = shared.conn() else {
                return;
            };
            for (kind, payload) in batch.drain(..) {
                let mut header = [0u8; HEADER];
                header[0] = kind_code(kind);
                header[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
                if conn.writer().write_all(&header).is_err()
                    || conn.writer().write_all(&payload).is_err()
                {
                    drop(conn);
                    fail_writer(&shared, &*control);
                    return;
                }
            }
            while conn.wants_write() {
                if conn.write_tls(&mut wire).is_err() {
                    drop(conn);
                    fail_writer(&shared, &*control);
                    return;
                }
            }
        }
        if !wire.is_empty() && writer.write_all(&wire).is_err() {
            fail_writer(&shared, &*control);
            return;
        }
        if wire.capacity() > REUSABLE_BUF_SHRINK_CAP {
            wire.clear();
            wire.shrink_to(32 * 1024);
        }
    }
}

/// 写出失败：标记关闭并断开传输，让本端读线程和对方都立即看到连接结束，
/// 不会留下一端以为还连着的半死连接。
fn fail_writer(shared: &Shared, control: &dyn StreamControl) {
    shared.close();
    control.shutdown();
}

impl Link {
    fn start(
        conn: Connection,
        stream: Box<dyn ByteStream>,
        peer: Fingerprint,
        path: PathKind,
        code: u32,
        waker: Option<Waker>,
    ) -> Result<Self, LinkError> {
        let remote = stream.peer_addr();
        let (reader, writer, control) = stream.split()?;
        let shared = Arc::new(Shared {
            conn: Mutex::new(conn),
            outbox: Mutex::new(Outbox::default()),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            tls_pending: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel();
        let s = shared.clone();
        let rc = control.clone();
        thread::Builder::new()
            .name("rf-link-read".to_owned())
            .spawn(move || reader_loop(s, reader, rc, tx, waker))?;
        let s = shared.clone();
        let wc = control.clone();
        thread::Builder::new()
            .name("rf-link-write".to_owned())
            .spawn(move || writer_loop(s, writer, wc))?;
        Ok(Self {
            shared,
            inbound: Mutex::new(rx),
            control,
            peer,
            remote,
            path,
            code,
        })
    }

    /// 连接经过的路径（直连或中继）。
    pub fn path_kind(&self) -> PathKind {
        self.path
    }

    /// 本连接的 6 位验证码，形如 `482 913`。双方显示的验证码相同说明中间没有其他人。
    pub fn verification_code(&self) -> String {
        format!("{:03} {:03}", self.code / 1000, self.code % 1000)
    }

    /// 对方的公钥指纹。
    pub fn peer_fingerprint(&self) -> Fingerprint {
        self.peer
    }

    /// 对方地址。
    pub fn remote_addr(&self) -> SocketAddr {
        self.remote
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// 发送一帧。控制与输入优先；视频等大流量队列满时返回 [`LinkError::Busy`]。
    pub fn send(&self, kind: ChannelKind, payload: Vec<u8>) -> Result<(), LinkError> {
        if payload.len() > kind.max_frame_len() as usize {
            return Err(LinkError::TooLarge {
                kind,
                len: payload.len(),
            });
        }
        if self.is_closed() {
            return Err(LinkError::Closed);
        }
        let mut outbox = self.shared.outbox.lock().map_err(|_| LinkError::Closed)?;
        if is_bulk(kind) {
            if outbox.bulk.len() >= MAX_BULK_FRAMES {
                return Err(LinkError::Busy);
            }
            outbox.bulk.push_back((kind, payload));
        } else {
            if outbox.high.len() >= MAX_HIGH_FRAMES {
                return Err(LinkError::Busy);
            }
            outbox.high.push_back((kind, payload));
        }
        drop(outbox);
        self.shared.ready.notify_all();
        Ok(())
    }

    /// 尚未发出的大流量帧数。发送视频前检查，积压时跳过本帧。
    pub fn bulk_backlog(&self) -> usize {
        self.shared
            .outbox
            .lock()
            .map(|o| o.bulk.len())
            .unwrap_or(usize::MAX)
    }

    /// 取出一个已到达的事件。
    pub fn try_recv(&self) -> Option<LinkEvent> {
        self.inbound.lock().ok()?.try_recv().ok()
    }

    /// 等待事件，最多 `timeout`。
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LinkEvent> {
        self.inbound.lock().ok()?.recv_timeout(timeout).ok()
    }

    /// 关闭连接：非阻塞尝试发送 TLS close_notify，然后断开，绝不在 GUI 主线程阻塞等待 socket 写出或锁。
    pub fn close(&self) {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            // 已由读写线程标记关闭：仍确保底层传输断开。
            self.control.shutdown();
            return;
        }
        let wire = if let Ok(mut conn) = self.shared.conn.try_lock() {
            conn.send_close_notify();
            let mut buf = Vec::new();
            while conn.wants_write() {
                if conn.write_tls(&mut buf).is_err() {
                    break;
                }
            }
            buf
        } else {
            Vec::new()
        };
        self.shared.ready.notify_all();
        if wire.is_empty() {
            self.control.shutdown();
            return;
        }
        let control = self.control.clone();
        if thread::Builder::new()
            .name("rf-link-close".to_owned())
            .spawn(move || {
                control.write_close_bytes(&wire);
                control.shutdown();
            })
            .is_err()
        {
            self.control.shutdown();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn probe_peer_verifies_fingerprint_rejects_fake_tcp_and_does_not_open_session() {
        let server_id = Identity::generate().expect("server identity");
        let other_id = Identity::generate().expect("other identity");
        let client_id = Identity::generate().expect("client identity");
        let client_fp = client_id.fingerprint();
        let listener =
            Listener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), &server_id).expect("bind");
        let addr = listener.local_addr().expect("local addr");

        let accept_thread = thread::spawn(move || {
            // 1. 匹配指纹的探测：被控端因缺少客户端证书必须拒绝，不返回 Link。
            assert!(listener.accept(None).is_err());
            // 2. 错误指纹的探测：同样必须拒绝。
            assert!(listener.accept(None).is_err());
            // 3. 随后的真实连接仍能正常建立。
            let link = listener.accept(None).expect("real connect after probe");
            assert_eq!(link.peer_fingerprint(), client_fp);
        });

        assert!(probe_peer(
            addr,
            server_id.fingerprint(),
            Duration::from_secs(2)
        ));
        assert!(!probe_peer(
            addr,
            other_id.fingerprint(),
            Duration::from_secs(2)
        ));

        let real = connect(
            &addr.to_string(),
            &client_id,
            Some(server_id.fingerprint()),
            None,
        )
        .expect("real client connect");
        assert_eq!(real.peer_fingerprint(), server_id.fingerprint());
        drop(real);
        accept_thread.join().expect("accept thread");

        // 4. 模拟代理 TUN 的假 TCP SYN-ACK（只 accept 不说 TLS）：必须在超时内返回 false。
        let fake_tun = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("fake bind");
        let fake_addr = fake_tun.local_addr().expect("fake addr");
        let fake_thread = thread::spawn(move || {
            let _hold = fake_tun.accept();
            thread::sleep(Duration::from_millis(500));
        });
        assert!(!probe_peer(
            fake_addr,
            server_id.fingerprint(),
            Duration::from_millis(250)
        ));
        let _ = fake_thread.join();

        // 5. 未监听端口：返回 false。
        let closed = {
            let l = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("closed");
            l.local_addr().expect("closed addr")
        };
        assert!(!probe_peer(
            closed,
            server_id.fingerprint(),
            Duration::from_millis(300)
        ));
    }
}
