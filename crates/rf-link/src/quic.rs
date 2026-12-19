//! 无 Tokio 的 QUIC 传输层（基于 `quinn-proto` + `std::net::UdpSocket` + 后台驱动线程）。
//!
//! - 复用 TLS 1.3 + SPKI SHA-256 双向证书指纹校验（禁用 0-RTT 与会话恢复）；
//! - ALPN 固定为 `rustflows-quic-1`；
//! - 单条双向流（由客户端发起）承载 `[u32 be len][payload]` 分帧消息（上限 16 MiB，`len == 0` 用作保活/建流占位）；
//! - 支持客户端主动连接迁移（[`QuicConnection::migrate`]），切换本地 UDP 套接字后无需重新握手。

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use quinn_proto::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn_proto::{
    Connection, ConnectionError, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig,
    Event, IdleTimeout, ReadError, StreamEvent, StreamId, Transmit, TransportConfig, VarInt,
    WriteError,
};
use rf_proto::ChannelKind;
use rustls::client::Resumption;
use rustls::pki_types::CertificateDer;
use rustls::server::NoServerSessionStorage;
use rustls::{ClientConfig as TlsClientConfig, ServerConfig as TlsServerConfig};

use crate::LinkError;
use crate::identity::{DEVICE_NAME, Fingerprint, Identity};
use crate::verify::{AnyClient, ServerVerifier, provider};

/// QUIC 传输 ALPN 标识。
pub const QUIC_ALPN: &[u8] = b"rustflows-quic-1";
/// 单帧最大载荷长度（16 MiB）。
pub const MAX_QUIC_FRAME_LEN: usize = 16 * 1024 * 1024;

const UDP_BUF_LEN: usize = 65_535;
const MIN_POLL_WAIT: Duration = Duration::from_millis(1);
const MAX_POLL_WAIT: Duration = Duration::from_millis(5);
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DRAIN_PER_TICK: usize = 64;
const READ_CHUNK_LEN: usize = 64 * 1024;

enum ConnCmd {
    Send(Vec<u8>),
    Migrate {
        socket: UdpSocket,
        reply: Sender<Result<SocketAddr, LinkError>>,
    },
    Close,
}

fn build_transport_config() -> Arc<TransportConfig> {
    let mut cfg = TransportConfig::default();
    cfg.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL));
    if let Ok(idle) = IdleTimeout::try_from(IDLE_TIMEOUT) {
        cfg.max_idle_timeout(Some(idle));
    }
    Arc::new(cfg)
}

fn build_client_config(
    identity: &Identity,
    expected: Option<Fingerprint>,
) -> Result<quinn_proto::ClientConfig, LinkError> {
    let prov = provider();
    let algorithms = prov.signature_verification_algorithms;
    let mut tls = TlsClientConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(ServerVerifier {
            expected,
            algorithms,
        }))
        .with_client_auth_cert(vec![identity.cert.clone()], identity.key_der())
        .map_err(|e| LinkError::Tls(e.to_string()))?;
    tls.resumption = Resumption::disabled();
    tls.enable_early_data = false;
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    let crypto = QuicClientConfig::try_from(tls).map_err(|e| LinkError::Tls(e.to_string()))?;
    let mut cfg = quinn_proto::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(build_transport_config());
    Ok(cfg)
}

fn build_server_config(identity: &Identity) -> Result<quinn_proto::ServerConfig, LinkError> {
    let prov = provider();
    let algorithms = prov.signature_verification_algorithms;
    let mut tls = TlsServerConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .with_client_cert_verifier(Arc::new(AnyClient { algorithms }))
        .with_single_cert(vec![identity.cert.clone()], identity.key_der())
        .map_err(|e| LinkError::Tls(e.to_string()))?;
    tls.session_storage = Arc::new(NoServerSessionStorage {});
    tls.send_tls13_tickets = 0;
    tls.max_early_data_size = 0;
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    let crypto = QuicServerConfig::try_from(tls).map_err(|e| LinkError::Tls(e.to_string()))?;
    let mut cfg = quinn_proto::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.migration(true);
    cfg.transport_config(build_transport_config());
    Ok(cfg)
}

fn extract_peer_fingerprint(conn: &Connection) -> Result<Fingerprint, LinkError> {
    let peer = conn
        .crypto_session()
        .peer_identity()
        .ok_or_else(|| LinkError::Tls("对方没有出示证书".to_owned()))?;
    let certs = peer
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| LinkError::Tls("无法解析对方证书链".to_owned()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| LinkError::Tls("对方证书链为空".to_owned()))?;
    Fingerprint::of_certificate(leaf)
}

fn map_conn_error(err: &ConnectionError) -> LinkError {
    let text = err.to_string();
    if text.contains("ApplicationVerificationFailure") {
        return LinkError::FingerprintMismatch;
    }
    if let ConnectionError::TransportError(te) = err
        && te.reason.contains("ApplicationVerificationFailure")
    {
        return LinkError::FingerprintMismatch;
    }
    if let ConnectionError::ConnectionClosed(cc) = err {
        let reason = String::from_utf8_lossy(&cc.reason);
        if reason.contains("ApplicationVerificationFailure") {
            return LinkError::FingerprintMismatch;
        }
    }
    match err {
        ConnectionError::LocallyClosed => LinkError::Closed,
        _ => LinkError::Tls(format!("QUIC 连接错误：{text}")),
    }
}

fn send_transmit(socket: &UdpSocket, transmit: &Transmit, buf: &[u8]) {
    let payload = &buf[..transmit.size];
    match transmit.segment_size {
        Some(seg) if seg > 0 => {
            for chunk in payload.chunks(seg) {
                let _ = socket.send_to(chunk, transmit.destination);
            }
        }
        _ => {
            let _ = socket.send_to(payload, transmit.destination);
        }
    }
}

fn flush_transmits(socket: &UdpSocket, conn: &mut Connection, now: Instant, tx_buf: &mut Vec<u8>) {
    loop {
        tx_buf.clear();
        let Some(transmit) = conn.poll_transmit(now, 1, tx_buf) else {
            break;
        };
        send_transmit(socket, &transmit, tx_buf);
    }
}

fn clamp_wait(next_timeout: Option<Instant>, now: Instant) -> Duration {
    match next_timeout {
        Some(deadline) => deadline
            .saturating_duration_since(now)
            .clamp(MIN_POLL_WAIT, MAX_POLL_WAIT),
        None => MAX_POLL_WAIT,
    }
}

fn set_shared_addr(slot: &Arc<Mutex<SocketAddr>>, addr: SocketAddr) {
    if let Ok(mut guard) = slot.lock() {
        *guard = addr;
    }
}

fn get_shared_addr(slot: &Arc<Mutex<SocketAddr>>) -> SocketAddr {
    slot.lock()
        .map(|g| *g)
        .unwrap_or_else(|_| SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
}

struct StreamFraming {
    stream_id: Option<StreamId>,
    send_buf: Vec<u8>,
    send_pos: usize,
    recv_buf: Vec<u8>,
}

impl StreamFraming {
    fn new() -> Self {
        Self {
            stream_id: None,
            send_buf: Vec::new(),
            send_pos: 0,
            recv_buf: Vec::new(),
        }
    }

    fn enqueue_frame(&mut self, payload: &[u8]) {
        if payload.is_empty() {
            return;
        }
        let len = payload.len() as u32;
        self.send_buf.extend_from_slice(&len.to_be_bytes());
        self.send_buf.extend_from_slice(payload);
    }

    fn enqueue_open_marker(&mut self) {
        // 0 长度帧仅用于促使 QUIC 立即发送 STREAM 帧打开双向流，避免服务端先发时阻塞。
        self.send_buf.extend_from_slice(&0u32.to_be_bytes());
    }

    fn flush_send(&mut self, conn: &mut Connection) -> Result<(), LinkError> {
        let Some(id) = self.stream_id else {
            return Ok(());
        };
        while self.send_pos < self.send_buf.len() {
            match conn.send_stream(id).write(&self.send_buf[self.send_pos..]) {
                Ok(0) | Err(WriteError::Blocked) => break,
                Ok(n) => self.send_pos += n,
                Err(WriteError::Stopped(_)) | Err(WriteError::ClosedStream) => {
                    return Err(LinkError::Closed);
                }
            }
        }
        if self.send_pos == self.send_buf.len() {
            self.send_buf.clear();
            self.send_pos = 0;
        } else if self.send_pos >= 64 * 1024 {
            self.send_buf.drain(..self.send_pos);
            self.send_pos = 0;
        }
        Ok(())
    }

    /// 读取并解码所有完整帧。返回 `Ok(true)` 表示对端已正常关闭该流（EOF）。
    fn drain_recv(
        &mut self,
        conn: &mut Connection,
        out_frames: &mut Vec<Vec<u8>>,
    ) -> Result<bool, LinkError> {
        let Some(id) = self.stream_id else {
            return Ok(false);
        };
        let mut finished = false;
        if let Ok(mut chunks) = conn.recv_stream(id).read(true) {
            loop {
                match chunks.next(READ_CHUNK_LEN) {
                    Ok(Some(chunk)) => self.recv_buf.extend_from_slice(&chunk.bytes),
                    Ok(None) => {
                        finished = true;
                        break;
                    }
                    Err(ReadError::Blocked) => break,
                    Err(ReadError::Reset(_)) => {
                        let _ = chunks.finalize();
                        return Err(LinkError::Closed);
                    }
                }
            }
            let _ = chunks.finalize();
        }

        let mut consumed = 0usize;
        while self.recv_buf.len() - consumed >= 4 {
            let hdr = [
                self.recv_buf[consumed],
                self.recv_buf[consumed + 1],
                self.recv_buf[consumed + 2],
                self.recv_buf[consumed + 3],
            ];
            let len = u32::from_be_bytes(hdr) as usize;
            if len > MAX_QUIC_FRAME_LEN {
                return Err(LinkError::TooLarge {
                    kind: ChannelKind::Control,
                    len,
                });
            }
            if self.recv_buf.len() - consumed - 4 < len {
                break;
            }
            let start = consumed + 4;
            let end = start + len;
            if len > 0 {
                out_frames.push(self.recv_buf[start..end].to_vec());
            }
            consumed = end;
        }
        if consumed > 0 {
            self.recv_buf.drain(..consumed);
        }
        Ok(finished)
    }
}

/// 一条已完成双向证书指纹校验的 QUIC 连接。
pub struct QuicConnection {
    cmd_tx: Sender<ConnCmd>,
    msg_rx: Mutex<Receiver<Result<Vec<u8>, LinkError>>>,
    peer: Fingerprint,
    local_addr: Arc<Mutex<SocketAddr>>,
    remote_addr: Arc<Mutex<SocketAddr>>,
    is_client: bool,
    closed: AtomicBool,
}

impl fmt::Debug for QuicConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicConnection")
            .field("peer", &self.peer)
            .field("local_addr", &self.local_addr())
            .field("remote_addr", &self.remote_addr())
            .field("is_client", &self.is_client)
            .finish_non_exhaustive()
    }
}

impl Drop for QuicConnection {
    fn drop(&mut self) {
        self.close();
    }
}

impl QuicConnection {
    /// 对端公钥指纹。
    pub fn peer_fingerprint(&self) -> Fingerprint {
        self.peer
    }

    /// 本地 UDP 地址（客户端迁移后会更新）。
    pub fn local_addr(&self) -> SocketAddr {
        get_shared_addr(&self.local_addr)
    }

    /// 对端 UDP 地址（服务端在对端迁移后会更新）。
    pub fn remote_addr(&self) -> SocketAddr {
        get_shared_addr(&self.remote_addr)
    }

    /// 发送一帧载荷（上限 [`MAX_QUIC_FRAME_LEN`]）。空载荷直接返回 `Ok(())`。
    pub fn send(&self, payload: &[u8]) -> Result<(), LinkError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(LinkError::Closed);
        }
        if payload.len() > MAX_QUIC_FRAME_LEN {
            return Err(LinkError::TooLarge {
                kind: ChannelKind::Control,
                len: payload.len(),
            });
        }
        if payload.is_empty() {
            return Ok(());
        }
        self.cmd_tx
            .send(ConnCmd::Send(payload.to_vec()))
            .map_err(|_| LinkError::Closed)
    }

    /// 阻塞接收下一帧载荷。
    pub fn recv(&self) -> Result<Vec<u8>, LinkError> {
        let guard = self
            .msg_rx
            .lock()
            .map_err(|_| LinkError::Tls("内部锁失效".to_owned()))?;
        match guard.recv() {
            Ok(item) => item,
            Err(_) => Err(LinkError::Closed),
        }
    }

    /// 带超时接收下一帧载荷。
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, LinkError> {
        let guard = self
            .msg_rx
            .lock()
            .map_err(|_| LinkError::Tls("内部锁失效".to_owned()))?;
        match guard.recv_timeout(timeout) {
            Ok(item) => item,
            Err(RecvTimeoutError::Timeout) => Err(LinkError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "QUIC 接收超时",
            ))),
            Err(RecvTimeoutError::Disconnected) => Err(LinkError::Closed),
        }
    }

    /// 客户端主动迁移到新的本地 UDP 地址，保持同一 QUIC 会话无需重新握手。
    pub fn migrate(&self, new_local_addr: SocketAddr) -> Result<SocketAddr, LinkError> {
        if !self.is_client {
            return Err(LinkError::Tls("仅客户端支持 QUIC 连接迁移".to_owned()));
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(LinkError::Closed);
        }
        // 在驱动线程仍持有旧套接字期间绑定新套接字，避免 OS 复用同一临时端口。
        let new_socket = UdpSocket::bind(new_local_addr)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.cmd_tx
            .send(ConnCmd::Migrate {
                socket: new_socket,
                reply: reply_tx,
            })
            .map_err(|_| LinkError::Closed)?;
        match reply_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(res) => res,
            Err(RecvTimeoutError::Timeout) => Err(LinkError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "QUIC 连接迁移超时",
            ))),
            Err(RecvTimeoutError::Disconnected) => Err(LinkError::Closed),
        }
    }

    /// 主动关闭连接。
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.cmd_tx.send(ConnCmd::Close);
        }
    }
}

/// QUIC 服务端监听器。
pub struct QuicListener {
    local_addr: SocketAddr,
    accept_rx: Mutex<Receiver<QuicConnection>>,
    shutdown: Arc<AtomicBool>,
}

impl fmt::Debug for QuicListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicListener")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl Drop for QuicListener {
    fn drop(&mut self) {
        self.close();
    }
}

impl QuicListener {
    /// 在指定 UDP 地址上绑定并启动 QUIC 监听驱动线程。
    pub fn bind(addr: SocketAddr, identity: &Identity) -> Result<Self, LinkError> {
        let server_cfg = build_server_config(identity)?;
        let socket = UdpSocket::bind(addr)?;
        let local_addr = socket.local_addr()?;
        let endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(server_cfg)),
            false,
            None,
        );
        let (accept_tx, accept_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_flag = Arc::clone(&shutdown);
        let local_shared = Arc::new(Mutex::new(local_addr));

        thread::Builder::new()
            .name("rf-quic-listener".to_owned())
            .spawn(move || {
                run_server_driver(endpoint, socket, local_shared, accept_tx, shutdown_flag);
            })?;

        Ok(Self {
            local_addr,
            accept_rx: Mutex::new(accept_rx),
            shutdown,
        })
    }

    /// 实际绑定的本地监听地址。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 阻塞等待一条已完成握手的入站 QUIC 连接。
    pub fn accept(&self) -> Result<QuicConnection, LinkError> {
        let guard = self
            .accept_rx
            .lock()
            .map_err(|_| LinkError::Tls("内部锁失效".to_owned()))?;
        guard.recv().map_err(|_| LinkError::Closed)
    }

    /// 带超时等待一条已完成握手的入站 QUIC 连接。
    pub fn accept_timeout(&self, timeout: Duration) -> Result<QuicConnection, LinkError> {
        let guard = self
            .accept_rx
            .lock()
            .map_err(|_| LinkError::Tls("内部锁失效".to_owned()))?;
        match guard.recv_timeout(timeout) {
            Ok(conn) => Ok(conn),
            Err(RecvTimeoutError::Timeout) => Err(LinkError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "QUIC 等待连接超时",
            ))),
            Err(RecvTimeoutError::Disconnected) => Err(LinkError::Closed),
        }
    }

    /// 停止接受新连接；已接受的连接会继续由驱动线程服务直到全部关闭。
    pub fn close(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

struct ServerSlot {
    conn: Connection,
    connected: bool,
    closing: bool,
    framing: StreamFraming,
    cmd_rx: Option<Receiver<ConnCmd>>,
    msg_tx: Option<Sender<Result<Vec<u8>, LinkError>>>,
    remote_addr: Arc<Mutex<SocketAddr>>,
    pending_frames: Vec<Vec<u8>>,
}

fn run_server_driver(
    mut endpoint: Endpoint,
    socket: UdpSocket,
    local_addr: Arc<Mutex<SocketAddr>>,
    accept_tx: Sender<QuicConnection>,
    shutdown: Arc<AtomicBool>,
) {
    let mut conns: HashMap<ConnectionHandle, ServerSlot> = HashMap::new();
    let mut rx_buf = vec![0u8; UDP_BUF_LEN];
    let mut tx_buf = Vec::with_capacity(2048);
    let mut resp_buf = Vec::with_capacity(2048);
    let mut to_remove = Vec::new();
    let mut decoded = Vec::new();

    loop {
        let now = Instant::now();
        let is_shutdown = shutdown.load(Ordering::SeqCst);
        if is_shutdown && conns.is_empty() {
            break;
        }

        let mut earliest_timeout: Option<Instant> = None;
        to_remove.clear();

        for (&ch, slot) in &mut conns {
            // 1. 处理上层命令
            if let Some(cmd_rx) = &slot.cmd_rx {
                loop {
                    match cmd_rx.try_recv() {
                        Ok(ConnCmd::Send(data)) => slot.framing.enqueue_frame(&data),
                        Ok(ConnCmd::Migrate { reply, .. }) => {
                            let _ = reply.send(Err(LinkError::Tls(
                                "仅客户端支持 QUIC 连接迁移".to_owned(),
                            )));
                        }
                        Ok(ConnCmd::Close) | Err(TryRecvError::Disconnected) => {
                            if !slot.closing {
                                slot.closing = true;
                                slot.conn
                                    .close(now, VarInt::from_u32(0), (&b"closed"[..]).into());
                            }
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                    }
                }
            }

            // 2. 处理超时
            if let Some(deadline) = slot.conn.poll_timeout()
                && now >= deadline
            {
                slot.conn.handle_timeout(now);
            }

            // 3. 处理端点事件
            let mut drained = false;
            while let Some(ev) = slot.conn.poll_endpoint_events() {
                if ev.is_drained() {
                    drained = true;
                }
                if let Some(cev) = endpoint.handle_event(ch, ev) {
                    slot.conn.handle_event(cev);
                }
            }

            // 4. 尝试刷新发送缓冲
            if !slot.closing
                && let Err(e) = slot.framing.flush_send(&mut slot.conn)
            {
                slot.closing = true;
                if let Some(tx) = &slot.msg_tx {
                    let _ = tx.send(Err(e));
                }
            }

            // 5. 处理连接事件
            let mut lost = false;
            while let Some(event) = slot.conn.poll() {
                match event {
                    Event::HandshakeDataReady | Event::DatagramReceived | Event::DatagramsUnblocked => {}
                    Event::Connected => {
                        if !slot.connected {
                            slot.connected = true;
                            if slot.framing.stream_id.is_none() {
                                slot.framing.stream_id = slot.conn.streams().accept(Dir::Bi);
                            }
                            match extract_peer_fingerprint(&slot.conn) {
                                Ok(peer) => {
                                    let (cmd_tx, cmd_rx) = mpsc::channel();
                                    let (msg_tx, msg_rx) = mpsc::channel();
                                    for frame in slot.pending_frames.drain(..) {
                                        let _ = msg_tx.send(Ok(frame));
                                    }
                                    let handle = QuicConnection {
                                        cmd_tx,
                                        msg_rx: Mutex::new(msg_rx),
                                        peer,
                                        local_addr: Arc::clone(&local_addr),
                                        remote_addr: Arc::clone(&slot.remote_addr),
                                        is_client: false,
                                        closed: AtomicBool::new(false),
                                    };
                                    if accept_tx.send(handle).is_ok() {
                                        slot.cmd_rx = Some(cmd_rx);
                                        slot.msg_tx = Some(msg_tx);
                                    } else {
                                        slot.closing = true;
                                        slot.conn.close(
                                            now,
                                            VarInt::from_u32(0),
                                            (&b"listener closed"[..]).into(),
                                        );
                                    }
                                }
                                Err(_) => {
                                    slot.closing = true;
                                    slot.conn.close(
                                        now,
                                        VarInt::from_u32(1),
                                        (&b"missing peer cert"[..]).into(),
                                    );
                                }
                            }
                        }
                    }
                    Event::Stream(StreamEvent::Opened { dir: Dir::Bi }) => {
                        if slot.framing.stream_id.is_none() {
                            slot.framing.stream_id = slot.conn.streams().accept(Dir::Bi);
                        }
                        if !slot.closing {
                            let _ = slot.framing.flush_send(&mut slot.conn);
                        }
                    }
                    Event::Stream(StreamEvent::Writable { .. }) => {
                        if !slot.closing
                            && let Err(e) = slot.framing.flush_send(&mut slot.conn)
                        {
                            slot.closing = true;
                            if let Some(tx) = &slot.msg_tx {
                                let _ = tx.send(Err(e));
                            }
                        }
                    }
                    Event::Stream(StreamEvent::Readable { .. }) => {}
                    Event::Stream(_) => {}
                    Event::ConnectionLost { reason } => {
                        lost = true;
                        if let Some(tx) = slot.msg_tx.take() {
                            let _ = tx.send(Err(map_conn_error(&reason)));
                        }
                    }
                }
            }

            // 6. 读取已到达的流数据（即使 Readable 与 Opened 同批到达）
            if !lost && !slot.closing {
                decoded.clear();
                match slot.framing.drain_recv(&mut slot.conn, &mut decoded) {
                    Ok(finished) => {
                        for frame in decoded.drain(..) {
                            if let Some(tx) = &slot.msg_tx {
                                let _ = tx.send(Ok(frame));
                            } else {
                                slot.pending_frames.push(frame);
                            }
                        }
                        if finished {
                            slot.closing = true;
                            if let Some(tx) = slot.msg_tx.take() {
                                let _ = tx.send(Err(LinkError::Closed));
                            }
                            slot.conn
                                .close(now, VarInt::from_u32(0), (&b"eof"[..]).into());
                        }
                    }
                    Err(e) => {
                        slot.closing = true;
                        if let Some(tx) = slot.msg_tx.take() {
                            let _ = tx.send(Err(e));
                        }
                        slot.conn
                            .close(now, VarInt::from_u32(2), (&b"frame error"[..]).into());
                    }
                }
            }

            // 7. 同步对端地址（客户端迁移后会变化）
            set_shared_addr(&slot.remote_addr, slot.conn.remote_address());

            // 8. 发送出站 UDP 包
            flush_transmits(&socket, &mut slot.conn, now, &mut tx_buf);

            while let Some(ev) = slot.conn.poll_endpoint_events() {
                if ev.is_drained() {
                    drained = true;
                }
                if let Some(cev) = endpoint.handle_event(ch, ev) {
                    slot.conn.handle_event(cev);
                }
            }

            if drained || lost || (slot.closing && slot.conn.poll_timeout().is_none()) {
                if !drained {
                    endpoint.handle_event(ch, quinn_proto::EndpointEvent::drained());
                }
                to_remove.push(ch);
            } else if slot.closing && slot.msg_tx.is_none() {
                // 主动关闭后已发出 CONNECTION_CLOSE，无需长期滞留影响退出。
                if is_shutdown {
                    to_remove.push(ch);
                }
            }

            if let Some(t) = slot.conn.poll_timeout() {
                earliest_timeout = Some(match earliest_timeout {
                    Some(cur) => cur.min(t),
                    None => t,
                });
            }
        }

        for ch in &to_remove {
            conns.remove(ch);
        }

        if shutdown.load(Ordering::SeqCst) && conns.is_empty() {
            break;
        }

        let wait = clamp_wait(earliest_timeout, Instant::now());
        let _ = socket.set_nonblocking(false);
        let _ = socket.set_read_timeout(Some(wait));
        match socket.recv_from(&mut rx_buf) {
            Ok((n, remote)) => {
                handle_server_datagram(
                    &mut endpoint,
                    &socket,
                    &mut conns,
                    remote,
                    &rx_buf[..n],
                    &mut resp_buf,
                    shutdown.load(Ordering::SeqCst),
                );
                let _ = socket.set_nonblocking(true);
                for _ in 0..MAX_DRAIN_PER_TICK {
                    match socket.recv_from(&mut rx_buf) {
                        Ok((n, remote)) => {
                            handle_server_datagram(
                                &mut endpoint,
                                &socket,
                                &mut conns,
                                remote,
                                &rx_buf[..n],
                                &mut resp_buf,
                                shutdown.load(Ordering::SeqCst),
                            );
                        }
                        Err(_) => break,
                    }
                }
                let _ = socket.set_nonblocking(false);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(_) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    }
}

fn handle_server_datagram(
    endpoint: &mut Endpoint,
    socket: &UdpSocket,
    conns: &mut HashMap<ConnectionHandle, ServerSlot>,
    remote: SocketAddr,
    data: &[u8],
    resp_buf: &mut Vec<u8>,
    reject_new: bool,
) {
    let now = Instant::now();
    resp_buf.clear();
    let Some(event) = endpoint.handle(now, remote, None, None, data.into(), resp_buf) else {
        return;
    };
    match event {
        DatagramEvent::NewConnection(incoming) => {
            if reject_new {
                resp_buf.clear();
                let transmit = endpoint.refuse(incoming, resp_buf);
                send_transmit(socket, &transmit, resp_buf);
                return;
            }
            resp_buf.clear();
            match endpoint.accept(incoming, now, resp_buf, None) {
                Ok((ch, conn)) => {
                    let remote_addr = Arc::new(Mutex::new(conn.remote_address()));
                    conns.insert(
                        ch,
                        ServerSlot {
                            conn,
                            connected: false,
                            closing: false,
                            framing: StreamFraming::new(),
                            cmd_rx: None,
                            msg_tx: None,
                            remote_addr,
                            pending_frames: Vec::new(),
                        },
                    );
                }
                Err(err) => {
                    if let Some(transmit) = err.response {
                        send_transmit(socket, &transmit, resp_buf);
                    }
                }
            }
        }
        DatagramEvent::ConnectionEvent(ch, ev) => {
            if let Some(slot) = conns.get_mut(&ch) {
                slot.conn.handle_event(ev);
            }
        }
        DatagramEvent::Response(transmit) => {
            send_transmit(socket, &transmit, resp_buf);
        }
    }
}

fn client_bind_addr(remote: SocketAddr) -> SocketAddr {
    match remote {
        SocketAddr::V4(v4) if v4.ip().is_loopback() => (Ipv4Addr::LOCALHOST, 0).into(),
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(v6) if v6.ip().is_loopback() => (Ipv6Addr::LOCALHOST, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

/// 作为客户端发起 QUIC 连接并等待 TLS 1.3 + 公钥指纹固定握手完成。
pub fn quic_connect(
    addr: SocketAddr,
    identity: &Identity,
    expected: Option<Fingerprint>,
    timeout: Duration,
) -> Result<QuicConnection, LinkError> {
    let client_cfg = build_client_config(identity, expected)?;
    let socket = UdpSocket::bind(client_bind_addr(addr))?;
    let local_addr = socket.local_addr()?;
    let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, false, None);
    let now = Instant::now();
    let (ch, conn) = endpoint
        .connect(now, client_cfg, addr, DEVICE_NAME)
        .map_err(|e| LinkError::Tls(format!("无法发起 QUIC 连接：{e}")))?;

    let local_shared = Arc::new(Mutex::new(local_addr));
    let remote_shared = Arc::new(Mutex::new(addr));
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();

    let driver_local = Arc::clone(&local_shared);
    let driver_remote = Arc::clone(&remote_shared);
    thread::Builder::new()
        .name("rf-quic-client".to_owned())
        .spawn(move || {
            run_client_driver(
                endpoint,
                socket,
                ch,
                conn,
                expected,
                driver_local,
                driver_remote,
                cmd_rx,
                msg_tx,
                ready_tx,
            );
        })?;

    let peer = match ready_rx.recv_timeout(timeout) {
        Ok(Ok(fp)) => fp,
        Ok(Err(e)) => return Err(e),
        Err(RecvTimeoutError::Timeout) => {
            let _ = cmd_tx.send(ConnCmd::Close);
            return Err(LinkError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "QUIC 握手超时",
            )));
        }
        Err(RecvTimeoutError::Disconnected) => return Err(LinkError::Closed),
    };

    Ok(QuicConnection {
        cmd_tx,
        msg_rx: Mutex::new(msg_rx),
        peer,
        local_addr: local_shared,
        remote_addr: remote_shared,
        is_client: true,
        closed: AtomicBool::new(false),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_client_driver(
    mut endpoint: Endpoint,
    mut socket: UdpSocket,
    ch: ConnectionHandle,
    mut conn: Connection,
    expected: Option<Fingerprint>,
    local_addr: Arc<Mutex<SocketAddr>>,
    remote_addr: Arc<Mutex<SocketAddr>>,
    cmd_rx: Receiver<ConnCmd>,
    msg_tx: Sender<Result<Vec<u8>, LinkError>>,
    ready_tx: Sender<Result<Fingerprint, LinkError>>,
) {
    let mut ready_tx = Some(ready_tx);
    let mut framing = StreamFraming::new();
    let mut rx_buf = vec![0u8; UDP_BUF_LEN];
    let mut tx_buf = Vec::with_capacity(2048);
    let mut resp_buf = Vec::with_capacity(2048);
    let mut decoded = Vec::new();
    let mut connected = false;
    let mut closing = false;

    loop {
        let now = Instant::now();

        // 1. 处理上层命令
        loop {
            match cmd_rx.try_recv() {
                Ok(ConnCmd::Send(data)) => framing.enqueue_frame(&data),
                Ok(ConnCmd::Migrate {
                    socket: new_sock,
                    reply,
                }) => match new_sock.local_addr() {
                    Ok(bound) => {
                        socket = new_sock;
                        set_shared_addr(&local_addr, bound);
                        conn.local_address_changed();
                        flush_transmits(&socket, &mut conn, now, &mut tx_buf);
                        let _ = reply.send(Ok(bound));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e.into()));
                    }
                },
                Ok(ConnCmd::Close) | Err(TryRecvError::Disconnected) => {
                    if !closing {
                        closing = true;
                        conn.close(now, VarInt::from_u32(0), (&b"closed"[..]).into());
                    }
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }

        // 2. 处理超时
        if let Some(deadline) = conn.poll_timeout()
            && now >= deadline
        {
            conn.handle_timeout(now);
        }

        // 3. 转发端点事件
        while let Some(ev) = conn.poll_endpoint_events() {
            if let Some(cev) = endpoint.handle_event(ch, ev) {
                conn.handle_event(cev);
            }
        }

        // 4. 刷新发送缓冲
        if connected
            && !closing
            && let Err(e) = framing.flush_send(&mut conn)
        {
            closing = true;
            let _ = msg_tx.send(Err(e));
        }

        // 5. 处理连接事件
        let mut lost = false;
        while let Some(event) = conn.poll() {
            match event {
                Event::HandshakeDataReady | Event::DatagramReceived | Event::DatagramsUnblocked => {}
                Event::Connected => {
                    if !connected {
                        connected = true;
                        match extract_peer_fingerprint(&conn) {
                            Ok(peer) if expected.is_none_or(|e| e == peer) => {
                                framing.stream_id = conn.streams().open(Dir::Bi);
                                if framing.stream_id.is_some() {
                                    framing.enqueue_open_marker();
                                    let _ = framing.flush_send(&mut conn);
                                }
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(peer));
                                }
                            }
                            Ok(_) => {
                                closing = true;
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(LinkError::FingerprintMismatch));
                                }
                                conn.close(now, VarInt::from_u32(1), (&b"fp mismatch"[..]).into());
                            }
                            Err(e) => {
                                closing = true;
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(e));
                                }
                                conn.close(now, VarInt::from_u32(1), (&b"missing cert"[..]).into());
                            }
                        }
                    }
                }
                Event::Stream(StreamEvent::Writable { .. }) => {
                    if connected
                        && !closing
                        && let Err(e) = framing.flush_send(&mut conn)
                    {
                        closing = true;
                        let _ = msg_tx.send(Err(e));
                    }
                }
                Event::Stream(_) => {}
                Event::ConnectionLost { reason } => {
                    lost = true;
                    let mapped = map_conn_error(&reason);
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(mapped));
                    } else {
                        let _ = msg_tx.send(Err(mapped));
                    }
                }
            }
        }

        // 6. 读取入站帧
        if connected && !lost && !closing {
            decoded.clear();
            match framing.drain_recv(&mut conn, &mut decoded) {
                Ok(finished) => {
                    for frame in decoded.drain(..) {
                        let _ = msg_tx.send(Ok(frame));
                    }
                    if finished {
                        closing = true;
                        let _ = msg_tx.send(Err(LinkError::Closed));
                        conn.close(now, VarInt::from_u32(0), (&b"eof"[..]).into());
                    }
                }
                Err(e) => {
                    closing = true;
                    let _ = msg_tx.send(Err(e));
                    conn.close(now, VarInt::from_u32(2), (&b"frame error"[..]).into());
                }
            }
        }

        set_shared_addr(&remote_addr, conn.remote_address());

        // 7. 写出所有待发 UDP 包（确保关闭/错误告警能及时送达对端）
        flush_transmits(&socket, &mut conn, now, &mut tx_buf);

        while let Some(ev) = conn.poll_endpoint_events() {
            if let Some(cev) = endpoint.handle_event(ch, ev) {
                conn.handle_event(cev);
            }
        }

        if lost || closing {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(LinkError::Closed));
            }
            break;
        }

        let wait = clamp_wait(conn.poll_timeout(), Instant::now());
        let _ = socket.set_nonblocking(false);
        let _ = socket.set_read_timeout(Some(wait));
        match socket.recv_from(&mut rx_buf) {
            Ok((n, remote)) => {
                handle_client_datagram(&mut endpoint, &socket, &mut conn, remote, &rx_buf[..n], &mut resp_buf);
                let _ = socket.set_nonblocking(true);
                for _ in 0..MAX_DRAIN_PER_TICK {
                    match socket.recv_from(&mut rx_buf) {
                        Ok((n, remote)) => {
                            handle_client_datagram(
                                &mut endpoint,
                                &socket,
                                &mut conn,
                                remote,
                                &rx_buf[..n],
                                &mut resp_buf,
                            );
                        }
                        Err(_) => break,
                    }
                }
                let _ = socket.set_nonblocking(false);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(_) => {
                // 等待期间若发生短暂 socket 错误则继续检查命令/迁移/超时。
            }
        }
    }
}

fn handle_client_datagram(
    endpoint: &mut Endpoint,
    socket: &UdpSocket,
    conn: &mut Connection,
    remote: SocketAddr,
    data: &[u8],
    resp_buf: &mut Vec<u8>,
) {
    let now = Instant::now();
    resp_buf.clear();
    let Some(event) = endpoint.handle(now, remote, None, None, data.into(), resp_buf) else {
        return;
    };
    match event {
        DatagramEvent::ConnectionEvent(_, ev) => conn.handle_event(ev),
        DatagramEvent::Response(transmit) => send_transmit(socket, &transmit, resp_buf),
        DatagramEvent::NewConnection(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_connect_and_bidirectional_roundtrip() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let listener = QuicListener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = listener.local_addr();

        let accept_handle =
            thread::spawn(move || listener.accept_timeout(Duration::from_secs(5)).unwrap());
        let client = quic_connect(
            addr,
            &client_id,
            Some(server_id.fingerprint()),
            Duration::from_secs(5),
        )
        .unwrap();
        let server = accept_handle.join().unwrap();

        assert_eq!(client.peer_fingerprint(), server_id.fingerprint());
        assert_eq!(server.peer_fingerprint(), client_id.fingerprint());

        // 服务端先发（验证客户端自动建流占位不会死锁）
        server.send(b"welcome").unwrap();
        assert_eq!(
            client.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"welcome"
        );

        // 客户端发送较大帧
        let big: Vec<u8> = (0..180_000usize).map(|i| (i % 253) as u8).collect();
        client.send(&big).unwrap();
        assert_eq!(server.recv_timeout(Duration::from_secs(5)).unwrap(), big);

        // 服务端回传
        server.send(b"ack-big").unwrap();
        assert_eq!(
            client.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"ack-big"
        );

        client.close();
        server.close();
    }

    #[test]
    fn quic_rejects_wrong_fingerprint() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let impostor = Identity::generate().unwrap();
        let listener = QuicListener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = listener.local_addr();

        let err = quic_connect(
            addr,
            &client_id,
            Some(impostor.fingerprint()),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(err, LinkError::FingerprintMismatch), "{err}");
        assert!(listener.accept_timeout(Duration::from_millis(150)).is_err());
    }

    #[test]
    fn quic_client_migration_preserves_session() {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let listener = QuicListener::bind("127.0.0.1:0".parse().unwrap(), &server_id).unwrap();
        let addr = listener.local_addr();

        let accept_handle =
            thread::spawn(move || listener.accept_timeout(Duration::from_secs(5)).unwrap());
        let client = quic_connect(
            addr,
            &client_id,
            Some(server_id.fingerprint()),
            Duration::from_secs(5),
        )
        .unwrap();
        let server = accept_handle.join().unwrap();

        client.send(b"before-migrate").unwrap();
        assert_eq!(
            server.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"before-migrate"
        );

        let old_addr = client.local_addr();
        let new_addr = client.migrate("127.0.0.1:0".parse().unwrap()).unwrap();
        assert_ne!(new_addr, old_addr);
        assert_eq!(client.local_addr(), new_addr);

        // 迁移后双向继续收发
        client.send(b"after-migrate-c2s").unwrap();
        assert_eq!(
            server.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"after-migrate-c2s"
        );
        server.send(b"after-migrate-s2c").unwrap();
        assert_eq!(
            client.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"after-migrate-s2c"
        );

        client.close();
        server.close();
    }
}
