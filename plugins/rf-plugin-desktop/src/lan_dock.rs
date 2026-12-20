//! 移动/头显端局域网反向驻留工作器（LAN Reverse-Dock Worker）：
//!
//! 在 Android 手机与 Meta Quest 头显上随远程桌面共享自动启动：
//! 周期性从本人设备目录筛出同局域网的桌面主机（macOS / Windows / Linux），
//! 主动向每台桌面主机的监听端口发起出站 `RFLR` 驻留连接。
//! 即使头显或手机开启全局不可绕过 TUN VPN（如 Clash Meta / Mihomo `bypassable=false`）
//! 且未插 USB 线，电脑端仍可毫秒级探测到真实「在线」，并直接通过 Wi-Fi 6 建立 mTLS 1.3 直连。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_link::{Identity, Link, Waker};
use rf_personal::{DeviceRecord, Personal, lan_addresses};

const MAX_DOCK_TARGETS: usize = 8;
const INITIAL_RESCAN: Duration = Duration::from_secs(2);
const STEADY_RESCAN: Duration = Duration::from_secs(10);
const SLEEP_STEP: Duration = Duration::from_millis(200);
const INITIAL_BACKOFF_MS: u64 = 1500;
const MAX_BACKOFF_MS: u64 = 15_000;

/// 持有全部反向驻留子线程的生命周期句柄；丢弃即停止全部驻留连接。
#[derive(Debug)]
pub(crate) struct LanDockWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LanDockWorker {
    /// 启动后台反向驻留工作器，返回生命周期句柄与已认证的入站连接通道。
    pub(crate) fn start(
        personal: Personal,
        identity: Arc<Identity>,
        waker: Option<Waker>,
    ) -> (Self, Receiver<Link>) {
        Self::start_with_source(
            Box::new(move || select_dock_targets(&personal.visible_peers(), &lan_addresses())),
            identity,
            waker,
        )
    }

    fn start_with_source(
        source: Box<dyn Fn() -> Vec<SocketAddr> + Send + 'static>,
        identity: Arc<Identity>,
        waker: Option<Waker>,
    ) -> (Self, Receiver<Link>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let stop_bg = stop.clone();
        let handle = thread::Builder::new()
            .name("rf-lan-dock".to_owned())
            .spawn(move || supervisor_loop(source, identity, waker, tx, stop_bg))
            .ok();
        (Self { stop, handle }, rx)
    }
}

impl Drop for LanDockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let deadline = Instant::now() + Duration::from_millis(400);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

fn supervisor_loop(
    source: Box<dyn Fn() -> Vec<SocketAddr> + Send + 'static>,
    identity: Arc<Identity>,
    waker: Option<Waker>,
    tx: Sender<Link>,
    stop: Arc<AtomicBool>,
) {
    let mut active: HashMap<SocketAddr, Arc<AtomicBool>> = HashMap::new();
    let mut scan_count = 0u32;

    while !stop.load(Ordering::Acquire) {
        let desired_list = source();
        let desired_set: HashSet<SocketAddr> = desired_list.iter().copied().collect();

        active.retain(|addr, peer_stop| {
            if desired_set.contains(addr) {
                true
            } else {
                peer_stop.store(true, Ordering::Release);
                false
            }
        });

        for addr in desired_list {
            if active.contains_key(&addr) {
                continue;
            }
            let peer_stop = Arc::new(AtomicBool::new(false));
            let child_stop = peer_stop.clone();
            let global_stop = stop.clone();
            let id = identity.clone();
            let w = waker.clone();
            let link_tx = tx.clone();
            if thread::Builder::new()
                .name(format!("rf-dock-{}", addr.ip()))
                .spawn(move || peer_dock_loop(addr, id, w, link_tx, global_stop, child_stop))
                .is_ok()
            {
                active.insert(addr, peer_stop);
            }
        }

        scan_count = scan_count.saturating_add(1);
        let wait = if scan_count <= 2 {
            INITIAL_RESCAN
        } else {
            STEADY_RESCAN
        };
        sleep_interruptible(wait, &stop, None);
    }

    for (_, peer_stop) in active {
        peer_stop.store(true, Ordering::Release);
    }
}

fn peer_dock_loop(
    addr: SocketAddr,
    identity: Arc<Identity>,
    waker: Option<Waker>,
    tx: Sender<Link>,
    global_stop: Arc<AtomicBool>,
    peer_stop: Arc<AtomicBool>,
) {
    let mut backoff_ms = INITIAL_BACKOFF_MS;
    while !global_stop.load(Ordering::Acquire) && !peer_stop.load(Ordering::Acquire) {
        // 将双停止标记合成为单次调用可感知的原子标记：supervisor 停止时同步置位全部 peer_stop。
        if let Some(link) =
            rf_link::dock::dock_connect_and_wait(addr, &identity, waker.clone(), &peer_stop)
        {
            if tx.send(link).is_err() {
                break;
            }
            if let Some(w) = &waker {
                w();
            }
            // 会话建立后立即重新打开下一条待命驻留通道，维持桌面端持续在线与多会话能力。
            backoff_ms = INITIAL_BACKOFF_MS;
            sleep_interruptible(Duration::from_millis(200), &global_stop, Some(&peer_stop));
        } else {
            sleep_interruptible(Duration::from_millis(backoff_ms), &global_stop, Some(&peer_stop));
            backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
        }
    }
}

fn sleep_interruptible(dur: Duration, stop_a: &AtomicBool, stop_b: Option<&AtomicBool>) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if stop_a.load(Ordering::Acquire)
            || stop_b.is_some_and(|b| b.load(Ordering::Acquire))
        {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(SLEEP_STEP));
    }
}

fn is_mobile_or_xr_os(os: &str) -> bool {
    let lower = os.to_ascii_lowercase();
    lower.contains("android")
        || lower.contains("horizon")
        || lower.contains("quest")
        || lower.contains("ios")
        || lower.contains("ipad")
}

fn is_usable_lan_v4(ip: Ipv4Addr) -> bool {
    if !ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
        return false;
    }
    let o = ip.octets();
    // 排除常见代理 TUN 虚拟网段（198.18.0.0/15）与 Mihomo 默认 TUN 网关 172.19.0.1。
    !(o[0] == 198 && (o[1] == 18 || o[1] == 19)) && ip != Ipv4Addr::new(172, 19, 0, 1)
}

fn lan_v4_priority(ip: Ipv4Addr) -> u8 {
    match ip.octets()[0] {
        192 => 0,
        10 => 1,
        _ => 2,
    }
}

/// 从账号设备目录中筛出最适合反向驻留的同局域网桌面主机列表（每台优先同 `/24`，无同网段时回退至最优私有局域网 IPv4 以穿透 UU 盒等二级子路由，最多 8 个目标）。
pub(crate) fn select_dock_targets(
    peers: &[DeviceRecord],
    local_addrs: &[String],
) -> Vec<SocketAddr> {
    const DEFAULT_DESKTOP_PORT: u16 = 47802;

    let local_v4s: Vec<Ipv4Addr> = local_addrs
        .iter()
        .filter_map(|a| a.parse::<IpAddr>().ok())
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) if is_usable_lan_v4(v4) => Some(v4),
            _ => None,
        })
        .collect();

    let mut ranked: Vec<(u8, u64, SocketAddr)> = Vec::new();
    for d in peers {
        if is_mobile_or_xr_os(&d.os) {
            continue;
        }
        let desktop_port = d.services.get("desktop").copied();
        let kvm_port = d.services.get("kvm").copied();
        let Some(primary_port) = desktop_port.or(kvm_port) else {
            continue;
        };

        let mut peer_v4s: Vec<Ipv4Addr> = d
            .addrs
            .iter()
            .filter_map(|a| a.parse::<IpAddr>().ok())
            .filter_map(|ip| match ip {
                IpAddr::V4(v4) if is_usable_lan_v4(v4) && !local_v4s.contains(&v4) => Some(v4),
                _ => None,
            })
            .collect();
        peer_v4s.sort_by_key(|ip| lan_v4_priority(*ip));

        // 1. 优先同 /24 局域网 IPv4（例如 Quest 与 Mac 同在 192.168.31.x）；
        // 2. 若本机处在二级子路由（如 UU 加速盒 192.168.163.x）或仅有 usb0（10.86.13.37），
        //    回退选择对方最高优先级的 192.168.x / 10.x 私有局域网地址，出站经子路由 NAT 同样 2ms 直达上级局域网。
        let (same_subnet, chosen) = if let Some(ip) = peer_v4s.iter().copied().find(|pv4| {
            let net = &pv4.octets()[..3];
            local_v4s.iter().any(|lv4| &lv4.octets()[..3] == net)
        }) {
            (true, Some(ip))
        } else {
            (
                false,
                peer_v4s
                    .iter()
                    .copied()
                    .find(|ip| matches!(ip.octets()[0], 192 | 10))
                    .or_else(|| peer_v4s.first().copied()),
            )
        };

        if let Some(ip) = chosen {
            let tier = u8::from(!same_subnet);
            ranked.push((tier, d.updated, SocketAddr::new(IpAddr::V4(ip), primary_port)));
            // 若对方因旧版后台 agent 仅广播了非 47802 端口（如 47803），额外探测标准桌面 GUI 端口 47802。
            if desktop_port.is_none() && primary_port != DEFAULT_DESKTOP_PORT {
                ranked.push((
                    tier,
                    d.updated.saturating_sub(1),
                    SocketAddr::new(IpAddr::V4(ip), DEFAULT_DESKTOP_PORT),
                ));
            }
        }
    }

    // 先排同网段，再按最近活跃时间降序，避免跨子网旧离线主机挤占配额。
    ranked.sort_by_key(|entry| (entry.0, std::cmp::Reverse(entry.1)));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_, _, addr) in ranked {
        if seen.insert(addr) {
            out.push(addr);
            if out.len() >= MAX_DOCK_TARGETS {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rf_link::{ChannelKind, LinkEvent, Listener, PathKind};

    use super::*;

    fn peer(name: &str, os: &str, addrs: &[&str], services: &[(&str, u16)], updated: u64) -> DeviceRecord {
        DeviceRecord {
            fingerprint: format!("{name}-fp"),
            owner: Some("alice".to_owned()),
            name: name.to_owned(),
            os: os.to_owned(),
            addrs: addrs.iter().map(|s| (*s).to_owned()).collect(),
            services: services
                .iter()
                .map(|(k, v)| ((*k).to_owned(), *v))
                .collect::<BTreeMap<_, _>>(),
            relay: None,
            updated,
        }
    }

    #[test]
    fn select_dock_targets_matches_same_lan_desktops_and_ignores_tun_and_mobile() {
        let local = vec![
            "192.168.31.205".to_owned(),
            "172.19.0.1".to_owned(),
            "fdfe:dcba:9876::1".to_owned(),
        ];
        let peers = vec![
            peer("Mac", "macOS", &["192.168.31.145"], &[("desktop", 47802), ("kvm", 47801)], 300),
            peer(
                "MSI2024",
                "Windows",
                &["172.18.32.1", "192.168.31.60"],
                &[("desktop", 47802), ("kvm", 47801)],
                200,
            ),
            peer(
                "User2024",
                "Windows",
                &["192.168.84.1", "172.19.208.1", "192.168.31.126"],
                &[("kvm", 47801)],
                100,
            ),
            peer("Phone", "Android", &["192.168.31.70"], &[("desktop", 47802)], 500),
            peer("OtherQuest", "Meta Horizon OS", &["192.168.31.206"], &[("desktop", 47802)], 400),
            peer("RemotePC", "Linux", &["10.0.0.5"], &[("desktop", 47802)], 600),
        ];

        let targets = select_dock_targets(&peers, &local);
        assert_eq!(
            targets,
            vec![
                "192.168.31.145:47802".parse().unwrap(),
                "192.168.31.60:47802".parse().unwrap(),
                "192.168.31.126:47801".parse().unwrap(),
                "192.168.31.126:47802".parse().unwrap(),
                "10.0.0.5:47802".parse().unwrap(),
            ]
        );

        // 二级子路由场景（例如 Quest 3 连在 UU 加速盒 192.168.163.160，而 Mac 在上级 192.168.31.158）：
        // 仍应回退选中 Mac 的私有局域网 IP 发起出站驻留。
        let subrouter_local = vec!["192.168.163.160".to_owned(), "10.86.13.37".to_owned()];
        let sub_peers = vec![peer(
            "Mac",
            "macOS",
            &["192.168.31.158"],
            &[("kvm", 47803)],
            500,
        )];
        let sub_targets = select_dock_targets(&sub_peers, &subrouter_local);
        assert_eq!(
            sub_targets,
            vec![
                "192.168.31.158:47803".parse().unwrap(),
                "192.168.31.158:47802".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn worker_docks_delivers_authenticated_link_and_redocks_automatically() {
        let desktop_id = Arc::new(Identity::generate().unwrap());
        let quest_id = Arc::new(Identity::generate().unwrap());
        let quest_fp = quest_id.fingerprint();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), &desktop_id).unwrap();
        let addr = listener.local_addr().unwrap();

        let (worker, rx) = LanDockWorker::start_with_source(
            Box::new(move || vec![addr]),
            quest_id.clone(),
            None,
        );

        for _ in 0..100 {
            if rf_link::dock::is_docked(quest_fp) {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(rf_link::dock::has_live_dock(quest_fp));

        let desktop_link = rf_link::dock::take_docked_link(quest_fp, &desktop_id, None).unwrap();
        let quest_link = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(desktop_link.peer_fingerprint(), quest_fp);
        assert_eq!(quest_link.peer_fingerprint(), desktop_id.fingerprint());
        assert_eq!(quest_link.path_kind(), PathKind::Direct);

        desktop_link
            .send(ChannelKind::Control, b"hello-quest".to_vec())
            .unwrap();
        let ev = quest_link.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(
            ev,
            LinkEvent::Frame { kind: ChannelKind::Control, payload } if payload == b"hello-quest"
        ));

        // 被消费后工作器应自动重新打开下一条待命驻留通道。
        for _ in 0..100 {
            if rf_link::dock::is_docked(quest_fp) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(rf_link::dock::has_live_dock(quest_fp), "消费后应自动重建待命驻留通道");

        drop(worker);
        drop(listener);
    }
}
