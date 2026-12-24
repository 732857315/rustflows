//! UDP NAT 打洞与轻量可靠有序字节流（`RFP1`）。
//!
//! 流程：
//! 1. 双方通过外部信令（如 Git Issue）交换 STUN 反射地址与局域网候选；
//! 2. 调用 [`punch_udp`] 在同一 `UdpSocket` 上双向并发打洞，自动锁定实际到达的对端 NAT 映射端口；
//! 3. 打洞成功后封装为实现 [`ByteStream`] 的 [`UdpStream`]，其上直接运行与 TCP 完全一致的
//!    TLS 1.3 + SPKI SHA-256 指纹固定与分帧通道。

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::link::{ByteStream, SplitStream, StreamControl};

const MAGIC: &[u8; 4] = b"RFP1";
const HEADER_LEN: usize = 28;
/// 单片 UDP 有效载荷上限（字节，规避常见 PPPoE/VPN 1280-1500 MTU 分片）。
pub const P2P_MAX_SEG: usize = 1150;
const MAX_SEG: usize = P2P_MAX_SEG;
const MAX_UDP_PACKET: usize = HEADER_LEN + MAX_SEG + 64;

const KIND_PUNCH: u8 = 0x01;
const KIND_PUNCH_ACK: u8 = 0x02;
const KIND_DATA: u8 = 0x10;
const KIND_ACK: u8 = 0x11;
const KIND_FIN: u8 = 0x12;
const KIND_KEEPALIVE: u8 = 0x13;

/// 高 BDP 跨网最大在途分片窗口：512 × 1150 B ≈ 588 KiB，100ms RTT 理论上限 47.1 Mbps（原 64 片仅 5.89 Mbps）。
pub const P2P_MAX_IN_FLIGHT: usize = 512;
const MAX_IN_FLIGHT: usize = P2P_MAX_IN_FLIGHT;
const INITIAL_CWND: usize = 64;
const MIN_CWND: usize = 16;
const MAX_SEND_BUF: usize = 2 * 1024 * 1024;
const MAX_RECV_REORDER: usize = 768;
const INITIAL_RTO: Duration = Duration::from_millis(160);
const MIN_RTO: Duration = Duration::from_millis(60);
const MAX_RTO: Duration = Duration::from_millis(2000);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(4);
const PEER_DEAD_TIMEOUT: Duration = Duration::from_secs(25);
const PUNCH_INTERVAL: Duration = Duration::from_millis(120);

/// 打洞角色，防止回环或对称反射自连。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PunchRole {
    /// 发起连接的一端（控制端）。
    Client = 1,
    /// 等待连接的一端（被控端）。
    Agent = 2,
}

impl PunchRole {
    const fn opposite(self) -> u8 {
        match self {
            PunchRole::Client => PunchRole::Agent as u8,
            PunchRole::Agent => PunchRole::Client as u8,
        }
    }
}

/// 打洞结果：已打通的对端地址以及打洞期间提前收到的首个数据包（若有）。
#[derive(Debug, Clone)]
pub struct PunchResult {
    /// 实际打通的对端外网/局域网 UDP 地址。
    pub peer: SocketAddr,
    /// 打洞阶段对方提前发来的第一个 `DATA` 包（避免丢失首个 TLS ClientHello）。
    pub early_packet: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy)]
struct Header {
    kind: u8,
    flags: u8,
    session_id: [u8; 8],
    seq: u32,
    ack: u32,
    sack_mask: u32,
    wnd: u16,
}

impl Header {
    fn encode(&self, out: &mut [u8; HEADER_LEN]) {
        out[0..4].copy_from_slice(MAGIC);
        out[4] = self.kind;
        out[5] = self.flags;
        out[6..14].copy_from_slice(&self.session_id);
        out[14..18].copy_from_slice(&self.seq.to_be_bytes());
        out[18..22].copy_from_slice(&self.ack.to_be_bytes());
        out[22..26].copy_from_slice(&self.sack_mask.to_be_bytes());
        out[26..28].copy_from_slice(&self.wnd.to_be_bytes());
    }

    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_LEN || &buf[0..4] != MAGIC {
            return None;
        }
        let mut session_id = [0u8; 8];
        session_id.copy_from_slice(&buf[6..14]);
        Some(Self {
            kind: buf[4],
            flags: buf[5],
            session_id,
            seq: u32::from_be_bytes([buf[14], buf[15], buf[16], buf[17]]),
            ack: u32::from_be_bytes([buf[18], buf[19], buf[20], buf[21]]),
            sack_mask: u32::from_be_bytes([buf[22], buf[23], buf[24], buf[25]]),
            wnd: u16::from_be_bytes([buf[26], buf[27]]),
        })
    }
}

/// 判断 `UdpSocket::recv_from` 错误是否为可忽略的瞬态错误。
///
/// Windows Winsock 上向任意未监听的候选 UDP 端口发包后收到 ICMP Port Unreachable，
/// 下一次 `recv_from` 会返回 `WSAECONNRESET (10054 / ConnectionReset)`，绝不能因此中断打洞或连接。
fn is_ignorable_udp_err(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    ) || matches!(e.raw_os_error(), Some(10054 | 10040))
}

fn encode_packet(hdr: Header, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    let mut raw = [0u8; HEADER_LEN];
    hdr.encode(&mut raw);
    out.extend_from_slice(&raw);
    out.extend_from_slice(payload);
    out
}

/// 在给定 `UdpSocket` 上向对端候选列表执行双向 UDP NAT 打洞。
///
/// 只要收到带相同 `session_id` 和相反角色的 `PUNCH`、`PUNCH_ACK` 或 `DATA`，即确认洞口已打开。
pub fn punch_udp(
    socket: &UdpSocket,
    session_id: [u8; 8],
    role: PunchRole,
    candidates: &[SocketAddr],
    timeout: Duration,
) -> io::Result<PunchResult> {
    if candidates.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "没有可供打洞的 UDP 候选地址",
        ));
    }
    let want_v6 = socket.local_addr()?.is_ipv6();
    let mut targets: Vec<SocketAddr> = candidates
        .iter()
        .copied()
        .filter(|a| a.is_ipv6() == want_v6 && a.port() != 0)
        .collect();
    if targets.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "没有与本地套接字地址族匹配的 UDP 候选",
        ));
    }
    let punch_pkt = encode_packet(
        Header {
            kind: KIND_PUNCH,
            flags: role as u8,
            session_id,
            seq: 0,
            ack: 0,
            sack_mask: 0,
            wnd: 0,
        },
        &[],
    );
    let ack_pkt = encode_packet(
        Header {
            kind: KIND_PUNCH_ACK,
            flags: role as u8,
            session_id,
            seq: 0,
            ack: 0,
            sack_mask: 0,
            wnd: 0,
        },
        &[],
    );

    let deadline = Instant::now() + timeout;
    let mut last_send = Instant::now()
        .checked_sub(PUNCH_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut peer_seen: Option<SocketAddr> = None;
    let mut acks_sent = 0u32;
    let mut buf = [0u8; MAX_UDP_PACKET];

    while Instant::now() < deadline {
        if last_send.elapsed() >= PUNCH_INTERVAL {
            for t in &targets {
                let _ = socket.send_to(&punch_pkt, t);
            }
            if let Some(peer) = peer_seen {
                let _ = socket.send_to(&ack_pkt, peer);
                acks_sent += 1;
                if acks_sent >= 3 {
                    return Ok(PunchResult {
                        peer,
                        early_packet: None,
                    });
                }
            }
            last_send = Instant::now();
        }

        let rem = deadline.saturating_duration_since(Instant::now());
        socket.set_read_timeout(Some(rem.min(Duration::from_millis(60))))?;
        let (n, src) = match socket.recv_from(&mut buf) {
            Ok(v) => v,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) || is_ignorable_udp_err(&e) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        let Some(hdr) = Header::decode(&buf[..n]) else {
            continue;
        };
        if hdr.session_id != session_id {
            continue;
        }
        match hdr.kind {
            KIND_PUNCH if hdr.flags == role.opposite() => {
                if !targets.contains(&src) {
                    targets.push(src);
                }
                peer_seen = Some(src);
                let _ = socket.send_to(&ack_pkt, src);
                acks_sent += 1;
            }
            KIND_PUNCH_ACK if hdr.flags == role.opposite() => {
                // 回发一次确认，确保对端也立刻结束打洞进入传输阶段。
                let _ = socket.send_to(&ack_pkt, src);
                return Ok(PunchResult {
                    peer: src,
                    early_packet: None,
                });
            }
            KIND_DATA | KIND_ACK | KIND_KEEPALIVE => {
                let _ = socket.send_to(&ack_pkt, src);
                return Ok(PunchResult {
                    peer: src,
                    early_packet: Some(buf[..n].to_vec()),
                });
            }
            _ => {}
        }
    }

    if let Some(peer) = peer_seen {
        Ok(PunchResult {
            peer,
            early_packet: None,
        })
    } else {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "UDP 打洞超时（对端可能位于对称 NAT 或禁用了 UDP）",
        ))
    }
}

struct SentSeg {
    data: Vec<u8>,
    sent_at: Instant,
    retransmits: u32,
    fast_retx_pending: bool,
}

struct State {
    // 发送侧
    send_buf: VecDeque<u8>,
    next_seq: u32,
    in_flight: BTreeMap<u32, SentSeg>,
    peer_wnd: usize,
    cwnd: usize,
    ssthresh: usize,
    cwnd_ack_acc: usize,
    rto: Duration,
    srtt_ms: f64,
    fin_sent: Option<u32>,
    local_closed: bool,

    // 接收侧
    recv_buf: VecDeque<u8>,
    recv_next: u32,
    recv_reorder: BTreeMap<u32, Vec<u8>>,
    peer_fin: Option<u32>,
    peer_eof: bool,
    ack_needed: bool,
    last_rx: Instant,
    last_tx: Instant,

    // 错误与超时
    error: Option<String>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl State {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            send_buf: VecDeque::new(),
            next_seq: 0,
            in_flight: BTreeMap::new(),
            peer_wnd: MAX_IN_FLIGHT,
            cwnd: INITIAL_CWND,
            ssthresh: MAX_IN_FLIGHT,
            cwnd_ack_acc: 0,
            rto: INITIAL_RTO,
            srtt_ms: INITIAL_RTO.as_millis() as f64,
            fin_sent: None,
            local_closed: false,
            recv_buf: VecDeque::new(),
            recv_next: 0,
            recv_reorder: BTreeMap::new(),
            peer_fin: None,
            peer_eof: false,
            ack_needed: false,
            last_rx: now,
            last_tx: now,
            error: None,
            read_timeout: None,
            write_timeout: None,
        }
    }

    fn sack_mask(&self) -> u32 {
        let mut mask = 0u32;
        for bit in 0..32u32 {
            let seq = self.recv_next.wrapping_add(1 + bit);
            if self.recv_reorder.contains_key(&seq) {
                mask |= 1u32 << bit;
            }
        }
        mask
    }

    fn recv_window(&self) -> u16 {
        let used = self.recv_reorder.len() + (self.recv_buf.len() / MAX_SEG);
        MAX_RECV_REORDER
            .saturating_sub(used)
            .clamp(1, MAX_IN_FLIGHT) as u16
    }

    fn effective_window(&self) -> usize {
        self.peer_wnd.min(self.cwnd).clamp(MIN_CWND, MAX_IN_FLIGHT)
    }

    fn on_loss_event(&mut self) {
        self.ssthresh = (self.cwnd / 2).max(MIN_CWND);
        self.cwnd = self.ssthresh;
        self.cwnd_ack_acc = 0;
    }

    fn on_clean_acks(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        if self.cwnd < self.ssthresh {
            // 慢启动：迅速扩展至 BDP 所需窗口。
            self.cwnd = (self.cwnd + count).min(self.ssthresh).min(MAX_IN_FLIGHT);
        } else {
            // 拥塞避免：每完成一个完整 RTT 窗口平滑增加 1 片。
            self.cwnd_ack_acc = self.cwnd_ack_acc.saturating_add(count);
            if self.cwnd_ack_acc >= self.cwnd {
                self.cwnd_ack_acc = 0;
                self.cwnd = (self.cwnd + 1).min(MAX_IN_FLIGHT);
            }
        }
    }

    fn update_rtt(&mut self, sample: Duration) {
        let ms = sample.as_millis().max(1) as f64;
        self.srtt_ms = self.srtt_ms * 0.75 + ms * 0.25;
        let rto_ms = (self.srtt_ms * 2.5).clamp(
            MIN_RTO.as_millis() as f64,
            MAX_RTO.as_millis() as f64,
        ) as u64;
        self.rto = Duration::from_millis(rto_ms);
    }

    fn ingest_packet(&mut self, buf: &[u8], session_id: [u8; 8]) -> bool {
        let Some(hdr) = Header::decode(buf) else {
            return false;
        };
        if hdr.session_id != session_id {
            return false;
        }
        let now = Instant::now();
        self.last_rx = now;
        let payload = &buf[HEADER_LEN..];

        match hdr.kind {
            KIND_DATA => {
                self.process_ack(hdr.ack, hdr.sack_mask, hdr.wnd, now);
                self.accept_data(hdr.seq, payload);
                self.ack_needed = true;
                true
            }
            KIND_ACK => {
                self.process_ack(hdr.ack, hdr.sack_mask, hdr.wnd, now);
                true
            }
            KIND_FIN => {
                self.process_ack(hdr.ack, hdr.sack_mask, hdr.wnd, now);
                self.peer_fin = Some(hdr.seq);
                if self.recv_next == hdr.seq {
                    self.peer_eof = true;
                }
                self.ack_needed = true;
                true
            }
            KIND_KEEPALIVE => {
                self.process_ack(hdr.ack, hdr.sack_mask, hdr.wnd, now);
                self.ack_needed = true;
                true
            }
            KIND_PUNCH | KIND_PUNCH_ACK => {
                // 对端可能还在重发打洞确认包，回一个 ACK 让它切入传输态。
                self.ack_needed = true;
                true
            }
            _ => false,
        }
    }

    fn process_ack(&mut self, ack: u32, sack_mask: u32, wnd: u16, now: Instant) {
        if wnd > 0 {
            self.peer_wnd = usize::from(wnd).min(MAX_IN_FLIGHT);
        }
        let mut acked = Vec::new();
        let mut fast_retransmit_target: Option<u32> = None;
        let sack_ahead_count = sack_mask.count_ones();
        for (&seq, seg) in &self.in_flight {
            let diff = ack.wrapping_sub(seq);
            let cumulatively_acked = diff > 0 && diff < (1u32 << 31);
            let sack_acked = if seq != ack {
                let ahead = seq.wrapping_sub(ack);
                (1..=32).contains(&ahead) && (sack_mask & (1u32 << (ahead - 1))) != 0
            } else {
                false
            };
            if cumulatively_acked || sack_acked {
                if seg.retransmits == 0 {
                    let rtt = now.saturating_duration_since(seg.sent_at);
                    acked.push((seq, Some(rtt)));
                } else {
                    acked.push((seq, None));
                }
            } else if seq == ack && sack_ahead_count >= 3 {
                fast_retransmit_target = Some(seq);
            }
        }
        let acked_clean = acked.len();
        for (seq, rtt) in acked {
            self.in_flight.remove(&seq);
            if let Some(sample) = rtt {
                self.update_rtt(sample);
            }
        }
        if acked_clean > 0 {
            self.on_clean_acks(acked_clean);
        }
        // SACK 显示后续已有 ≥3 包越序到达：立即标记最早未确认分片快速重传，不必傻等完整 RTO。
        if let Some(seq) = fast_retransmit_target
            && let Some(seg) = self.in_flight.get_mut(&seq)
            && !seg.fast_retx_pending
        {
            seg.fast_retx_pending = true;
            self.on_loss_event();
        }
    }

    fn accept_data(&mut self, seq: u32, payload: &[u8]) {
        if payload.len() > MAX_SEG {
            return;
        }
        let ahead = seq.wrapping_sub(self.recv_next);
        if ahead == 0 {
            self.recv_buf.extend(payload);
            self.recv_next = self.recv_next.wrapping_add(1);
            while let Some(next_data) = self.recv_reorder.remove(&self.recv_next) {
                self.recv_buf.extend(next_data);
                self.recv_next = self.recv_next.wrapping_add(1);
            }
            if self.peer_fin == Some(self.recv_next) {
                self.peer_eof = true;
            }
        } else if ahead < (MAX_RECV_REORDER as u32) && self.recv_reorder.len() < MAX_RECV_REORDER {
            self.recv_reorder
                .entry(seq)
                .or_insert_with(|| payload.to_vec());
        }
    }
}

struct Shared {
    state: Mutex<State>,
    rx_cv: Condvar,
    tx_cv: Condvar,
    closed: AtomicBool,
    session_id: [u8; 8],
    peer: SocketAddr,
}

impl Shared {
    fn mark_dead(&self, msg: &str) {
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

fn rx_loop(shared: Arc<Shared>, socket: UdpSocket) {
    let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = [0u8; MAX_UDP_PACKET];
    while !shared.closed.load(Ordering::SeqCst) {
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                if src != shared.peer {
                    continue;
                }
                let notify = if let Ok(mut s) = shared.state.lock() {
                    s.ingest_packet(&buf[..n], shared.session_id)
                } else {
                    break;
                };
                if notify {
                    shared.rx_cv.notify_all();
                    shared.tx_cv.notify_all();
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                let expired = shared
                    .state
                    .lock()
                    .map(|s| s.last_rx.elapsed() >= PEER_DEAD_TIMEOUT)
                    .unwrap_or(true);
                if expired {
                    shared.mark_dead("UDP P2P 连接超时");
                    return;
                }
            }
            Err(e) if is_ignorable_udp_err(&e) => {
                continue;
            }
            Err(e) => {
                if !shared.closed.load(Ordering::SeqCst) {
                    shared.mark_dead(&format!("UDP 读取失败：{e}"));
                }
                return;
            }
        }
    }
}

fn tx_loop(shared: Arc<Shared>, socket: UdpSocket) {
    loop {
        let mut to_send: Vec<Vec<u8>> = Vec::new();
        let mut should_exit = false;
        let mut wait_dur = Duration::from_millis(25);
        {
            let Ok(mut s) = shared.state.lock() else {
                return;
            };
            let now = Instant::now();

            // 1. 重传超时的在途包与 SACK 快速重传包。
            let rto = s.rto;
            let ack = s.recv_next;
            let sack = s.sack_mask();
            let wnd = s.recv_window();
            let mut piggybacked = false;
            let mut had_timeout_retx = false;
            for (&seq, seg) in &mut s.in_flight {
                let backoff = rto.saturating_mul(1u32 << seg.retransmits.min(4));
                let timed_out = now.saturating_duration_since(seg.sent_at) >= backoff;
                if seg.fast_retx_pending || timed_out {
                    seg.fast_retx_pending = false;
                    seg.sent_at = now;
                    seg.retransmits = seg.retransmits.saturating_add(1);
                    if timed_out {
                        had_timeout_retx = true;
                    }
                    let pkt = encode_packet(
                        Header {
                            kind: KIND_DATA,
                            flags: 0,
                            session_id: shared.session_id,
                            seq,
                            ack,
                            sack_mask: sack,
                            wnd,
                        },
                        &seg.data,
                    );
                    to_send.push(pkt);
                    piggybacked = true;
                }
            }
            if had_timeout_retx {
                s.on_loss_event();
            }
            if piggybacked {
                s.ack_needed = false;
            }

            // 2. 在动态 BDP 拥塞窗口与对端接收窗口允许范围内发出新分片。
            let limit = s.effective_window();
            while s.in_flight.len() < limit && !s.send_buf.is_empty() {
                let take = s.send_buf.len().min(MAX_SEG);
                let data: Vec<u8> = s.send_buf.drain(..take).collect();
                let seq = s.next_seq;
                s.next_seq = s.next_seq.wrapping_add(1);
                let pkt = encode_packet(
                    Header {
                        kind: KIND_DATA,
                        flags: 0,
                        session_id: shared.session_id,
                        seq,
                        ack,
                        sack_mask: sack,
                        wnd,
                    },
                    &data,
                );
                s.in_flight.insert(
                    seq,
                    SentSeg {
                        data,
                        sent_at: now,
                        retransmits: 0,
                        fast_retx_pending: false,
                    },
                );
                to_send.push(pkt);
                s.ack_needed = false;
            }
            if !s.in_flight.is_empty() || !s.send_buf.is_empty() {
                wait_dur = Duration::from_millis(5);
            }

            // 3. 若本端已关闭且数据发完，发送 FIN。
            if s.local_closed && s.send_buf.is_empty() && s.fin_sent.is_none() {
                let fin_seq = s.next_seq;
                s.fin_sent = Some(fin_seq);
                let pkt = encode_packet(
                    Header {
                        kind: KIND_FIN,
                        flags: 0,
                        session_id: shared.session_id,
                        seq: fin_seq,
                        ack,
                        sack_mask: sack,
                        wnd,
                    },
                    &[],
                );
                to_send.push(pkt.clone());
                to_send.push(pkt);
                s.ack_needed = false;
            }

            // 4. 独立 ACK 或 NAT 保活。
            if s.ack_needed {
                s.ack_needed = false;
                to_send.push(encode_packet(
                    Header {
                        kind: KIND_ACK,
                        flags: 0,
                        session_id: shared.session_id,
                        seq: 0,
                        ack,
                        sack_mask: sack,
                        wnd,
                    },
                    &[],
                ));
            } else if to_send.is_empty()
                && !s.local_closed
                && now.saturating_duration_since(s.last_tx) >= KEEPALIVE_INTERVAL
            {
                to_send.push(encode_packet(
                    Header {
                        kind: KIND_KEEPALIVE,
                        flags: 0,
                        session_id: shared.session_id,
                        seq: 0,
                        ack,
                        sack_mask: sack,
                        wnd,
                    },
                    &[],
                ));
            }

            if !to_send.is_empty() {
                s.last_tx = now;
            }
            // 发送缓冲有空位时唤醒阻塞中的写方。
            if s.send_buf.len() < MAX_SEND_BUF {
                shared.rx_cv.notify_all();
            }

            if shared.closed.load(Ordering::SeqCst)
                || (s.local_closed && s.send_buf.is_empty() && s.in_flight.is_empty())
            {
                should_exit = true;
            } else if to_send.is_empty() {
                if s.in_flight.is_empty() {
                    wait_dur = Duration::from_millis(200);
                }
                let _ = shared.tx_cv.wait_timeout(s, wait_dur);
            }
        }

        for pkt in to_send {
            if let Err(e) = socket.send_to(&pkt, shared.peer)
                && !shared.closed.load(Ordering::SeqCst)
            {
                shared.mark_dead(&format!("UDP 发送失败：{e}"));
                return;
            }
        }
        if should_exit {
            return;
        }
    }
}

fn read_shared(shared: &Shared, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let start = Instant::now();
    let mut s = shared
        .state
        .lock()
        .map_err(|_| io::Error::other("UDP 内部锁失效"))?;
    loop {
        if !s.recv_buf.is_empty() {
            let n = buf.len().min(s.recv_buf.len());
            for slot in buf.iter_mut().take(n) {
                if let Some(b) = s.recv_buf.pop_front() {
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
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP 读取超时"));
                }
                let rem = limit.saturating_sub(elapsed);
                let (guard, _) = shared
                    .rx_cv
                    .wait_timeout(s, rem)
                    .map_err(|_| io::Error::other("UDP 条件变量失效"))?;
                s = guard;
            }
            None => {
                s = shared
                    .rx_cv
                    .wait(s)
                    .map_err(|_| io::Error::other("UDP 条件变量失效"))?;
            }
        }
    }
}

fn write_shared(shared: &Shared, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let start = Instant::now();
    let mut s = shared
        .state
        .lock()
        .map_err(|_| io::Error::other("UDP 内部锁失效"))?;
    loop {
        if shared.closed.load(Ordering::SeqCst) || s.local_closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "UDP 连接已关闭"));
        }
        if s.send_buf.len() < MAX_SEND_BUF {
            let avail = MAX_SEND_BUF - s.send_buf.len();
            let n = buf.len().min(avail);
            s.send_buf.extend(&buf[..n]);
            drop(s);
            shared.tx_cv.notify_one();
            return Ok(n);
        }
        match s.write_timeout {
            Some(limit) => {
                let elapsed = start.elapsed();
                if elapsed >= limit {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP 写入超时"));
                }
                let rem = limit.saturating_sub(elapsed);
                let (guard, _) = shared
                    .rx_cv
                    .wait_timeout(s, rem)
                    .map_err(|_| io::Error::other("UDP 条件变量失效"))?;
                s = guard;
            }
            None => {
                s = shared
                    .rx_cv
                    .wait(s)
                    .map_err(|_| io::Error::other("UDP 条件变量失效"))?;
            }
        }
    }
}

/// 基于已打通 UDP 套接字的可靠有序双向字节流（实现 [`ByteStream`]）。
pub struct UdpStream {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for UdpStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UdpStream")
            .field("peer", &self.shared.peer)
            .finish_non_exhaustive()
    }
}

impl UdpStream {
    /// 接管已打通的 `UdpSocket` 并启动可靠收发线程。
    pub fn new(
        socket: UdpSocket,
        peer: SocketAddr,
        session_id: [u8; 8],
        early_packet: Option<Vec<u8>>,
    ) -> io::Result<Self> {
        let mut init = State::new();
        if let Some(pkt) = early_packet {
            init.ingest_packet(&pkt, session_id);
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(init),
            rx_cv: Condvar::new(),
            tx_cv: Condvar::new(),
            closed: AtomicBool::new(false),
            session_id,
            peer,
        });
        let rx_sock = socket.try_clone()?;
        let s_rx = shared.clone();
        thread::Builder::new()
            .name("rf-p2p-rx".to_owned())
            .spawn(move || rx_loop(s_rx, rx_sock))?;
        let s_tx = shared.clone();
        thread::Builder::new()
            .name("rf-p2p-tx".to_owned())
            .spawn(move || tx_loop(s_tx, socket))?;
        Ok(Self { shared })
    }
}

impl Read for UdpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read_shared(&self.shared, buf)
    }
}

impl Write for UdpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_shared(&self.shared, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct UdpReader(Arc<Shared>);

impl Read for UdpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read_shared(&self.0, buf)
    }
}

struct UdpWriter(Arc<Shared>);

impl Write for UdpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_shared(&self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct UdpControl(Arc<Shared>);

impl StreamControl for UdpControl {
    fn shutdown(&self) {
        if let Ok(mut s) = self.0.state.lock() {
            s.local_closed = true;
        }
        self.0.tx_cv.notify_all();
        self.0.closed.store(true, Ordering::SeqCst);
        self.0.rx_cv.notify_all();
        self.0.tx_cv.notify_all();
    }

    fn write_close_bytes(&self, data: &[u8]) {
        if !data.is_empty()
            && let Ok(mut s) = self.0.state.lock()
            && !s.local_closed
        {
            s.send_buf.extend(data);
            s.local_closed = true;
            drop(s);
            self.0.tx_cv.notify_all();
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl ByteStream for UdpStream {
    fn peer_addr(&self) -> SocketAddr {
        self.shared.peer
    }

    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        let mut s = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("UDP 内部锁失效"))?;
        s.read_timeout = dur;
        Ok(())
    }

    fn set_write_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        let mut s = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("UDP 内部锁失效"))?;
        s.write_timeout = dur;
        Ok(())
    }

    fn split(self: Box<Self>) -> io::Result<SplitStream> {
        let shared = self.shared.clone();
        Ok((
            Box::new(UdpReader(shared.clone())),
            Box::new(UdpWriter(shared.clone())),
            Arc::new(UdpControl(shared)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ChannelKind, Identity, LinkEvent, PathKind, accept_on_stream, connect_on_stream,
        server_config,
    };

    #[test]
    fn punch_and_tls13_link_over_udp_stream() {
        let sock_a = UdpSocket::bind("127.0.0.1:0").expect("bind a");
        let sock_b = UdpSocket::bind("127.0.0.1:0").expect("bind b");
        let addr_a = sock_a.local_addr().expect("addr a");
        let addr_b = sock_b.local_addr().expect("addr b");
        let sid = *b"12345678";

        let server_id = Identity::generate().expect("server id");
        let client_id = Identity::generate().expect("client id");
        let server_fp = server_id.fingerprint();
        let client_fp = client_id.fingerprint();
        let cfg = server_config(&server_id).expect("cfg");

        let agent_thread = thread::spawn(move || {
            let res = punch_udp(&sock_b, sid, PunchRole::Agent, &[addr_a], Duration::from_secs(3))
                .expect("agent punch");
            assert_eq!(res.peer, addr_a);
            let stream = UdpStream::new(sock_b, res.peer, sid, res.early_packet).expect("stream");
            accept_on_stream(Box::new(stream), cfg, PathKind::P2p, None).expect("accept tls")
        });

        let res = punch_udp(&sock_a, sid, PunchRole::Client, &[addr_b], Duration::from_secs(3))
            .expect("client punch");
        assert_eq!(res.peer, addr_b);
        let stream = UdpStream::new(sock_a, res.peer, sid, res.early_packet).expect("stream");
        let client =
            connect_on_stream(Box::new(stream), &client_id, Some(server_fp), PathKind::P2p, None)
                .expect("connect tls");
        let agent = agent_thread.join().expect("agent join");

        assert_eq!(client.path_kind(), PathKind::P2p);
        assert_eq!(agent.path_kind(), PathKind::P2p);
        assert_eq!(client.peer_fingerprint(), server_fp);
        assert_eq!(agent.peer_fingerprint(), client_fp);
        assert_eq!(client.verification_code(), agent.verification_code());

        // 传输 256 KiB 大帧，验证分段、SACK、顺序重组与完整 TLS 解密。
        let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        agent
            .send(ChannelKind::Video, payload.clone())
            .expect("send video");
        client
            .send(ChannelKind::Control, b"ping-p2p".to_vec())
            .expect("send ctrl");

        let ev_c = client.recv_timeout(Duration::from_secs(5)).expect("recv c");
        assert!(matches!(ev_c, LinkEvent::Frame { kind: ChannelKind::Video, payload: p } if p == payload));
        let ev_a = agent.recv_timeout(Duration::from_secs(5)).expect("recv a");
        assert!(matches!(ev_a, LinkEvent::Frame { kind: ChannelKind::Control, payload: p } if p == b"ping-p2p"));
    }

    #[test]
    fn reorder_and_sack_recovery() {
        let mut s = State::new();
        let sid = *b"abcdefgh";
        // 先乱序收到 seq=2、seq=1，再收到 seq=0，应按 0,1,2 严格顺序重组。
        let p2 = encode_packet(
            Header {
                kind: KIND_DATA,
                flags: 0,
                session_id: sid,
                seq: 2,
                ack: 0,
                sack_mask: 0,
                wnd: 64,
            },
            b"CCC",
        );
        let p1 = encode_packet(
            Header {
                kind: KIND_DATA,
                flags: 0,
                session_id: sid,
                seq: 1,
                ack: 0,
                sack_mask: 0,
                wnd: 64,
            },
            b"BBB",
        );
        let p0 = encode_packet(
            Header {
                kind: KIND_DATA,
                flags: 0,
                session_id: sid,
                seq: 0,
                ack: 0,
                sack_mask: 0,
                wnd: 64,
            },
            b"AAA",
        );
        assert!(s.ingest_packet(&p2, sid));
        assert_eq!(s.recv_next, 0);
        assert_eq!(s.sack_mask(), 0b10); // seq 2 = recv_next + 2 -> bit 1
        assert!(s.ingest_packet(&p1, sid));
        assert_eq!(s.sack_mask(), 0b11); // seq 1 & 2
        assert!(s.recv_buf.is_empty());
        assert!(s.ingest_packet(&p0, sid));
        assert_eq!(s.recv_next, 3);
        assert_eq!(s.sack_mask(), 0);
        let got: Vec<u8> = s.recv_buf.iter().copied().collect();
        assert_eq!(got, b"AAABBBCCC");
    }

    #[test]
    fn ignores_windows_connection_reset_udp_error() {
        assert!(is_ignorable_udp_err(&io::Error::new(
            io::ErrorKind::ConnectionReset,
            "WSAECONNRESET"
        )));
        assert!(is_ignorable_udp_err(&io::Error::from_raw_os_error(10054)));
        assert!(!is_ignorable_udp_err(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    #[test]
    fn p2p_window_scales_beyond_legacy_64_for_high_bdp_and_fast_retransmits() {
        // 验证窗口上限已从 64 片（100ms RTT 下 5.89 Mbps）提升至 512 片（47.1 Mbps）。
        const { assert!(P2P_MAX_IN_FLIGHT >= 512) };
        let bdp_100ms_mbps = (P2P_MAX_IN_FLIGHT * P2P_MAX_SEG * 8) as f64 / 0.1 / 1_000_000.0;
        assert!(
            bdp_100ms_mbps > 45.0,
            "100ms RTT 理论窗口吞吐应远超旧版 5.89 Mbps，实际 {bdp_100ms_mbps:.2} Mbps"
        );

        let mut s = State::new();
        assert_eq!(s.effective_window(), INITIAL_CWND);
        // 慢启动收到无损 ACK 后迅速扩窗超过旧 64 片硬上限。
        s.on_clean_acks(128);
        assert!(
            s.effective_window() >= 192,
            "无损 ACK 后窗口应快速突破 64，实际 {}",
            s.effective_window()
        );
        // 模拟在途 0..4 且对端 SACK 确认了 1,2,3（3 个后继空洞），触发快速重传并乘性减窗。
        let sid = *b"fastretx";
        let now = Instant::now();
        for seq in 0..4u32 {
            s.in_flight.insert(
                seq,
                SentSeg {
                    data: vec![seq as u8; 64],
                    sent_at: now,
                    retransmits: 0,
                    fast_retx_pending: false,
                },
            );
        }
        let ack_pkt = encode_packet(
            Header {
                kind: KIND_ACK,
                flags: 0,
                session_id: sid,
                seq: 0,
                ack: 0,
                sack_mask: 0b111, // seq 1, 2, 3 已到达，seq 0 丢失
                wnd: P2P_MAX_IN_FLIGHT as u16,
            },
            &[],
        );
        let before_cwnd = s.cwnd;
        assert!(s.ingest_packet(&ack_pkt, sid));
        assert!(
            s.in_flight.get(&0).is_some_and(|seg| seg.fast_retx_pending),
            "3 个 SACK 后继确认应立即标记丢包 seq=0 快速重传"
        );
        assert!(s.cwnd < before_cwnd && s.cwnd >= MIN_CWND);
    }
}
