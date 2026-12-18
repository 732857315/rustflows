//! 在线探测：定期尝试连接本人其他设备的键鼠共享端口，用于设备卡片上的在线状态。
//!
//! 只建立 TCP 连接后立即关闭，不发送任何数据；对方的监听器把它当作一次失败的握手忽略。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use rf_plugin::Waker;

const INTERVAL: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_millis(350);
/// 并发探测批大小：几十到上百台设备时仍可在 1~3 秒内完成整轮在线状态刷新。
const CONCURRENCY: usize = 12;

#[derive(Default)]
struct State {
    targets: Vec<(String, Vec<SocketAddr>)>,
    online: HashMap<String, bool>,
    version: u64,
    waker: Option<Waker>,
}

fn is_tun_or_benchmark_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

fn is_local_usable_v4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !is_tun_or_benchmark_v4(ip)
}

fn is_global_unicast_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xE000) == 0x2000
}

fn is_ula_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xFE00) == 0xFC00
}

/// 判断目标 IP 是否值得做本地 TCP 在线探测：
/// 仅探测回环地址、与本机真实网卡同 `/24` 网段的 IPv4、同 `/64` ULA IPv6，
/// 或双方均具备公网单播 IPv6 的地址。
/// 这样可以避免 VMware/WSL 虚拟网段（如 `192.168.84.1`、`172.19.208.1`）被系统 TUN 代理
/// （如 `198.18.0.1`）秒回 SYN-ACK，从而把离线设备误报成绿色「在线」。
pub(crate) fn is_probeable_ip(ip: IpAddr, local_addrs: &[IpAddr]) -> bool {
    if ip.is_loopback() {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            if !is_local_usable_v4(v4) {
                return false;
            }
            let target_net = &v4.octets()[..3];
            local_addrs.iter().any(|l| match *l {
                IpAddr::V4(lv4) if is_local_usable_v4(lv4) => &lv4.octets()[..3] == target_net,
                _ => false,
            })
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() || v6.is_unicast_link_local() {
                return false;
            }
            if is_ula_v6(v6) {
                let target_net = &v6.segments()[..4];
                local_addrs.iter().any(|l| match *l {
                    IpAddr::V6(lv6) if is_ula_v6(lv6) => &lv6.segments()[..4] == target_net,
                    _ => false,
                })
            } else if is_global_unicast_v6(v6) {
                local_addrs
                    .iter()
                    .any(|l| matches!(*l, IpAddr::V6(lv6) if is_global_unicast_v6(lv6)))
            } else {
                false
            }
        }
    }
}

/// 后台在线探测。
pub(crate) struct Prober {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    started: bool,
}

impl Default for Prober {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            stop: Arc::new(AtomicBool::new(false)),
            started: false,
        }
    }
}

impl Prober {
    pub(crate) fn set_waker(&self, waker: Waker) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waker = Some(waker);
    }

    /// 更新要探测的设备（指纹与地址）。第一次设置时启动后台线程。
    pub(crate) fn set_targets(&mut self, targets: Vec<(String, Vec<SocketAddr>)>) {
        {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let before = s.online.len();
            s.online
                .retain(|fp, _| targets.iter().any(|(t, _)| t == fp));
            if s.online.len() != before {
                s.version = s.version.wrapping_add(1);
            }
            s.targets = targets;
        }
        if !self.started {
            self.started = true;
            let (state, stop) = (self.state.clone(), self.stop.clone());
            let _ = thread::Builder::new()
                .name("rf-kvm-probe".to_owned())
                .spawn(move || run(&state, &stop));
        }
    }

    /// 若探测结果自 `last_version` 以来发生变化，则返回最新快照并更新版本号。
    pub(crate) fn snapshot_if_changed(
        &self,
        last_version: &mut u64,
    ) -> Option<HashMap<String, bool>> {
        let s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if s.version == *last_version {
            return None;
        }
        *last_version = s.version;
        Some(s.online.clone())
    }

    /// 某台设备是否在线；还没探测过时为 None。
    pub(crate) fn online(&self, fingerprint: &str) -> Option<bool> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .online
            .get(fingerprint)
            .copied()
    }
}

impl Drop for Prober {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run(state: &Arc<Mutex<State>>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        let targets = state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .targets
            .clone();
        for chunk in targets.chunks(CONCURRENCY) {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let results: Vec<(String, bool)> = thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|(fp, addrs)| {
                        let fp = fp.clone();
                        let addrs = addrs.clone();
                        scope.spawn(move || {
                            let up = addrs.iter().take(4).any(|a| {
                                !stop.load(Ordering::SeqCst)
                                    && TcpStream::connect_timeout(a, TIMEOUT).is_ok()
                            });
                            (fp, up)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|h| h.join().ok())
                    .collect()
            });
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut changed = false;
            for (fp, up) in results {
                if s.online.insert(fp, up) != Some(up) {
                    changed = true;
                }
            }
            if changed {
                s.version = s.version.wrapping_add(1);
                if let Some(w) = &s.waker {
                    w();
                }
            }
        }
        let mut waited = Duration::ZERO;
        while waited < INTERVAL && !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
            waited += Duration::from_millis(100);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::Instant;

    use super::*;

    #[test]
    fn reports_reachable_and_unreachable_devices() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up = listener.local_addr().unwrap();
        let down = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let mut p = Prober::default();
        p.set_targets(vec![("a".into(), vec![up]), ("b".into(), vec![down])]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (p.online("a").is_none() || p.online("b").is_none()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(p.online("a"), Some(true));
        assert_eq!(p.online("b"), Some(false));
        assert_eq!(p.online("c"), None);
    }

    #[test]
    fn probes_twenty_four_devices_in_parallel() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up = listener.local_addr().unwrap();
        let down = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let mut targets = Vec::new();
        for i in 0..24 {
            let addr = if i % 2 == 0 { up } else { down };
            targets.push((format!("dev-{i:02}"), vec![addr]));
        }
        let mut p = Prober::default();
        p.set_targets(targets);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (0..24).any(|i| p.online(&format!("dev-{i:02}")).is_none())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        for i in 0..24 {
            assert_eq!(p.online(&format!("dev-{i:02}")), Some(i % 2 == 0));
        }
    }

    #[test]
    fn filters_non_local_and_tun_addresses() {
        let local: Vec<IpAddr> = vec![
            "192.168.31.145".parse().unwrap(),
            "198.18.0.1".parse().unwrap(),
            "169.254.10.2".parse().unwrap(),
        ];
        assert!(is_probeable_ip("127.0.0.1".parse().unwrap(), &local));
        assert!(is_probeable_ip("192.168.31.60".parse().unwrap(), &local));
        assert!(is_probeable_ip("192.168.31.126".parse().unwrap(), &local));
        // VMware / WSL / TUN / link-local / 无公网 IPv6 时的 IPv6 均不应探测。
        assert!(!is_probeable_ip("192.168.84.1".parse().unwrap(), &local));
        assert!(!is_probeable_ip("172.19.208.1".parse().unwrap(), &local));
        assert!(!is_probeable_ip("198.18.0.2".parse().unwrap(), &local));
        assert!(!is_probeable_ip("169.254.10.9".parse().unwrap(), &local));
        assert!(!is_probeable_ip("2408:8207::1".parse().unwrap(), &local));

        let local_v6: Vec<IpAddr> = vec!["2408:8207::2".parse().unwrap()];
        assert!(is_probeable_ip("2408:8207::1".parse().unwrap(), &local_v6));
    }
}
