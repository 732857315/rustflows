//! 局域网反向驻留通道（LAN Reverse-Dock，`RFLR`）：
//!
//! 解决 Android / Meta Quest 开启全局不可绕过 TUN VPN（如 Clash Meta / Mihomo `bypassable=false`）
//! 时内核 eBPF `ingress` 过滤丢弃所有入站 Wi-Fi TCP 与 UDP 包、导致桌面端既无法探测在线状态也无法直连的问题。
//!
//! 工作方式：
//! - 移动/头显端主动向同账号局域网桌面端的既有端口（如 `47802` / `47801`）发起**出站** TCP 连接
//!   （经 VPN 的局域网 `DIRECT` 规则 ~2ms 直达），发送 37 字节 `RFLR` 驻留头并保持静默待命；
//! - 桌面端 `Listener` 在接受局域网连接时无侵入探测前 4 字节：标准 TLS 1.3 ClientHello（`0x16`）零延迟放行，
//!   `RFLR` 则登记入进程内驻留表；
//! - 桌面端在线探测通过 1 字节 `PING`/`PONG` 实测设备真实存活（避免休眠假在线）；
//! - 桌面端点击连接时向驻留连接发送 1 字节 `WAKE`，收到 `READY` 后在**同一条 Wi-Fi 局域网 TCP 连接**上
//!   直接运行完整端到端 TLS 1.3 mTLS 握手与 SPKI SHA-256 公钥指纹固定，彻底杜绝局域网伪造。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::identity::{Fingerprint, Identity};
use crate::link::{
    Link, PathKind, Waker, client_on_stream_with_timeout, is_reverse_knock_allowed_ip,
    server_config, server_on_stream,
};
use crate::LinkError;

const DOCK_MAGIC: &[u8; 4] = b"RFLR";
const DOCK_VERSION: u8 = 1;
const DOCK_HEADER_LEN: usize = 37; // 4 magic + 1 version + 32 fingerprint

const CMD_PING: u8 = 0x00;
const CMD_WAKE: u8 = 0x01;
const CMD_READY: u8 = 0x02;

const MAX_TOTAL_DOCKS: usize = 64;
const MAX_DOCKS_PER_PEER: usize = 3;
const MAX_CHANGE_WAKERS: usize = 8;

const CLASSIFY_PEEK_TIMEOUT: Duration = Duration::from_millis(250);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(1);
const PING_TIMEOUT: Duration = Duration::from_millis(350);
const WAKE_READY_TIMEOUT: Duration = Duration::from_millis(1200);
const DOCK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_POLL_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

static NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(1);
static DOCK_REVISION: AtomicU64 = AtomicU64::new(0);

struct DockSlot {
    id: u64,
    peer_addr: SocketAddr,
    stream: Mutex<Option<TcpStream>>,
}

#[derive(Default)]
struct DockRegistry {
    peers: HashMap<Fingerprint, Vec<Arc<DockSlot>>>,
    wakers: Vec<Waker>,
}

static REGISTRY: OnceLock<Mutex<DockRegistry>> = OnceLock::new();

fn registry() -> MutexGuard<'static, DockRegistry> {
    REGISTRY
        .get_or_init(|| Mutex::new(DockRegistry::default()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn bump_revision_and_collect_wakers(reg: &DockRegistry) -> Vec<Waker> {
    DOCK_REVISION.fetch_add(1, Ordering::AcqRel);
    reg.wakers.clone()
}

fn notify_wakers(wakers: Vec<Waker>) {
    for w in wakers {
        w();
    }
}

/// 返回驻留表的单调递增修订号（新设备驻留或失效清理时递增，供探测器和界面即时刷新）。
pub fn revision() -> u64 {
    DOCK_REVISION.load(Ordering::Acquire)
}

/// 注册驻留表变更唤醒回调（数量上限 8 个，避免重复累积）。
pub fn register_change_waker(waker: Waker) {
    let mut reg = registry();
    if reg.wakers.len() < MAX_CHANGE_WAKERS {
        reg.wakers.push(waker);
    }
}

/// 无侵入探测局域网入站 TCP 首 4 字节，判断是否为 `RFLR` 驻留连接。
///
/// 标准 TLS 1.3 ClientHello 首字节为 `0x16`，单次 `peek` 即可在 0.05ms 内判定返回 `false` 并恢复读超时。
pub(crate) fn try_intercept_dock(stream: &TcpStream, peer: SocketAddr) -> bool {
    if !is_reverse_knock_allowed_ip(peer.ip()) {
        return false;
    }
    let _ = stream.set_read_timeout(Some(CLASSIFY_PEEK_TIMEOUT));
    let mut magic = [0u8; 4];
    let mut matched = false;
    for _ in 0..10 {
        match stream.peek(&mut magic) {
            Ok(0) => break,
            Ok(n) if n >= 4 => {
                matched = &magic == DOCK_MAGIC;
                break;
            }
            Ok(n) => {
                if magic[..n] != DOCK_MAGIC[..n] {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    let _ = stream.set_read_timeout(None);
    matched
}

/// 读取 37 字节 `RFLR` 驻留头并将该连接登记入进程内驻留表。
pub(crate) fn accept_dock_stream(mut stream: TcpStream, peer_addr: SocketAddr) {
    if !is_reverse_knock_allowed_ip(peer_addr.ip()) {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HEADER_READ_TIMEOUT));
    let mut hdr = [0u8; DOCK_HEADER_LEN];
    if stream.read_exact(&mut hdr).is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    if &hdr[0..4] != DOCK_MAGIC || hdr[4] != DOCK_VERSION {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let mut fp_bytes = [0u8; 32];
    fp_bytes.copy_from_slice(&hdr[5..37]);
    let fp = Fingerprint::from_bytes(fp_bytes);
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);

    let slot = Arc::new(DockSlot {
        id: NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed),
        peer_addr,
        stream: Mutex::new(Some(stream)),
    });

    let wakers = {
        let mut reg = registry();
        let total: usize = reg.peers.values().map(Vec::len).sum();
        if total >= MAX_TOTAL_DOCKS {
            evict_oldest_slot(&mut reg);
        }
        let list = reg.peers.entry(fp).or_default();
        while list.len() >= MAX_DOCKS_PER_PEER {
            let evicted = list.remove(0);
            if let Some(old) = evicted
                .stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                let _ = old.shutdown(Shutdown::Both);
            }
        }
        list.push(slot);
        bump_revision_and_collect_wakers(&reg)
    };
    notify_wakers(wakers);
}

fn evict_oldest_slot(reg: &mut DockRegistry) {
    let oldest = reg
        .peers
        .iter()
        .filter_map(|(fp, list)| list.first().map(|slot| (*fp, slot.id)))
        .min_by_key(|(_, id)| *id);
    if let Some((fp, _)) = oldest
        && let Some(list) = reg.peers.get_mut(&fp)
    {
        if !list.is_empty() {
            let evicted = list.remove(0);
            if let Some(old) = evicted
                .stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                let _ = old.shutdown(Shutdown::Both);
            }
        }
        if list.is_empty() {
            reg.peers.remove(&fp);
        }
    }
}

fn remove_slot(fp: Fingerprint, slot_id: u64) {
    let mut reg = registry();
    let mut removed = false;
    if let Some(list) = reg.peers.get_mut(&fp) {
        let before = list.len();
        list.retain(|s| s.id != slot_id);
        removed = list.len() != before;
        if list.is_empty() {
            reg.peers.remove(&fp);
        }
    }
    if removed {
        DOCK_REVISION.fetch_add(1, Ordering::AcqRel);
    }
}

fn slots_newest_first(fp: Fingerprint) -> Vec<Arc<DockSlot>> {
    let reg = registry();
    reg.peers
        .get(&fp)
        .map(|list| list.iter().rev().cloned().collect())
        .unwrap_or_default()
}

/// 非阻塞快速检查某设备当前是否存在驻留通道（供界面渲染与候选判断使用）。
pub fn is_docked(fp: Fingerprint) -> bool {
    let reg = registry();
    reg.peers.get(&fp).is_some_and(|list| !list.is_empty())
}

/// 返回某设备最新驻留通道的局域网来源地址（用于界面展示真实 Wi-Fi IP）。
pub fn peer_addr(fp: Fingerprint) -> Option<SocketAddr> {
    let reg = registry();
    reg.peers
        .get(&fp)
        .and_then(|list| list.last())
        .map(|slot| slot.peer_addr)
}

/// 通过 1 字节 `PING`/`PONG` 实测驻留通道是否仍然存活；已断开或休眠无响应的死连接会自动清理。
pub fn has_live_dock(fp: Fingerprint) -> bool {
    for slot in slots_newest_first(fp) {
        let alive = {
            let mut guard = slot
                .stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(tcp) = guard.as_mut() else {
                continue;
            };
            let _ = tcp.set_write_timeout(Some(PING_TIMEOUT));
            let _ = tcp.set_read_timeout(Some(PING_TIMEOUT));
            let mut resp = [0u8; 1];
            let ok = tcp.write_all(&[CMD_PING]).is_ok()
                && tcp.read_exact(&mut resp).is_ok()
                && resp[0] == CMD_PING;
            let _ = tcp.set_read_timeout(None);
            let _ = tcp.set_write_timeout(None);
            if !ok
                && let Some(dead) = guard.take()
            {
                let _ = dead.shutdown(Shutdown::Both);
            }
            ok
        };
        if alive {
            return true;
        }
        remove_slot(fp, slot.id);
    }
    false
}

/// 唤醒指定设备的局域网驻留连接并在同一条 TCP 流上完成端到端 TLS 1.3 mTLS 与公钥指纹固定握手。
pub fn take_docked_link(
    fp: Fingerprint,
    identity: &Identity,
    waker: Option<Waker>,
) -> Result<Link, LinkError> {
    let slots = slots_newest_first(fp);
    if slots.is_empty() {
        return Err(LinkError::Closed);
    }
    let mut last_err = LinkError::Closed;
    for slot in slots {
        let maybe_tcp = {
            let mut guard = slot
                .stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        remove_slot(fp, slot.id);
        let Some(mut tcp) = maybe_tcp else {
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_write_timeout(Some(WAKE_READY_TIMEOUT));
        let _ = tcp.set_read_timeout(Some(WAKE_READY_TIMEOUT));
        let mut ready = [0u8; 1];
        if tcp.write_all(&[CMD_WAKE]).is_err()
            || tcp.read_exact(&mut ready).is_err()
            || ready[0] != CMD_READY
        {
            let _ = tcp.shutdown(Shutdown::Both);
            last_err = LinkError::Closed;
            continue;
        }
        let _ = tcp.set_read_timeout(None);
        let _ = tcp.set_write_timeout(None);
        match client_on_stream_with_timeout(
            tcp,
            identity,
            Some(fp),
            PathKind::Direct,
            waker.clone(),
            Some(DOCK_HANDSHAKE_TIMEOUT),
        ) {
            Ok(link) => return Ok(link),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// 移动/头显被控端：向同账号局域网桌面端 `addr` 发起出站 `RFLR` 驻留连接并静默待命。
///
/// - 收到 `PING` 时毫秒级回复 `PONG`，让桌面端稳定显示真实「在线」；
/// - 收到 `WAKE` 时回复 `READY` 并立即在同一条 TCP 连接上作为被控端完成 mTLS 1.3 握手，返回已认证 [`Link`]；
/// - 断开、停止或空闲超时时返回 `None`，由调用方在短暂退避后自动重连。
pub fn dock_connect_and_wait(
    addr: SocketAddr,
    identity: &Identity,
    waker: Option<Waker>,
    stop: &AtomicBool,
) -> Option<Link> {
    if stop.load(Ordering::Acquire) || !is_reverse_knock_allowed_ip(addr.ip()) {
        return None;
    }
    let mut tcp = TcpStream::connect_timeout(&addr, CLIENT_CONNECT_TIMEOUT).ok()?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_write_timeout(Some(CLIENT_CONNECT_TIMEOUT));

    let mut hdr = [0u8; DOCK_HEADER_LEN];
    hdr[0..4].copy_from_slice(DOCK_MAGIC);
    hdr[4] = DOCK_VERSION;
    hdr[5..37].copy_from_slice(identity.fingerprint().as_bytes());
    if tcp.write_all(&hdr).is_err() {
        let _ = tcp.shutdown(Shutdown::Both);
        return None;
    }
    let _ = tcp.set_read_timeout(Some(CLIENT_POLL_TIMEOUT));
    let mut last_activity = Instant::now();
    let mut cmd = [0u8; 1];

    while !stop.load(Ordering::Acquire) {
        if last_activity.elapsed() >= CLIENT_IDLE_TIMEOUT {
            let _ = tcp.shutdown(Shutdown::Both);
            return None;
        }
        match tcp.read(&mut cmd) {
            Ok(0) => return None,
            Ok(_) => match cmd[0] {
                CMD_PING => {
                    last_activity = Instant::now();
                    let _ = tcp.set_write_timeout(Some(Duration::from_millis(500)));
                    if tcp.write_all(&[CMD_PING]).is_err() {
                        let _ = tcp.shutdown(Shutdown::Both);
                        return None;
                    }
                }
                CMD_WAKE => {
                    let _ = tcp.set_write_timeout(Some(WAKE_READY_TIMEOUT));
                    if tcp.write_all(&[CMD_READY]).is_err() {
                        let _ = tcp.shutdown(Shutdown::Both);
                        return None;
                    }
                    let _ = tcp.set_read_timeout(None);
                    let _ = tcp.set_write_timeout(None);
                    let cfg = server_config(identity).ok()?;
                    return server_on_stream(tcp, cfg, PathKind::Direct, waker).ok();
                }
                _ => {
                    let _ = tcp.shutdown(Shutdown::Both);
                    return None;
                }
            },
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => {
                let _ = tcp.shutdown(Shutdown::Both);
                return None;
            }
        }
    }
    let _ = tcp.shutdown(Shutdown::Both);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChannelKind, LinkEvent, Listener, connect};

    #[test]
    fn dock_registers_pings_wakes_and_coexists_with_tls() {
        let desktop_id = Arc::new(Identity::generate().unwrap());
        let quest_id = Arc::new(Identity::generate().unwrap());
        let quest_fp = quest_id.fingerprint();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &desktop_id).unwrap();
        let addr = listener.local_addr().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let quest_bg = quest_id.clone();
        let docked_handle = thread::spawn(move || {
            dock_connect_and_wait(addr, &quest_bg, None, &stop_bg)
        });

        for _ in 0..100 {
            if is_docked(quest_fp) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(is_docked(quest_fp), "Quest 应完成 RFLR 局域网驻留登记");
        assert!(peer_addr(quest_fp).is_some());
        assert!(has_live_dock(quest_fp), "PING/PONG 实测存活应返回 true");

        // 同时验证标准 TLS 1.3 直连在同一个 Listener 上不受任何影响。
        let normal_client_id = Identity::generate().unwrap();
        let desktop_fp = desktop_id.fingerprint();
        let accept_handle = thread::spawn(move || listener.accept(None).unwrap());
        let normal_client =
            connect(&addr.to_string(), &normal_client_id, Some(desktop_fp), None).unwrap();
        let normal_server = accept_handle.join().unwrap();
        assert_eq!(normal_client.peer_fingerprint(), desktop_fp);
        assert_eq!(normal_server.peer_fingerprint(), normal_client_id.fingerprint());
        normal_client.close();
        normal_server.close();

        // 唤醒驻留连接，双方在同条 TCP 上完成端到端 mTLS 1.3 双向认证与数据收发。
        let desktop_link = take_docked_link(quest_fp, &desktop_id, None).unwrap();
        let quest_link = docked_handle.join().unwrap().expect("Quest 端应收到已认证连接");
        assert_eq!(desktop_link.peer_fingerprint(), quest_fp);
        assert_eq!(quest_link.peer_fingerprint(), desktop_fp);
        assert_eq!(desktop_link.path_kind(), PathKind::Direct);
        assert_eq!(quest_link.path_kind(), PathKind::Direct);
        assert_eq!(
            desktop_link.verification_code(),
            quest_link.verification_code()
        );

        desktop_link
            .send(ChannelKind::Control, b"ping-from-mac".to_vec())
            .unwrap();
        let ev = quest_link.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(
            ev,
            LinkEvent::Frame { kind: ChannelKind::Control, payload } if payload == b"ping-from-mac"
        ));
        assert!(!is_docked(quest_fp), "消费后驻留槽应已移除");
        stop.store(true, Ordering::Release);
    }

    #[test]
    fn dead_dock_is_evicted_by_has_live_dock() {
        let desktop_id = Identity::generate().unwrap();
        let quest_id = Arc::new(Identity::generate().unwrap());
        let quest_fp = quest_id.fingerprint();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &desktop_id).unwrap();
        let addr = listener.local_addr().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let quest_bg = quest_id.clone();
        let handle = thread::spawn(move || dock_connect_and_wait(addr, &quest_bg, None, &stop_bg));

        for _ in 0..100 {
            if is_docked(quest_fp) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(is_docked(quest_fp));
        // 模拟头显关闭/休眠断开。
        stop.store(true, Ordering::Release);
        assert!(handle.join().unwrap().is_none());

        assert!(!has_live_dock(quest_fp), "断开后应探测为离线并自动清理死槽");
        assert!(!is_docked(quest_fp));
        drop(listener);
    }

    #[test]
    fn spoofed_dock_fails_mtls_fingerprint_pinning() {
        let desktop_id = Identity::generate().unwrap();
        let victim_fp = Identity::generate().unwrap().fingerprint();
        let attacker_id = Identity::generate().unwrap();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &desktop_id).unwrap();
        let addr = listener.local_addr().unwrap();

        let attacker_handle = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let mut hdr = [0u8; DOCK_HEADER_LEN];
            hdr[0..4].copy_from_slice(DOCK_MAGIC);
            hdr[4] = DOCK_VERSION;
            hdr[5..37].copy_from_slice(victim_fp.as_bytes());
            tcp.write_all(&hdr).unwrap();
            let mut cmd = [0u8; 1];
            tcp.read_exact(&mut cmd).unwrap();
            assert_eq!(cmd[0], CMD_WAKE);
            tcp.write_all(&[CMD_READY]).unwrap();
            let cfg = server_config(&attacker_id).unwrap();
            let _ = server_on_stream(tcp, cfg, PathKind::Direct, None);
        });

        for _ in 0..100 {
            if is_docked(victim_fp) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let err = take_docked_link(victim_fp, &desktop_id, None).unwrap_err();
        assert!(matches!(err, LinkError::FingerprintMismatch), "{err}");
        let _ = attacker_handle.join();
        drop(listener);
    }
}
