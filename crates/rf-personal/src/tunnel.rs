//! 基于 Git Issue 的跨公网打洞信令与密文通道兜底（`RFI1`）。
//!
//! 连接优先级（在同一个临时 Issue 上完成，不污染仓库 git 提交历史）：
//! 1. **STUN + UDP P2P 打洞**（`PathKind::P2p`）：双方通过 Issue 交换 STUN 外网候选地址并双向打洞，
//!    打通后立即关闭 Issue，在 UDP 上跑完整 TLS 1.3 + 公钥指纹固定；
//! 2. **可选密文中继**（`PathKind::Relay`）：若打洞失败且配置了 `rustflows server`，优先走中继并关闭 Issue；
//! 3. **Git Issue 密文通道兜底**（`PathKind::Git`）：零服务器终极保底，在同一个 Issue 下通过评论
//!    批量分片承载端到端 TLS 1.3 密文（延迟较高但可穿透任意 NAT 与防火墙），断开后自动关闭 Issue。

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rf_git_provider::{ProviderError, RepoApi, RepoComment, RepoIssue};
use rf_link::{
    ByteStream, Fingerprint, Identity, Link, LinkError, PathKind, PunchRole, SplitStream,
    StreamControl, UdpStream, Waker, accept_on_stream, connect_on_stream, discover_reflexive,
    discover_reflexive_with_servers, punch_udp, random_id, server_config,
};

use crate::{fingerprint_hex, lan_ipv4_addresses};

const TITLE_PREFIX: &str = "rf-i1";
const REVERSE_TCP_MAGIC: &[u8; 4] = b"RFRV";
const REVERSE_TCP_PRELUDE_LEN: usize = 12;
/// 单条评论承载的最大原始密文字节（42 KiB → Base64 约 56 KB，安全低于 GitHub 65,536 字符上限）。
const MAX_CHUNK_BYTES: usize = 42 * 1024;
/// 接收单条评论的最大原始密文字节上限。
const MAX_DECODED_CHUNK: usize = 64 * 1024;
const MAX_OUT_BUF: usize = 256 * 1024;
const STALE_ISSUE_SECS: u64 = 5 * 60;
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(3);

/// 访问某个 Git 仓库的工厂句柄（可按需创建独立实例供读写线程并发调用）。
#[derive(Clone)]
pub struct RepoEndpoint {
    /// 仓库拥有者（本人账号名或跨账号共享仓库拥有者）。
    pub owner: String,
    /// 仓库名（默认为 `rustflows-account`）。
    pub repo: String,
    /// 创建仓库接口实例的工厂。
    pub make: Arc<dyn Fn() -> Box<dyn RepoApi> + Send + Sync>,
}

impl std::fmt::Debug for RepoEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoEndpoint")
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            .finish_non_exhaustive()
    }
}

/// Git Issue 信令与密文通道的时序参数（生产默认对平台限流友好；测试可加速）。
#[derive(Debug, Clone)]
pub struct TunnelTiming {
    /// 被控端待命轮询开启 Issue 的间隔。
    pub issue_poll: Duration,
    /// 等待对端信令（`ANSWER` / `MODE`）的轮询间隔。
    pub signal_poll: Duration,
    /// 等待对端响应 `ANSWER` 的超时。
    pub signal_timeout: Duration,
    /// STUN 外网探测超时。
    pub stun_timeout: Duration,
    /// UDP 双向打洞超时。
    pub punch_timeout: Duration,
    /// 打洞失败后，被控端等待控制端决定（中继或 Git 兜底）的超时。
    pub fallback_wait: Duration,
    /// Git 密文通道活跃期轮询评论间隔。
    pub stream_poll_active: Duration,
    /// Git 密文通道空闲期轮询评论间隔。
    pub stream_poll_idle: Duration,
    /// Git 密文通道写出合批窗口（把多次小写入合并进单条评论）。
    pub coalesce_window: Duration,
    /// 是否尝试 UDP P2P 打洞（设为 `false` 可用于测试直接验证 Git 兜底路径）。
    pub allow_p2p: bool,
    /// 自定义 STUN 服务器列表（空则使用 `rf_link::DEFAULT_STUN_SERVERS`）。
    pub stun_servers: Vec<String>,
}

impl Default for TunnelTiming {
    fn default() -> Self {
        Self {
            issue_poll: Duration::from_secs(6),
            signal_poll: Duration::from_millis(600),
            signal_timeout: Duration::from_secs(20),
            stun_timeout: Duration::from_millis(1500),
            punch_timeout: Duration::from_secs(3),
            fallback_wait: Duration::from_secs(15),
            stream_poll_active: Duration::from_millis(600),
            stream_poll_idle: Duration::from_millis(1500),
            coalesce_window: Duration::from_millis(120),
            allow_p2p: true,
            stun_servers: Vec::new(),
        }
    }
}

impl TunnelTiming {
    /// 供自动化测试使用的快速参数。
    pub fn fast_for_test(allow_p2p: bool, stun_servers: Vec<String>) -> Self {
        Self {
            issue_poll: Duration::from_millis(25),
            signal_poll: Duration::from_millis(20),
            signal_timeout: Duration::from_secs(5),
            stun_timeout: Duration::from_millis(300),
            punch_timeout: Duration::from_millis(500),
            fallback_wait: Duration::from_secs(4),
            stream_poll_active: Duration::from_millis(20),
            stream_poll_idle: Duration::from_millis(50),
            coalesce_window: Duration::from_millis(10),
            allow_p2p,
            stun_servers,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_hex8(s: &str) -> Option<[u8; 8]> {
    if s.len() != 16 {
        return None;
    }
    let mut out = [0u8; 8];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn fp_prefix16(fp: Fingerprint) -> String {
    fingerprint_hex(fp).chars().take(16).collect()
}

/// 解析后的连接邀约 Issue 标题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfferTitle {
    pub service: String,
    pub target_fp16: String,
    pub initiator_fp16: String,
    pub session_id: [u8; 8],
}

pub(crate) fn format_offer_title(
    service: &str,
    target_fp: Fingerprint,
    my_fp: Fingerprint,
    session_id: [u8; 8],
) -> String {
    format!(
        "{TITLE_PREFIX}:{service}:{}:{}:{}",
        fp_prefix16(target_fp),
        fp_prefix16(my_fp),
        hex_of(&session_id)
    )
}

pub(crate) fn parse_offer_title(title: &str) -> Option<OfferTitle> {
    let mut parts = title.trim().split(':');
    if parts.next()? != TITLE_PREFIX {
        return None;
    }
    let service = parts.next()?.to_owned();
    let target_fp16 = parts.next()?.to_ascii_lowercase();
    let initiator_fp16 = parts.next()?.to_ascii_lowercase();
    let sid_str = parts.next()?;
    if parts.next().is_some()
        || service.is_empty()
        || target_fp16.len() != 16
        || initiator_fp16.len() != 16
    {
        return None;
    }
    let session_id = parse_hex8(sid_str)?;
    Some(OfferTitle {
        service,
        target_fp16,
        initiator_fp16,
        session_id,
    })
}

fn is_lan_reverse_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || v4.is_loopback() || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => v6.is_loopback() || ((v6.segments()[0] & 0xFE00) == 0xFC00),
    }
}

fn format_signal_body(
    tag: &str,
    ts: u64,
    candidates: &[SocketAddr],
    rev_tcp_cands: &[SocketAddr],
) -> String {
    let cands: Vec<String> = candidates.iter().map(SocketAddr::to_string).collect();
    if rev_tcp_cands.is_empty() {
        format!("RFI1 {tag} ts={ts} cand={}", cands.join(","))
    } else {
        let rcands: Vec<String> = rev_tcp_cands.iter().map(SocketAddr::to_string).collect();
        format!(
            "RFI1 {tag} ts={ts} cand={} rcand={}",
            cands.join(","),
            rcands.join(",")
        )
    }
}

fn parse_signal_body(
    body: &str,
    expected_tag: &str,
) -> Option<(u64, Vec<SocketAddr>, Vec<SocketAddr>)> {
    for line in body.lines() {
        let mut it = line.split_whitespace();
        if it.next() != Some("RFI1") || it.next() != Some(expected_tag) {
            continue;
        }
        let mut ts = 0u64;
        let mut cands = Vec::new();
        let mut rcands = Vec::new();
        for tok in it {
            if let Some(v) = tok.strip_prefix("ts=") {
                ts = v.parse().unwrap_or(0);
            } else if let Some(v) = tok.strip_prefix("cand=") {
                for raw in v.split(',').filter(|s| !s.is_empty()) {
                    if let Ok(addr) = raw.parse::<SocketAddr>()
                        && !cands.contains(&addr)
                        && cands.len() < 8
                    {
                        cands.push(addr);
                    }
                }
            } else if let Some(v) = tok.strip_prefix("rcand=") {
                for raw in v.split(',').filter(|s| !s.is_empty()) {
                    if let Ok(addr) = raw.parse::<SocketAddr>()
                        && !rcands.contains(&addr)
                        && rcands.len() < 6
                    {
                        rcands.push(addr);
                    }
                }
            }
        }
        return Some((ts, cands, rcands));
    }
    None
}

fn gather_reverse_tcp_candidates(listener: &TcpListener) -> Vec<SocketAddr> {
    let Ok(local) = listener.local_addr() else {
        return Vec::new();
    };
    if local.port() == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for ip in lan_ipv4_addresses() {
        let addr = SocketAddr::new(IpAddr::V4(ip), local.port());
        if !out.contains(&addr) && out.len() < 4 {
            out.push(addr);
        }
    }
    out
}

fn try_accept_reverse_tcp(listener: &TcpListener, expected_sid: [u8; 8]) -> Option<TcpStream> {
    loop {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                if !is_lan_reverse_ip(peer.ip()) {
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
                let mut prelude = [0u8; REVERSE_TCP_PRELUDE_LEN];
                if stream.read_exact(&mut prelude).is_ok()
                    && &prelude[0..4] == REVERSE_TCP_MAGIC
                    && prelude[4..12] == expected_sid
                {
                    let _ = stream.set_read_timeout(None);
                    return Some(stream);
                }
            }
            Err(_) => return None,
        }
    }
}

fn try_dial_reverse_tcp(rcands: &[SocketAddr], sid: [u8; 8]) -> Option<TcpStream> {
    let mut prelude = [0u8; REVERSE_TCP_PRELUDE_LEN];
    prelude[0..4].copy_from_slice(REVERSE_TCP_MAGIC);
    prelude[4..12].copy_from_slice(&sid);
    for &addr in rcands {
        if !is_lan_reverse_ip(addr.ip()) {
            continue;
        }
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(1200)) {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(600)));
            if stream.write_all(&prelude).is_ok() {
                let _ = stream.set_write_timeout(None);
                return Some(stream);
            }
        }
    }
    None
}

fn parse_mode_comment(body: &str) -> Option<&str> {
    let mut it = body.split_whitespace();
    if it.next() == Some("RFI1") && it.next() == Some("MODE") {
        it.next()
    } else {
        None
    }
}

enum ChunkMsg {
    Data { seq: u64, bytes: Vec<u8> },
    Eof { seq: u64 },
}

fn parse_chunk_comment(body: &str, expected_dir: char) -> Option<ChunkMsg> {
    let mut it = body.split_whitespace();
    if it.next()? != "RFI1" {
        return None;
    }
    let dir = it.next()?;
    if dir.len() != 1 || dir.chars().next()? != expected_dir {
        return None;
    }
    let seq: u64 = it.next()?.parse().ok()?;
    let payload = it.next()?;
    if payload == "EOF" {
        return Some(ChunkMsg::Eof { seq });
    }
    let bytes = STANDARD.decode(payload).ok()?;
    if bytes.len() > MAX_DECODED_CHUNK {
        return None;
    }
    Some(ChunkMsg::Data { seq, bytes })
}

fn gather_udp_candidates(socket: &UdpSocket, timing: &TunnelTiming) -> Vec<SocketAddr> {
    if !timing.allow_p2p {
        return Vec::new();
    }
    let mut cands = Vec::new();
    let reflexive = if timing.stun_servers.is_empty() {
        discover_reflexive(socket, timing.stun_timeout)
    } else {
        let refs: Vec<&str> = timing.stun_servers.iter().map(String::as_str).collect();
        discover_reflexive_with_servers(socket, &refs, timing.stun_timeout)
    };
    if let Some(addr) = reflexive {
        cands.push(addr);
    }
    if let Ok(local) = socket.local_addr()
        && local.port() != 0
    {
        for ip in lan_ipv4_addresses() {
            let candidate = SocketAddr::new(std::net::IpAddr::V4(ip), local.port());
            if !cands.contains(&candidate) && cands.len() < 6 {
                cands.push(candidate);
            }
        }
    }
    cands
}

fn fetch_all_new_comments(
    api: &dyn RepoApi,
    owner: &str,
    repo: &str,
    number: &str,
    seen_count: &mut usize,
    seen_ids: &mut HashSet<String>,
) -> Result<Vec<RepoComment>, ProviderError> {
    let mut fresh = Vec::new();
    loop {
        let page = (*seen_count / 100) + 1;
        let items = api.list_issue_comments(owner, repo, number, page)?;
        let count = items.len();
        let mut added = 0usize;
        for c in items {
            if seen_ids.insert(c.id.clone()) {
                *seen_count += 1;
                added += 1;
                fresh.push(c);
            }
        }
        if count < 100 || added == 0 {
            break;
        }
    }
    Ok(fresh)
}

// ---------------------------------------------------------------------------
// IssueByteStream：在 Git Issue 评论上承载有序双向字节流（实现 ByteStream）
// ---------------------------------------------------------------------------

struct IssueState {
    in_buf: VecDeque<u8>,
    out_buf: VecDeque<u8>,
    peer_eof: bool,
    local_closed: bool,
    error: Option<String>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    last_activity: Instant,
}

struct IssueShared {
    state: Mutex<IssueState>,
    rx_cv: Condvar,
    tx_cv: Condvar,
    closed: AtomicBool,
}

impl IssueShared {
    fn fail(&self, msg: &str) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut s) = self.state.lock() {
            if s.error.is_none() {
                s.error = Some(msg.to_owned());
            }
            s.peer_eof = true;
            s.local_closed = true;
        }
        self.rx_cv.notify_all();
        self.tx_cv.notify_all();
    }
}

/// 基于单个 Git Issue 评论的端到端密文字节流（实现 [`ByteStream`]）。
pub struct IssueByteStream {
    shared: Arc<IssueShared>,
}

impl std::fmt::Debug for IssueByteStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssueByteStream").finish_non_exhaustive()
    }
}

impl IssueByteStream {
    /// 启动评论读写线程，接管已打开的 Issue 作为字节流。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        endpoint: RepoEndpoint,
        issue_number: String,
        local_dir: char,
        peer_dir: char,
        initial_comments: Vec<RepoComment>,
        seen_count: usize,
        seen_ids: HashSet<String>,
        timing: TunnelTiming,
    ) -> io::Result<Self> {
        let shared = Arc::new(IssueShared {
            state: Mutex::new(IssueState {
                in_buf: VecDeque::new(),
                out_buf: VecDeque::new(),
                peer_eof: false,
                local_closed: false,
                error: None,
                read_timeout: None,
                write_timeout: None,
                last_activity: Instant::now(),
            }),
            rx_cv: Condvar::new(),
            tx_cv: Condvar::new(),
            closed: AtomicBool::new(false),
        });

        let rx_shared = shared.clone();
        let rx_ep = endpoint.clone();
        let rx_num = issue_number.clone();
        let rx_timing = timing.clone();
        thread::Builder::new()
            .name("rf-git-rx".to_owned())
            .spawn(move || {
                issue_rx_loop(
                    rx_shared,
                    rx_ep,
                    rx_num,
                    peer_dir,
                    initial_comments,
                    seen_count,
                    seen_ids,
                    rx_timing,
                );
            })?;

        let tx_shared = shared.clone();
        thread::Builder::new()
            .name("rf-git-tx".to_owned())
            .spawn(move || issue_tx_loop(tx_shared, endpoint, issue_number, local_dir, timing))?;

        Ok(Self { shared })
    }
}

#[allow(clippy::too_many_arguments)]
fn issue_rx_loop(
    shared: Arc<IssueShared>,
    endpoint: RepoEndpoint,
    issue_number: String,
    peer_dir: char,
    initial_comments: Vec<RepoComment>,
    mut seen_count: usize,
    mut seen_ids: HashSet<String>,
    timing: TunnelTiming,
) {
    let api = (endpoint.make)();
    let mut expected_seq = 0u64;
    let mut reorder: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut eof_seq: Option<u64> = None;
    let mut consecutive_errors = 0u32;

    let mut process = |comments: Vec<RepoComment>| -> bool {
        let mut delivered = false;
        let mut reached_eof = false;
        for c in comments {
            let Some(msg) = parse_chunk_comment(&c.body, peer_dir) else {
                continue;
            };
            match msg {
                ChunkMsg::Data { seq, bytes } => {
                    if seq >= expected_seq {
                        reorder.entry(seq).or_insert(bytes);
                    }
                }
                ChunkMsg::Eof { seq } => {
                    eof_seq = Some(seq);
                }
            }
        }
        let mut ready = Vec::new();
        while let Some(chunk) = reorder.remove(&expected_seq) {
            ready.extend_from_slice(&chunk);
            expected_seq = expected_seq.saturating_add(1);
            delivered = true;
        }
        if eof_seq == Some(expected_seq) {
            reached_eof = true;
        }
        if delivered || reached_eof {
            if let Ok(mut s) = shared.state.lock() {
                if !ready.is_empty() {
                    s.in_buf.extend(ready);
                    s.last_activity = Instant::now();
                }
                if reached_eof {
                    s.peer_eof = true;
                }
            }
            shared.rx_cv.notify_all();
        }
        reached_eof
    };

    if process(initial_comments) {
        return;
    }

    while !shared.closed.load(Ordering::SeqCst) {
        match fetch_all_new_comments(
            &*api,
            &endpoint.owner,
            &endpoint.repo,
            &issue_number,
            &mut seen_count,
            &mut seen_ids,
        ) {
            Ok(comments) => {
                consecutive_errors = 0;
                if !comments.is_empty() && process(comments) {
                    return;
                }
            }
            Err(ProviderError::RateLimited(_)) => {
                thread::sleep(RATE_LIMIT_BACKOFF);
                continue;
            }
            Err(ProviderError::NotFound) => {
                if let Ok(mut s) = shared.state.lock() {
                    s.peer_eof = true;
                }
                shared.rx_cv.notify_all();
                return;
            }
            Err(e) => {
                consecutive_errors += 1;
                if consecutive_errors >= 8 {
                    shared.fail(&format!("Git 通道读取失败：{e}"));
                    return;
                }
            }
        }
        let sleep_dur = shared
            .state
            .lock()
            .map(|s| {
                if s.last_activity.elapsed() < Duration::from_secs(5) {
                    timing.stream_poll_active
                } else {
                    timing.stream_poll_idle
                }
            })
            .unwrap_or(timing.stream_poll_active);
        thread::sleep(sleep_dur);
    }
}

fn post_with_retry(
    api: &dyn RepoApi,
    endpoint: &RepoEndpoint,
    issue_number: &str,
    body: &str,
) -> Result<(), ProviderError> {
    let mut retries = 0u32;
    loop {
        match api.create_issue_comment(&endpoint.owner, &endpoint.repo, issue_number, body) {
            Ok(_) => return Ok(()),
            Err(ProviderError::RateLimited(_)) if retries < 5 => {
                retries += 1;
                thread::sleep(RATE_LIMIT_BACKOFF);
            }
            Err(e) if retries < 2 => {
                retries += 1;
                thread::sleep(Duration::from_millis(500));
                if matches!(e, ProviderError::Unauthorized | ProviderError::Forbidden(_)) {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn issue_tx_loop(
    shared: Arc<IssueShared>,
    endpoint: RepoEndpoint,
    issue_number: String,
    local_dir: char,
    timing: TunnelTiming,
) {
    let api = (endpoint.make)();
    let mut seq = 0u64;
    loop {
        let (chunk, finish) = {
            let Ok(mut s) = shared.state.lock() else {
                return;
            };
            while s.out_buf.is_empty() && !s.local_closed && !shared.closed.load(Ordering::SeqCst) {
                s = match shared.tx_cv.wait(s) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            // 合批窗口：等待短暂时间，把同一批 TLS 写入或多次键鼠输入合并进一条评论。
            if !s.out_buf.is_empty()
                && s.out_buf.len() < MAX_CHUNK_BYTES
                && !s.local_closed
                && !shared.closed.load(Ordering::SeqCst)
            {
                let (g, _) = match shared.tx_cv.wait_timeout(s, timing.coalesce_window) {
                    Ok(v) => v,
                    Err(_) => return,
                };
                s = g;
            }
            let take = s.out_buf.len().min(MAX_CHUNK_BYTES);
            let chunk: Vec<u8> = s.out_buf.drain(..take).collect();
            let finish =
                s.out_buf.is_empty() && (s.local_closed || shared.closed.load(Ordering::SeqCst));
            if !chunk.is_empty() {
                s.last_activity = Instant::now();
            }
            if s.out_buf.len() < MAX_OUT_BUF {
                shared.rx_cv.notify_all();
            }
            (chunk, finish)
        };

        if !chunk.is_empty() {
            let body = format!("RFI1 {local_dir} {seq} {}", STANDARD.encode(&chunk));
            if let Err(e) = post_with_retry(&*api, &endpoint, &issue_number, &body) {
                shared.fail(&format!("Git 通道发送失败：{e}"));
                let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue_number);
                return;
            }
            seq = seq.saturating_add(1);
        }

        if finish {
            let eof = format!("RFI1 {local_dir} {seq} EOF");
            let _ = api.create_issue_comment(&endpoint.owner, &endpoint.repo, &issue_number, &eof);
            let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue_number);
            return;
        }
    }
}

fn issue_read(shared: &IssueShared, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let start = Instant::now();
    let mut s = shared
        .state
        .lock()
        .map_err(|_| io::Error::other("Git 通道内部锁失效"))?;
    loop {
        if !s.in_buf.is_empty() {
            let n = buf.len().min(s.in_buf.len());
            for slot in buf.iter_mut().take(n) {
                if let Some(b) = s.in_buf.pop_front() {
                    *slot = b;
                }
            }
            return Ok(n);
        }
        if s.peer_eof {
            if let Some(err) = &s.error {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.clone()));
            }
            return Ok(0);
        }
        if shared.closed.load(Ordering::SeqCst) {
            return Ok(0);
        }
        match s.read_timeout {
            Some(limit) => {
                let elapsed = start.elapsed();
                if elapsed >= limit {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Git 通道读取超时"));
                }
                let (g, _) = shared
                    .rx_cv
                    .wait_timeout(s, limit.saturating_sub(elapsed))
                    .map_err(|_| io::Error::other("Git 通道条件变量失效"))?;
                s = g;
            }
            None => {
                s = shared
                    .rx_cv
                    .wait(s)
                    .map_err(|_| io::Error::other("Git 通道条件变量失效"))?;
            }
        }
    }
}

fn issue_write(shared: &IssueShared, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let start = Instant::now();
    let mut s = shared
        .state
        .lock()
        .map_err(|_| io::Error::other("Git 通道内部锁失效"))?;
    loop {
        if shared.closed.load(Ordering::SeqCst) || s.local_closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Git 通道已关闭",
            ));
        }
        if s.out_buf.len() < MAX_OUT_BUF {
            let n = buf.len().min(MAX_OUT_BUF - s.out_buf.len());
            s.out_buf.extend(&buf[..n]);
            drop(s);
            shared.tx_cv.notify_one();
            return Ok(n);
        }
        match s.write_timeout {
            Some(limit) => {
                let elapsed = start.elapsed();
                if elapsed >= limit {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "Git 通道写入超时"));
                }
                let (g, _) = shared
                    .rx_cv
                    .wait_timeout(s, limit.saturating_sub(elapsed))
                    .map_err(|_| io::Error::other("Git 通道条件变量失效"))?;
                s = g;
            }
            None => {
                s = shared
                    .rx_cv
                    .wait(s)
                    .map_err(|_| io::Error::other("Git 通道条件变量失效"))?;
            }
        }
    }
}

impl Read for IssueByteStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        issue_read(&self.shared, buf)
    }
}

impl Write for IssueByteStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        issue_write(&self.shared, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct IssueReader(Arc<IssueShared>);
impl Read for IssueReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        issue_read(&self.0, buf)
    }
}

struct IssueWriter(Arc<IssueShared>);
impl Write for IssueWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        issue_write(&self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct IssueControl(Arc<IssueShared>);
impl StreamControl for IssueControl {
    fn shutdown(&self) {
        if let Ok(mut s) = self.0.state.lock() {
            s.local_closed = true;
        }
        self.0.closed.store(true, Ordering::SeqCst);
        self.0.rx_cv.notify_all();
        self.0.tx_cv.notify_all();
    }

    fn write_close_bytes(&self, data: &[u8]) {
        if !data.is_empty()
            && let Ok(mut s) = self.0.state.lock()
            && !s.local_closed
        {
            s.out_buf.extend(data);
            s.local_closed = true;
            drop(s);
            self.0.tx_cv.notify_all();
        }
    }
}

impl ByteStream for IssueByteStream {
    fn peer_addr(&self) -> SocketAddr {
        SocketAddr::from(([0, 0, 0, 0], 0))
    }

    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        let mut s = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("Git 通道内部锁失效"))?;
        s.read_timeout = dur;
        Ok(())
    }

    fn set_write_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        let mut s = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("Git 通道内部锁失效"))?;
        s.write_timeout = dur;
        Ok(())
    }

    fn split(self: Box<Self>) -> io::Result<SplitStream> {
        let s = self.shared.clone();
        Ok((
            Box::new(IssueReader(s.clone())),
            Box::new(IssueWriter(s.clone())),
            Arc::new(IssueControl(s)),
        ))
    }
}

// ---------------------------------------------------------------------------
// 控制端发起连接：Git Issue 信令 → UDP P2P 打洞 → 可选 Relay → Git 密文通道兜底
// ---------------------------------------------------------------------------

/// 经 Git Issue 发起跨公网连接：优先 STUN + UDP 打洞，其次尝试可选中继，最终无缝回退到 Git 密文通道。
pub fn connect_via_git_issue<F>(
    endpoint: &RepoEndpoint,
    service: &str,
    target_fp: Fingerprint,
    identity: &Identity,
    waker: Option<Waker>,
    mut relay_fallback: Option<F>,
    timing: &TunnelTiming,
) -> Result<Link, LinkError>
where
    F: FnOnce() -> Result<Link, LinkError>,
{
    let result = connect_via_git_issue_mut(
        endpoint,
        service,
        target_fp,
        identity,
        waker,
        &mut relay_fallback,
        timing,
    );
    // 单仓库入口没有备用平台；信令提前失败时仍可尝试尚未使用的中继。
    match (result, relay_fallback) {
        (Err(LinkError::FingerprintMismatch), _) => Err(LinkError::FingerprintMismatch),
        (Err(_), Some(try_relay)) => try_relay(),
        (result, _) => result,
    }
}

/// 内部可变中继回调版本：多平台故障切换时，若主平台连建 Issue 都失败，保留 `relay_fallback` 供备用平台使用。
pub(crate) fn connect_via_git_issue_mut<F>(
    endpoint: &RepoEndpoint,
    service: &str,
    target_fp: Fingerprint,
    identity: &Identity,
    waker: Option<Waker>,
    relay_fallback: &mut Option<F>,
    timing: &TunnelTiming,
) -> Result<Link, LinkError>
where
    F: FnOnce() -> Result<Link, LinkError>,
{
    let api = (endpoint.make)();
    let sid = random_id();
    let udp_sock = UdpSocket::bind("0.0.0.0:0").ok();
    let my_cands = udp_sock
        .as_ref()
        .map(|s| gather_udp_candidates(s, timing))
        .unwrap_or_default();
    let rev_listener = if timing.allow_p2p {
        TcpListener::bind("0.0.0.0:0").ok().and_then(|l| {
            l.set_nonblocking(true).ok()?;
            Some(l)
        })
    } else {
        None
    };
    let my_rcands = rev_listener
        .as_ref()
        .map(gather_reverse_tcp_candidates)
        .unwrap_or_default();

    let title = format_offer_title(service, target_fp, identity.fingerprint(), sid);
    let body = format_signal_body("OFFER", unix_now(), &my_cands, &my_rcands);
    let issue = api
        .create_issue(&endpoint.owner, &endpoint.repo, &title, &body)
        .map_err(|e| LinkError::Relay(format!("创建 Git 信令 Issue 失败：{e}")))?;

    // 等待被控端经局域网反向 TCP 直连（穿透 Android / Quest TUN VPN）或回应 RFI1 ANSWER。
    let deadline = Instant::now() + timing.signal_timeout;
    let mut seen_count = 0usize;
    let mut seen_ids = HashSet::new();
    let mut peer_cands: Option<Vec<SocketAddr>> = None;
    let mut early_comments: Vec<RepoComment> = Vec::new();
    while Instant::now() < deadline {
        if let Some(ref listener) = rev_listener
            && let Some(tcp) = try_accept_reverse_tcp(listener, sid)
        {
            match connect_on_stream(
                Box::new(tcp),
                identity,
                Some(target_fp),
                PathKind::Direct,
                waker.clone(),
            ) {
                Ok(link) => {
                    let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                    return Ok(link);
                }
                Err(LinkError::FingerprintMismatch) => {
                    let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                    return Err(LinkError::FingerprintMismatch);
                }
                Err(_) => {}
            }
        }
        match fetch_all_new_comments(
            &*api,
            &endpoint.owner,
            &endpoint.repo,
            &issue.number,
            &mut seen_count,
            &mut seen_ids,
        ) {
            Ok(comments) => {
                for c in comments {
                    if let Some((_, cands, _)) = parse_signal_body(&c.body, "ANSWER") {
                        peer_cands = Some(cands);
                    } else {
                        early_comments.push(c);
                    }
                }
                if peer_cands.is_some() {
                    break;
                }
            }
            Err(ProviderError::RateLimited(_)) => {
                thread::sleep(RATE_LIMIT_BACKOFF);
                continue;
            }
            Err(_) => {}
        }
        let step_until = (Instant::now() + timing.signal_poll).min(deadline);
        while Instant::now() < step_until {
            if let Some(ref listener) = rev_listener
                && let Some(tcp) = try_accept_reverse_tcp(listener, sid)
            {
                match connect_on_stream(
                    Box::new(tcp),
                    identity,
                    Some(target_fp),
                    PathKind::Direct,
                    waker.clone(),
                ) {
                    Ok(link) => {
                        let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                        return Ok(link);
                    }
                    Err(LinkError::FingerprintMismatch) => {
                        let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                        return Err(LinkError::FingerprintMismatch);
                    }
                    Err(_) => {}
                }
            }
            let rem = step_until.saturating_duration_since(Instant::now());
            thread::sleep(rem.min(Duration::from_millis(50)));
        }
    }

    let Some(peer_cands) = peer_cands else {
        let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
        return Err(LinkError::Relay(
            "对方设备未响应跨网连接邀约（可能未开启共享或未同步账号）".to_owned(),
        ));
    };

    // 1. 优先尝试 UDP P2P 打洞（0 中继服务器、低延迟直连）。
    if timing.allow_p2p
        && !my_cands.is_empty()
        && !peer_cands.is_empty()
        && let Some(sock) = udp_sock
        && let Ok(res) = punch_udp(&sock, sid, PunchRole::Client, &peer_cands, timing.punch_timeout)
        && let Ok(stream) = UdpStream::new(sock, res.peer, sid, res.early_packet)
    {
        match connect_on_stream(
            Box::new(stream),
            identity,
            Some(target_fp),
            PathKind::P2p,
            waker.clone(),
        ) {
            Ok(link) => {
                let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                return Ok(link);
            }
            Err(LinkError::FingerprintMismatch) => {
                let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                return Err(LinkError::FingerprintMismatch);
            }
            Err(_) => {
                // 打洞链路握手失败，继续尝试中继或 Git 密文兜底。
            }
        }
    }

    // 2. 若配置了密文中继，优先于 Git 慢速通道尝试（指纹不匹配绝不降级到 Git）。
    if let Some(try_relay) = relay_fallback.take() {
        match try_relay() {
            Ok(link) => {
                let _ = api.create_issue_comment(
                    &endpoint.owner,
                    &endpoint.repo,
                    &issue.number,
                    "RFI1 MODE relay",
                );
                let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                return Ok(link);
            }
            Err(LinkError::FingerprintMismatch) => {
                let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
                return Err(LinkError::FingerprintMismatch);
            }
            Err(_) => {
                // 中继不可达或对端未在中继待命，继续回退到 Git 密文兜底通道。
            }
        }
    }

    // 3. 终极兜底：复用同一个 Issue 升级为端到端 TLS 1.3 Git 密文通道。
    api.create_issue_comment(
        &endpoint.owner,
        &endpoint.repo,
        &issue.number,
        "RFI1 MODE git",
    )
    .map_err(|e| LinkError::Relay(format!("切换 Git 密文通道失败：{e}")))?;

    let stream = IssueByteStream::new(
        endpoint.clone(),
        issue.number.clone(),
        'C',
        'A',
        early_comments,
        seen_count,
        seen_ids,
        timing.clone(),
    )?;
    match connect_on_stream(
        Box::new(stream),
        identity,
        Some(target_fp),
        PathKind::Git,
        waker,
    ) {
        Ok(link) => Ok(link),
        Err(e) => {
            let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// 被控端响应邀约：回应候选 → 尝试 UDP P2P 打洞 → 无缝承接 Git 密文通道
// ---------------------------------------------------------------------------

/// 处理一个发给本机的连接邀约 Issue，在成功建立端到端认证连接后返回 [`Link`]。
pub(crate) fn accept_incoming_issue(
    endpoint: RepoEndpoint,
    issue: RepoIssue,
    offer: OfferTitle,
    identity: Arc<Identity>,
    waker: Option<Waker>,
    timing: TunnelTiming,
) -> Option<Link> {
    let api = (endpoint.make)();
    let (offer_ts, offer_cands, offer_rcands) = parse_signal_body(&issue.body, "OFFER")?;
    let now = unix_now();
    if offer_ts > 0 && now.saturating_sub(offer_ts) > STALE_ISSUE_SECS {
        // 清理过期残留 Issue，保持仓库整洁。
        let _ = api.close_issue(&endpoint.owner, &endpoint.repo, &issue.number);
        return None;
    }

    let cfg = server_config(&identity).ok()?;

    // 0. 局域网反向 TCP 直连优先：当被控端（Android / Quest）开启 Clash / Mihomo TUN VPN 导致
    //    入站 TCP/UDP 被内核 eBPF 丢弃时，由被控端经局域网 DIRECT 规则主动出站 TCP 回连控制端，
    //    无需等待慢速 Git 通道即可获得满速直连。
    if timing.allow_p2p
        && !offer_rcands.is_empty()
        && let Some(tcp) = try_dial_reverse_tcp(&offer_rcands, offer.session_id)
        && let Ok(link) = accept_on_stream(Box::new(tcp), cfg.clone(), PathKind::Direct, waker.clone())
    {
        return Some(link);
    }

    let udp_sock = if timing.allow_p2p && !offer_cands.is_empty() {
        UdpSocket::bind("0.0.0.0:0").ok()
    } else {
        None
    };
    let my_cands = udp_sock
        .as_ref()
        .map(|s| gather_udp_candidates(s, &timing))
        .unwrap_or_default();

    let answer = format_signal_body("ANSWER", unix_now(), &my_cands, &[]);
    api.create_issue_comment(&endpoint.owner, &endpoint.repo, &issue.number, &answer)
        .ok()?;

    // 1. 若双方均有 UDP 候选，先尝试并发 UDP 打洞。
    if timing.allow_p2p
        && !offer_cands.is_empty()
        && !my_cands.is_empty()
        && let Some(sock) = udp_sock
        && let Ok(res) = punch_udp(
            &sock,
            offer.session_id,
            PunchRole::Agent,
            &offer_cands,
            timing.punch_timeout,
        )
        && let Ok(stream) = UdpStream::new(sock, res.peer, offer.session_id, res.early_packet)
        && let Ok(link) = accept_on_stream(Box::new(stream), cfg.clone(), PathKind::P2p, waker.clone())
    {
        return Some(link);
    }

    // 2. 打洞未成功或被跳过：短暂监听控制端是否切换到 Git 密文通道。
    let deadline = Instant::now() + timing.fallback_wait;
    let mut seen_count = 0usize;
    let mut seen_ids = HashSet::new();
    let mut git_mode = false;
    let mut collected = Vec::new();
    while Instant::now() < deadline {
        match fetch_all_new_comments(
            &*api,
            &endpoint.owner,
            &endpoint.repo,
            &issue.number,
            &mut seen_count,
            &mut seen_ids,
        ) {
            Ok(comments) => {
                for c in comments {
                    if let Some(mode) = parse_mode_comment(&c.body) {
                        match mode {
                            "git" => git_mode = true,
                            "relay" => return None,
                            _ => {}
                        }
                    } else if parse_chunk_comment(&c.body, 'C').is_some() {
                        git_mode = true;
                        collected.push(c);
                    }
                }
                if git_mode {
                    break;
                }
            }
            Err(ProviderError::RateLimited(_)) => {
                thread::sleep(RATE_LIMIT_BACKOFF);
                continue;
            }
            Err(ProviderError::NotFound) => return None,
            Err(_) => {}
        }
        thread::sleep(timing.signal_poll);
    }

    if !git_mode {
        return None;
    }

    let stream = IssueByteStream::new(
        endpoint,
        issue.number,
        'A',
        'C',
        collected,
        seen_count,
        seen_ids,
        timing,
    )
    .ok()?;
    accept_on_stream(Box::new(stream), cfg, PathKind::Git, waker).ok()
}
