//! 端到端加密多路复用端口转发与反向隧道（运行在 `ChannelKind::Data` 上，魔数 `b"RFTN"`）。
//!
//! 能力：
//! - **正向转发（`-L`）**：把远端设备的本机回环服务（Chrome CDP `9222`、GDB `3333`、
//!   数据库、开发服务、裸机网关等）映射到控制端 `127.0.0.1:<本地端口>`；
//! - **反向隧道（`-R`）**：把控制端本机开发服务（如 `localhost:3000` / Vite `5173`）安全暴露到
//!   远端设备（Windows / Linux / Android / Meta Quest 3）的 `127.0.0.1:<远端端口>`，
//!   无需同网段、无需 `adb reverse`；
//! - **单连接多路复用**：一条 `rf-link` TLS 1.3 连接并发承载最多 64 条独立 TCP 流，
//!   完美支持 HTTP Keep-Alive、Chrome DevTools WebSocket 与多客户端并发调试。
//!
//! 安全不变量：
//! - 目标主机默认严格限定本机回环（`127.0.0.1` / `::1` / `localhost`），绝不将普通被控端变成内网跳板；
//! - 仅当被控端确认连接为同账号本人设备（`same_account`）或显式授权时启用；
//! - `TunnelHub` 丢弃或连接断开时立即关闭全部监听端口与转发套接字。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rf_link::{ChannelKind, Link};

use crate::ssh_tunnel::LoopbackAddr;

const MAGIC: &[u8; 4] = b"RFTN";
const OP_OPEN: u8 = 1;
const OP_OPEN_OK: u8 = 2;
const OP_OPEN_ERR: u8 = 3;
const OP_DATA: u8 = 4;
const OP_EOF: u8 = 5;
const OP_CLOSE: u8 = 6;
const OP_REVERSE_BIND: u8 = 7;
const OP_REVERSE_BOUND: u8 = 8;
const OP_REVERSE_ERR: u8 = 9;
const OP_REVERSE_OPEN: u8 = 10;
const OP_REVERSE_UNBIND: u8 = 11;

/// 单帧隧道数据分块大小（远小于 `ChannelKind::Data` 1 MiB 上限）。
pub const TUNNEL_CHUNK_BYTES: usize = 32 * 1024;
const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_STREAMS: usize = 64;
const MAX_LISTENERS: usize = 16;
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// `RFTN` 协议消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelMsg {
    /// 请求对端打开到 `host:port` 的本地 TCP 连接。
    Open {
        /// 本连接内唯一的流编号。
        stream_id: u32,
        /// 目标端口（> 0）。
        port: u16,
        /// 目标主机（默认仅允许回环）。
        host: String,
    },
    /// 对端已成功建立本地 TCP 连接。
    OpenOk {
        /// 流编号。
        stream_id: u32,
    },
    /// 对端建立本地 TCP 连接失败或被安全策略拒绝。
    OpenErr {
        /// 流编号。
        stream_id: u32,
        /// 错误说明。
        error: String,
    },
    /// 隧道数据块。
    Data {
        /// 流编号。
        stream_id: u32,
        /// 载荷字节。
        data: Vec<u8>,
    },
    /// 半关闭写端（EOF）。
    Eof {
        /// 流编号。
        stream_id: u32,
    },
    /// 立即关闭并移除流。
    Close {
        /// 流编号。
        stream_id: u32,
    },
    /// 请求对端在其回环网卡绑定 `127.0.0.1:<remote_port>`（0 表示自动分配端口）。
    ReverseBind {
        /// 反向监听标识。
        bind_id: u32,
        /// 期望远端端口（0 表示自动选择）。
        remote_port: u16,
    },
    /// 远端反向监听绑定成功。
    ReverseBound {
        /// 反向监听标识。
        bind_id: u32,
        /// 实际绑定的远端端口。
        bound_port: u16,
    },
    /// 远端反向监听绑定失败。
    ReverseErr {
        /// 反向监听标识。
        bind_id: u32,
        /// 错误原因。
        error: String,
    },
    /// 远端反向监听收到新连接，通知发起方建立对应 `stream_id` 并拨号本地目标。
    ReverseOpen {
        /// 反向监听标识。
        bind_id: u32,
        /// 分配的流编号。
        stream_id: u32,
    },
    /// 撤销远端反向监听。
    ReverseUnbind {
        /// 反向监听标识。
        bind_id: u32,
    },
}

/// 判断数据通道载荷是否属于 `RFTN` 加密隧道协议。
pub fn is_tunnel_message(payload: &[u8]) -> bool {
    payload.starts_with(MAGIC)
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let len = b.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&b[..usize::from(len)]);
}

fn read_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let lb = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    let len = usize::from(u16::from_be_bytes([lb[0], lb[1]]));
    let raw = buf.get(*pos..*pos + len)?;
    *pos += len;
    std::str::from_utf8(raw).ok()
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let b = buf.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    let b = buf.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

/// 编码一条 `RFTN` 隧道消息。
pub fn encode_tunnel(msg: &TunnelMsg) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(MAGIC);
    match msg {
        TunnelMsg::Open {
            stream_id,
            port,
            host,
        } => {
            out.push(OP_OPEN);
            out.extend_from_slice(&stream_id.to_be_bytes());
            out.extend_from_slice(&port.to_be_bytes());
            push_str(&mut out, host);
        }
        TunnelMsg::OpenOk { stream_id } => {
            out.push(OP_OPEN_OK);
            out.extend_from_slice(&stream_id.to_be_bytes());
        }
        TunnelMsg::OpenErr { stream_id, error } => {
            out.push(OP_OPEN_ERR);
            out.extend_from_slice(&stream_id.to_be_bytes());
            push_str(&mut out, error);
        }
        TunnelMsg::Data { stream_id, data } => {
            out.push(OP_DATA);
            out.extend_from_slice(&stream_id.to_be_bytes());
            let take = data.len().min(TUNNEL_CHUNK_BYTES);
            out.extend_from_slice(&data[..take]);
        }
        TunnelMsg::Eof { stream_id } => {
            out.push(OP_EOF);
            out.extend_from_slice(&stream_id.to_be_bytes());
        }
        TunnelMsg::Close { stream_id } => {
            out.push(OP_CLOSE);
            out.extend_from_slice(&stream_id.to_be_bytes());
        }
        TunnelMsg::ReverseBind {
            bind_id,
            remote_port,
        } => {
            out.push(OP_REVERSE_BIND);
            out.extend_from_slice(&bind_id.to_be_bytes());
            out.extend_from_slice(&remote_port.to_be_bytes());
        }
        TunnelMsg::ReverseBound {
            bind_id,
            bound_port,
        } => {
            out.push(OP_REVERSE_BOUND);
            out.extend_from_slice(&bind_id.to_be_bytes());
            out.extend_from_slice(&bound_port.to_be_bytes());
        }
        TunnelMsg::ReverseErr { bind_id, error } => {
            out.push(OP_REVERSE_ERR);
            out.extend_from_slice(&bind_id.to_be_bytes());
            push_str(&mut out, error);
        }
        TunnelMsg::ReverseOpen { bind_id, stream_id } => {
            out.push(OP_REVERSE_OPEN);
            out.extend_from_slice(&bind_id.to_be_bytes());
            out.extend_from_slice(&stream_id.to_be_bytes());
        }
        TunnelMsg::ReverseUnbind { bind_id } => {
            out.push(OP_REVERSE_UNBIND);
            out.extend_from_slice(&bind_id.to_be_bytes());
        }
    }
    out
}

/// 解码一条 `RFTN` 隧道消息。
pub fn decode_tunnel(payload: &[u8]) -> Option<TunnelMsg> {
    if payload.len() > MAX_FRAME_BYTES {
        return None;
    }
    let rest = payload.strip_prefix(MAGIC.as_slice())?;
    let (&op, body) = rest.split_first()?;
    let mut pos = 0;
    let id = read_u32(body, &mut pos)?;
    match op {
        OP_OPEN => {
            let port = read_u16(body, &mut pos)?;
            let host = read_str(body, &mut pos)?.to_owned();
            Some(TunnelMsg::Open {
                stream_id: id,
                port,
                host,
            })
        }
        OP_OPEN_OK => Some(TunnelMsg::OpenOk { stream_id: id }),
        OP_OPEN_ERR => {
            let error = read_str(body, &mut pos)?.to_owned();
            Some(TunnelMsg::OpenErr {
                stream_id: id,
                error,
            })
        }
        OP_DATA => Some(TunnelMsg::Data {
            stream_id: id,
            data: body.get(pos..)?.to_vec(),
        }),
        OP_EOF => Some(TunnelMsg::Eof { stream_id: id }),
        OP_CLOSE => Some(TunnelMsg::Close { stream_id: id }),
        OP_REVERSE_BIND => {
            let remote_port = read_u16(body, &mut pos)?;
            Some(TunnelMsg::ReverseBind {
                bind_id: id,
                remote_port,
            })
        }
        OP_REVERSE_BOUND => {
            let bound_port = read_u16(body, &mut pos)?;
            Some(TunnelMsg::ReverseBound {
                bind_id: id,
                bound_port,
            })
        }
        OP_REVERSE_ERR => {
            let error = read_str(body, &mut pos)?.to_owned();
            Some(TunnelMsg::ReverseErr { bind_id: id, error })
        }
        OP_REVERSE_OPEN => {
            let stream_id = read_u32(body, &mut pos)?;
            Some(TunnelMsg::ReverseOpen {
                bind_id: id,
                stream_id,
            })
        }
        OP_REVERSE_UNBIND => Some(TunnelMsg::ReverseUnbind { bind_id: id }),
        _ => None,
    }
}

/// 活跃正向隧道描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSpec {
    /// 本地转发标识。
    pub id: u32,
    /// 本地监听地址（客户端连接此地址）。
    pub local_addr: SocketAddr,
    /// 远端目标主机。
    pub remote_host: String,
    /// 远端目标端口。
    pub remote_port: u16,
}

/// 活跃反向隧道描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSpec {
    /// 反向监听标识。
    pub bind_id: u32,
    /// 远端绑定的监听端口。
    pub remote_port: u16,
    /// 本地转发目标地址。
    pub local_target: SocketAddr,
}

struct StreamEntry {
    writer: TcpStream,
    stop: Arc<AtomicBool>,
    local_eof: bool,
    remote_eof: bool,
}

struct LocalForwardEntry {
    spec: ForwardSpec,
    stop: Arc<AtomicBool>,
}

struct LocalReverseClientEntry {
    spec: ReverseSpec,
}

struct RemoteReverseListenerEntry {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

struct PendingOpen {
    done: bool,
    result: Result<(), String>,
}

struct PendingBind {
    done: bool,
    result: Result<u16, String>,
}

struct TunnelState {
    streams: HashMap<u32, StreamEntry>,
    forwards: HashMap<u32, LocalForwardEntry>,
    reverse_clients: HashMap<u32, LocalReverseClientEntry>,
    reverse_listeners: HashMap<u32, RemoteReverseListenerEntry>,
    pending_opens: HashMap<u32, Arc<(Mutex<PendingOpen>, Condvar)>>,
    pending_binds: HashMap<u32, Arc<(Mutex<PendingBind>, Condvar)>>,
}

/// 单连接多路复用加密隧道中枢（控制端与被控端对称共用）。
pub struct TunnelHub {
    link: Arc<Link>,
    allow_non_loopback: bool,
    next_id: AtomicU32,
    closed: AtomicBool,
    state: Arc<Mutex<TunnelState>>,
}

impl std::fmt::Debug for TunnelHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (s, fw, rc, rl) = self
            .state
            .lock()
            .map(|g| {
                (
                    g.streams.len(),
                    g.forwards.len(),
                    g.reverse_clients.len(),
                    g.reverse_listeners.len(),
                )
            })
            .unwrap_or((0, 0, 0, 0));
        f.debug_struct("TunnelHub")
            .field("streams", &s)
            .field("forwards", &fw)
            .field("reverse_clients", &rc)
            .field("reverse_listeners", &rl)
            .finish_non_exhaustive()
    }
}

fn resolve_target_addr(
    host: &str,
    port: u16,
    allow_non_loopback: bool,
) -> Result<SocketAddr, String> {
    if port == 0 {
        return Err("目标端口不能为 0".to_owned());
    }
    let h = host.trim();
    if h.is_empty() || h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    if h == "::1" || h == "[::1]" {
        return Ok(SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            port,
        ));
    }
    let ip = h
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .map_err(|_| format!("无效的目标地址：{host}"))?;
    if !ip.is_loopback() && !allow_non_loopback {
        return Err(format!(
            "安全策略拒绝非回环转发目标 {ip}:{port}（仅允许 127.0.0.1 / ::1）"
        ));
    }
    Ok(SocketAddr::new(ip, port))
}

impl TunnelHub {
    /// 创建默认严格限制为回环目标的隧道中枢。
    pub fn new(link: Arc<Link>) -> Self {
        Self::with_policy(link, false)
    }

    /// 创建指定策略的隧道中枢（`allow_non_loopback = false` 为安全默认）。
    pub fn with_policy(link: Arc<Link>, allow_non_loopback: bool) -> Self {
        Self {
            link,
            allow_non_loopback,
            // 区分高位掩码降低双向同时分配 stream_id 碰撞概率（控制端从 1 起，反向从 0x8000_0001 起）。
            next_id: AtomicU32::new(1),
            closed: AtomicBool::new(false),
            state: Arc::new(Mutex::new(TunnelState {
                streams: HashMap::new(),
                forwards: HashMap::new(),
                reverse_clients: HashMap::new(),
                reverse_listeners: HashMap::new(),
                pending_opens: HashMap::new(),
                pending_binds: HashMap::new(),
            })),
        }
    }

    fn alloc_id(&self, high_bit: bool) -> u32 {
        let base = self.next_id.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF;
        let id = if base == 0 { 1 } else { base };
        if high_bit { id | 0x8000_0000 } else { id }
    }

    fn send_msg(&self, msg: &TunnelMsg) {
        let _ = self.link.send(ChannelKind::Data, encode_tunnel(msg));
    }

    fn spawn_tcp_reader(
        stream_id: u32,
        mut reader: TcpStream,
        link: Arc<Link>,
        stop: Arc<AtomicBool>,
        state: Arc<Mutex<TunnelState>>,
    ) {
        let _ = thread::Builder::new()
            .name(format!("rf-tun-rd-{stream_id}"))
            .spawn(move || {
                let mut buf = vec![0u8; TUNNEL_CHUNK_BYTES];
                while !stop.load(Ordering::Acquire) {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::Eof { stream_id }),
                            );
                            if let Ok(mut g) = state.lock() {
                                let remove = g.streams.get_mut(&stream_id).is_some_and(|e| {
                                    e.local_eof = true;
                                    e.remote_eof
                                });
                                if remove {
                                    g.streams.remove(&stream_id);
                                }
                            }
                            return;
                        }
                        Ok(n) => {
                            if link
                                .send(
                                    ChannelKind::Data,
                                    encode_tunnel(&TunnelMsg::Data {
                                        stream_id,
                                        data: buf[..n].to_vec(),
                                    }),
                                )
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::Close { stream_id }),
                            );
                            break;
                        }
                    }
                }
                if let Ok(mut g) = state.lock() {
                    g.streams.remove(&stream_id);
                }
            });
    }

    /// 处理从 `ChannelKind::Data` 收到的 `RFTN` 消息。
    pub fn on_message(&self, msg: TunnelMsg) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        match msg {
            TunnelMsg::Open {
                stream_id,
                port,
                host,
            } => {
                let target = match resolve_target_addr(&host, port, self.allow_non_loopback) {
                    Ok(a) => a,
                    Err(e) => {
                        self.send_msg(&TunnelMsg::OpenErr {
                            stream_id,
                            error: e,
                        });
                        return;
                    }
                };
                if let Ok(g) = self.state.lock()
                    && g.streams.len() >= MAX_STREAMS
                {
                    self.send_msg(&TunnelMsg::OpenErr {
                        stream_id,
                        error: "已达到单连接最大并发隧道流数量上限".to_owned(),
                    });
                    return;
                }
                let link = self.link.clone();
                let state = self.state.clone();
                let _ = thread::Builder::new()
                    .name(format!("rf-tun-dial-{stream_id}"))
                    .spawn(move || match TcpStream::connect_timeout(&target, DIAL_TIMEOUT) {
                        Ok(tcp) => {
                            let _ = tcp.set_nodelay(true);
                            let Ok(reader) = tcp.try_clone() else {
                                let _ = link.send(
                                    ChannelKind::Data,
                                    encode_tunnel(&TunnelMsg::OpenErr {
                                        stream_id,
                                        error: "无法克隆 TCP 句柄".to_owned(),
                                    }),
                                );
                                return;
                            };
                            let stop = Arc::new(AtomicBool::new(false));
                            if let Ok(mut g) = state.lock() {
                                g.streams.insert(
                                    stream_id,
                                    StreamEntry {
                                        writer: tcp,
                                        stop: stop.clone(),
                                        local_eof: false,
                                        remote_eof: false,
                                    },
                                );
                            }
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::OpenOk { stream_id }),
                            );
                            Self::spawn_tcp_reader(stream_id, reader, link, stop, state);
                        }
                        Err(e) => {
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::OpenErr {
                                    stream_id,
                                    error: format!("连接 {target} 失败：{e}"),
                                }),
                            );
                        }
                    });
            }
            TunnelMsg::OpenOk { stream_id } => {
                if let Ok(mut g) = self.state.lock()
                    && let Some(waiter) = g.pending_opens.remove(&stream_id)
                {
                    let (lock, cv) = &*waiter;
                    if let Ok(mut p) = lock.lock() {
                        p.done = true;
                        p.result = Ok(());
                        cv.notify_all();
                    }
                }
            }
            TunnelMsg::OpenErr { stream_id, error } => {
                if let Ok(mut g) = self.state.lock() {
                    if let Some(waiter) = g.pending_opens.remove(&stream_id) {
                        let (lock, cv) = &*waiter;
                        if let Ok(mut p) = lock.lock() {
                            p.done = true;
                            p.result = Err(error);
                            cv.notify_all();
                        }
                    }
                    if let Some(entry) = g.streams.remove(&stream_id) {
                        entry.stop.store(true, Ordering::Release);
                        let _ = entry.writer.shutdown(Shutdown::Both);
                    }
                }
            }
            TunnelMsg::Data { stream_id, data } => {
                let mut writer_clone = None;
                if let Ok(g) = self.state.lock()
                    && let Some(entry) = g.streams.get(&stream_id)
                {
                    writer_clone = entry.writer.try_clone().ok();
                }
                if let Some(mut w) = writer_clone
                    && w.write_all(&data).is_err()
                {
                    self.close_stream_local(stream_id);
                    self.send_msg(&TunnelMsg::Close { stream_id });
                }
            }
            TunnelMsg::Eof { stream_id } => {
                if let Ok(mut g) = self.state.lock() {
                    let remove = g.streams.get_mut(&stream_id).is_some_and(|entry| {
                        let _ = entry.writer.shutdown(Shutdown::Write);
                        entry.remote_eof = true;
                        entry.local_eof
                    });
                    if remove {
                        g.streams.remove(&stream_id);
                    }
                }
            }
            TunnelMsg::Close { stream_id } => {
                self.close_stream_local(stream_id);
            }
            TunnelMsg::ReverseBind {
                bind_id,
                remote_port,
            } => {
                if let Ok(g) = self.state.lock()
                    && g.reverse_listeners.len() >= MAX_LISTENERS
                {
                    self.send_msg(&TunnelMsg::ReverseErr {
                        bind_id,
                        error: "反向隧道监听数已达上限".to_owned(),
                    });
                    return;
                }
                let bind_addr = SocketAddr::from(([127, 0, 0, 1], remote_port));
                let listener = match TcpListener::bind(bind_addr) {
                    Ok(l) => l,
                    Err(e) => {
                        self.send_msg(&TunnelMsg::ReverseErr {
                            bind_id,
                            error: format!("远端绑定 {bind_addr} 失败：{e}"),
                        });
                        return;
                    }
                };
                let Ok(actual_addr) = listener.local_addr() else {
                    self.send_msg(&TunnelMsg::ReverseErr {
                        bind_id,
                        error: "无法获取远端绑定端口".to_owned(),
                    });
                    return;
                };
                let stop = Arc::new(AtomicBool::new(false));
                if let Ok(mut g) = self.state.lock() {
                    g.reverse_listeners.insert(
                        bind_id,
                        RemoteReverseListenerEntry {
                            local_addr: actual_addr,
                            stop: stop.clone(),
                        },
                    );
                }
                self.send_msg(&TunnelMsg::ReverseBound {
                    bind_id,
                    bound_port: actual_addr.port(),
                });

                let link = self.link.clone();
                let state = self.state.clone();
                let next_rev_stream = Arc::new(AtomicU32::new(1));
                let _ = thread::Builder::new()
                    .name(format!("rf-rev-listen-{bind_id}"))
                    .spawn(move || {
                        for incoming in listener.incoming() {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            let Ok(tcp) = incoming else {
                                continue;
                            };
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = tcp.set_nodelay(true);
                            let Ok(reader) = tcp.try_clone() else {
                                continue;
                            };
                            let stream_id = 0x8000_0000
                                | (next_rev_stream.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF);
                            let s_stop = Arc::new(AtomicBool::new(false));
                            let waiter = Arc::new((
                                Mutex::new(PendingOpen {
                                    done: false,
                                    result: Err("反向连接超时".to_owned()),
                                }),
                                Condvar::new(),
                            ));
                            if let Ok(mut g) = state.lock() {
                                if g.streams.len() >= MAX_STREAMS {
                                    continue;
                                }
                                g.pending_opens.insert(stream_id, waiter.clone());
                                g.streams.insert(
                                    stream_id,
                                    StreamEntry {
                                        writer: tcp,
                                        stop: s_stop.clone(),
                                        local_eof: false,
                                        remote_eof: false,
                                    },
                                );
                            }
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::ReverseOpen { bind_id, stream_id }),
                            );
                            let link_c = link.clone();
                            let state_c = state.clone();
                            let _ = thread::Builder::new()
                                .name(format!("rf-rev-wait-{stream_id}"))
                                .spawn(move || {
                                    let (lock, cv) = &*waiter;
                                    let ok = if let Ok(mut p) = lock.lock() {
                                        let deadline = Instant::now() + DIAL_TIMEOUT;
                                        while !p.done {
                                            let remain =
                                                deadline.saturating_duration_since(Instant::now());
                                            if remain.is_zero() {
                                                break;
                                            }
                                            match cv.wait_timeout(p, remain) {
                                                Ok((guard, _)) => p = guard,
                                                Err(poisoned) => {
                                                    p = poisoned.into_inner().0;
                                                    break;
                                                }
                                            }
                                        }
                                        p.done && p.result.is_ok()
                                    } else {
                                        false
                                    };
                                    if ok {
                                        Self::spawn_tcp_reader(
                                            stream_id, reader, link_c, s_stop, state_c,
                                        );
                                    } else if let Ok(mut g) = state_c.lock() {
                                        g.pending_opens.remove(&stream_id);
                                        if let Some(entry) = g.streams.remove(&stream_id) {
                                            entry.stop.store(true, Ordering::Release);
                                            let _ = entry.writer.shutdown(Shutdown::Both);
                                        }
                                    }
                                });
                        }
                    });
            }
            TunnelMsg::ReverseBound {
                bind_id,
                bound_port,
            } => {
                if let Ok(mut g) = self.state.lock()
                    && let Some(waiter) = g.pending_binds.remove(&bind_id)
                {
                    let (lock, cv) = &*waiter;
                    if let Ok(mut p) = lock.lock() {
                        p.done = true;
                        p.result = Ok(bound_port);
                        cv.notify_all();
                    }
                }
            }
            TunnelMsg::ReverseErr { bind_id, error } => {
                if let Ok(mut g) = self.state.lock()
                    && let Some(waiter) = g.pending_binds.remove(&bind_id)
                {
                    let (lock, cv) = &*waiter;
                    if let Ok(mut p) = lock.lock() {
                        p.done = true;
                        p.result = Err(error);
                        cv.notify_all();
                    }
                }
            }
            TunnelMsg::ReverseOpen { bind_id, stream_id } => {
                let target = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|g| g.reverse_clients.get(&bind_id).map(|e| e.spec.local_target));
                let Some(target) = target else {
                    self.send_msg(&TunnelMsg::Close { stream_id });
                    return;
                };
                let link = self.link.clone();
                let state = self.state.clone();
                let _ = thread::Builder::new()
                    .name(format!("rf-rev-dial-{stream_id}"))
                    .spawn(move || match TcpStream::connect_timeout(&target, DIAL_TIMEOUT) {
                        Ok(tcp) => {
                            let _ = tcp.set_nodelay(true);
                            let Ok(reader) = tcp.try_clone() else {
                                let _ = link.send(
                                    ChannelKind::Data,
                                    encode_tunnel(&TunnelMsg::Close { stream_id }),
                                );
                                return;
                            };
                            let stop = Arc::new(AtomicBool::new(false));
                            if let Ok(mut g) = state.lock() {
                                g.streams.insert(
                                    stream_id,
                                    StreamEntry {
                                        writer: tcp,
                                        stop: stop.clone(),
                                        local_eof: false,
                                        remote_eof: false,
                                    },
                                );
                            }
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::OpenOk { stream_id }),
                            );
                            Self::spawn_tcp_reader(stream_id, reader, link, stop, state);
                        }
                        Err(e) => {
                            let _ = link.send(
                                ChannelKind::Data,
                                encode_tunnel(&TunnelMsg::OpenErr {
                                    stream_id,
                                    error: format!("本地目标连接失败：{e}"),
                                }),
                            );
                        }
                    });
            }
            TunnelMsg::ReverseUnbind { bind_id } => {
                if let Ok(mut g) = self.state.lock()
                    && let Some(entry) = g.reverse_listeners.remove(&bind_id)
                {
                    entry.stop.store(true, Ordering::Release);
                    let _ = TcpStream::connect_timeout(&entry.local_addr, Duration::from_millis(80));
                }
            }
        }
    }

    fn close_stream_local(&self, stream_id: u32) {
        if let Ok(mut g) = self.state.lock()
            && let Some(entry) = g.streams.remove(&stream_id)
        {
            entry.stop.store(true, Ordering::Release);
            let _ = entry.writer.shutdown(Shutdown::Both);
        }
    }

    /// 打开正向加密端口转发：本地绑定 `local_bind`（如 `127.0.0.1:0`），把流量转发到远端 `remote_host:remote_port`。
    pub fn open_forward(
        &self,
        local_bind: SocketAddr,
        remote_host: impl Into<String>,
        remote_port: u16,
    ) -> Result<ForwardSpec, String> {
        if remote_port == 0 {
            return Err("远端目标端口不能为 0".to_owned());
        }
        let remote_host = remote_host.into();
        let listener = TcpListener::bind(local_bind)
            .map_err(|e| format!("无法绑定本地转发端口 {local_bind}：{e}"))?;
        let actual_addr = listener
            .local_addr()
            .map_err(|e| format!("无法获取本地转发端口：{e}"))?;
        let id = self.alloc_id(false);
        let spec = ForwardSpec {
            id,
            local_addr: actual_addr,
            remote_host: remote_host.clone(),
            remote_port,
        };
        let stop = Arc::new(AtomicBool::new(false));
        if let Ok(mut g) = self.state.lock() {
            if g.forwards.len() >= MAX_LISTENERS {
                return Err("正向转发监听数已达上限".to_owned());
            }
            g.forwards.insert(
                id,
                LocalForwardEntry {
                    spec: spec.clone(),
                    stop: stop.clone(),
                },
            );
        }

        let link = self.link.clone();
        let state = self.state.clone();
        let next_stream = Arc::new(AtomicU32::new(id.saturating_mul(1000).max(1)));
        let _ = thread::Builder::new()
            .name(format!("rf-fwd-listen-{id}"))
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(tcp) = incoming else {
                        continue;
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = tcp.set_nodelay(true);
                    let Ok(reader) = tcp.try_clone() else {
                        continue;
                    };
                    let stream_id = next_stream.fetch_add(1, Ordering::Relaxed) & 0x7FFF_FFFF;
                    let s_stop = Arc::new(AtomicBool::new(false));
                    let waiter = Arc::new((
                        Mutex::new(PendingOpen {
                            done: false,
                            result: Err("超时".to_owned()),
                        }),
                        Condvar::new(),
                    ));
                    if let Ok(mut g) = state.lock() {
                        if g.streams.len() >= MAX_STREAMS {
                            continue;
                        }
                        g.pending_opens.insert(stream_id, waiter.clone());
                        g.streams.insert(
                            stream_id,
                            StreamEntry {
                                writer: tcp,
                                stop: s_stop.clone(),
                                local_eof: false,
                                remote_eof: false,
                            },
                        );
                    }
                    let _ = link.send(
                        ChannelKind::Data,
                        encode_tunnel(&TunnelMsg::Open {
                            stream_id,
                            port: remote_port,
                            host: remote_host.clone(),
                        }),
                    );

                    // 在独立线程等待对端 OpenOk，避免阻塞 listener 接受并发连接。
                    let link_c = link.clone();
                    let state_c = state.clone();
                    let _ = thread::Builder::new()
                        .name(format!("rf-fwd-wait-{stream_id}"))
                        .spawn(move || {
                            let (lock, cv) = &*waiter;
                            let ok = if let Ok(mut p) = lock.lock() {
                                let deadline = Instant::now() + DIAL_TIMEOUT;
                                while !p.done {
                                    let remain = deadline.saturating_duration_since(Instant::now());
                                    if remain.is_zero() {
                                        break;
                                    }
                                    match cv.wait_timeout(p, remain) {
                                        Ok((guard, _)) => p = guard,
                                        Err(poisoned) => {
                                            p = poisoned.into_inner().0;
                                            break;
                                        }
                                    }
                                }
                                p.done && p.result.is_ok()
                            } else {
                                false
                            };
                            if ok {
                                Self::spawn_tcp_reader(stream_id, reader, link_c, s_stop, state_c);
                            } else if let Ok(mut g) = state_c.lock() {
                                g.pending_opens.remove(&stream_id);
                                if let Some(entry) = g.streams.remove(&stream_id) {
                                    entry.stop.store(true, Ordering::Release);
                                    let _ = entry.writer.shutdown(Shutdown::Both);
                                }
                            }
                        });
                }
            });
        Ok(spec)
    }

    /// 打开反向加密隧道：在远端绑定 `127.0.0.1:<remote_port>`（0 表示远端自动分配），把远端连接转发回本机 `local_target`。
    pub fn open_reverse(
        &self,
        remote_port: u16,
        local_target: LoopbackAddr,
        timeout: Duration,
    ) -> Result<ReverseSpec, String> {
        let bind_id = self.alloc_id(false);
        let waiter = Arc::new((
            Mutex::new(PendingBind {
                done: false,
                result: Err("等待远端反向绑定超时".to_owned()),
            }),
            Condvar::new(),
        ));
        if let Ok(mut g) = self.state.lock() {
            g.pending_binds.insert(bind_id, waiter.clone());
        }
        self.send_msg(&TunnelMsg::ReverseBind {
            bind_id,
            remote_port,
        });

        let (lock, cv) = &*waiter;
        let bound_port = {
            let mut p = lock
                .lock()
                .map_err(|_| "内部锁失效".to_owned())?;
            let deadline = Instant::now() + timeout;
            while !p.done {
                let remain = deadline.saturating_duration_since(Instant::now());
                if remain.is_zero() {
                    break;
                }
                match cv.wait_timeout(p, remain) {
                    Ok((guard, _)) => p = guard,
                    Err(poisoned) => {
                        p = poisoned.into_inner().0;
                        break;
                    }
                }
            }
            p.result.clone()?
        };

        let spec = ReverseSpec {
            bind_id,
            remote_port: bound_port,
            local_target: local_target.socket_addr(),
        };
        if let Ok(mut g) = self.state.lock() {
            g.reverse_clients
                .insert(bind_id, LocalReverseClientEntry { spec: spec.clone() });
        }
        Ok(spec)
    }

    /// 关闭指定正向转发。
    pub fn close_forward(&self, id: u32) -> bool {
        if let Ok(mut g) = self.state.lock()
            && let Some(entry) = g.forwards.remove(&id)
        {
            entry.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect_timeout(&entry.spec.local_addr, Duration::from_millis(80));
            return true;
        }
        false
    }

    /// 关闭指定反向隧道。
    pub fn close_reverse(&self, bind_id: u32) -> bool {
        let removed = self
            .state
            .lock()
            .ok()
            .and_then(|mut g| g.reverse_clients.remove(&bind_id))
            .is_some();
        if removed {
            self.send_msg(&TunnelMsg::ReverseUnbind { bind_id });
        }
        removed
    }

    /// 列举当前活跃正向与反向隧道。
    pub fn list(&self) -> (Vec<ForwardSpec>, Vec<ReverseSpec>) {
        self.state
            .lock()
            .map(|g| {
                let f = g.forwards.values().map(|e| e.spec.clone()).collect();
                let r = g.reverse_clients.values().map(|e| e.spec.clone()).collect();
                (f, r)
            })
            .unwrap_or_default()
    }

    /// 立即关闭全部监听端口与活跃流。
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut g) = self.state.lock() {
            for (_, f) in g.forwards.drain() {
                f.stop.store(true, Ordering::Release);
                let _ = TcpStream::connect_timeout(&f.spec.local_addr, Duration::from_millis(50));
            }
            for (_, rl) in g.reverse_listeners.drain() {
                rl.stop.store(true, Ordering::Release);
                let _ = TcpStream::connect_timeout(&rl.local_addr, Duration::from_millis(50));
            }
            for (_, s) in g.streams.drain() {
                s.stop.store(true, Ordering::Release);
                let _ = s.writer.shutdown(Shutdown::Both);
            }
            for (_, w) in g.pending_opens.drain() {
                if let Ok(mut p) = w.0.lock() {
                    p.done = true;
                    p.result = Err("隧道已关闭".to_owned());
                    w.1.notify_all();
                }
            }
            for (_, w) in g.pending_binds.drain() {
                if let Ok(mut p) = w.0.lock() {
                    p.done = true;
                    p.result = Err("隧道已关闭".to_owned());
                    w.1.notify_all();
                }
            }
            g.reverse_clients.clear();
        }
    }
}

impl Drop for TunnelHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use rf_link::{Identity, LinkEvent, Listener, connect};

    fn link_pair() -> (Arc<Link>, Arc<Link>) {
        let s_id = Identity::generate().unwrap();
        let c_id = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &s_id).unwrap();
        let addr = listener.local_addr().unwrap();
        let fp = s_id.fingerprint();
        let t = thread::spawn(move || listener.accept(None).unwrap());
        let client = connect(&addr.to_string(), &c_id, Some(fp), None).unwrap();
        let server = t.join().unwrap();
        (Arc::new(client), Arc::new(server))
    }

    fn spawn_pump(link: Arc<Link>, hub: Arc<TunnelHub>, stop: Arc<AtomicBool>) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match link.recv_timeout(Duration::from_millis(20)) {
                    Some(LinkEvent::Frame {
                        kind: ChannelKind::Data,
                        payload,
                    }) if is_tunnel_message(&payload) => {
                        if let Some(msg) = decode_tunnel(&payload) {
                            hub.on_message(msg);
                        }
                    }
                    Some(LinkEvent::Closed(_)) => break,
                    _ => {}
                }
            }
        })
    }

    #[test]
    fn forward_and_reverse_encrypted_tunnels_multiplex_concurrent_tcp() {
        // 远端回显服务（测试正向转发 -L）。
        let remote_svc = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote_port = remote_svc.local_addr().unwrap().port();
        let _remote_thr = thread::spawn(move || {
            for mut s in remote_svc.incoming().flatten().take(2) {
                let mut buf = [0u8; 64];
                let n = s.read(&mut buf).unwrap();
                s.write_all(b"FWD:").unwrap();
                s.write_all(&buf[..n]).unwrap();
            }
        });

        // 本地回显服务（测试反向隧道 -R）。
        let local_svc = TcpListener::bind("127.0.0.1:0").unwrap();
        let local_target = LoopbackAddr::new(local_svc.local_addr().unwrap()).unwrap();
        let _local_thr = thread::spawn(move || {
            if let Ok((mut s, _)) = local_svc.accept() {
                let mut buf = [0u8; 64];
                let n = s.read(&mut buf).unwrap();
                s.write_all(b"REV:").unwrap();
                s.write_all(&buf[..n]).unwrap();
            }
        });

        let (c_link, s_link) = link_pair();
        let c_hub = Arc::new(TunnelHub::new(c_link.clone()));
        let s_hub = Arc::new(TunnelHub::new(s_link.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let t1 = spawn_pump(c_link.clone(), c_hub.clone(), stop.clone());
        let t2 = spawn_pump(s_link.clone(), s_hub.clone(), stop.clone());

        // 1. 正向转发：两条并发 TCP 连接复用同一加密隧道。
        let fwd = c_hub
            .open_forward("127.0.0.1:0".parse().unwrap(), "127.0.0.1", remote_port)
            .unwrap();
        for payload in [b"alpha".as_slice(), b"beta!".as_slice()] {
            let mut tcp = TcpStream::connect(fwd.local_addr).unwrap();
            tcp.write_all(payload).unwrap();
            tcp.shutdown(Shutdown::Write).unwrap();
            let mut out = Vec::new();
            tcp.read_to_end(&mut out).unwrap();
            let mut expect = b"FWD:".to_vec();
            expect.extend_from_slice(payload);
            assert_eq!(out, expect);
        }

        // 2. 反向隧道：在远端绑定 127.0.0.1:0 并穿透回本地服务。
        let rev = c_hub
            .open_reverse(0, local_target, Duration::from_secs(3))
            .unwrap();
        let mut r_tcp = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], rev.remote_port))).unwrap();
        r_tcp.write_all(b"from-quest").unwrap();
        r_tcp.shutdown(Shutdown::Write).unwrap();
        let mut r_out = Vec::new();
        r_tcp.read_to_end(&mut r_out).unwrap();
        assert_eq!(r_out, b"REV:from-quest");

        stop.store(true, Ordering::Release);
        c_hub.shutdown();
        s_hub.shutdown();
        c_link.close();
        s_link.close();
        let _ = t1.join();
        let _ = t2.join();
    }

    #[test]
    fn non_loopback_target_rejected_by_default() {
        assert!(resolve_target_addr("192.168.1.50", 9222, false).is_err());
        assert!(resolve_target_addr("127.0.0.1", 9222, false).is_ok());
        assert!(resolve_target_addr("localhost", 3000, false).is_ok());
        assert!(resolve_target_addr("::1", 3000, false).is_ok());
    }
}
