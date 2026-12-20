//! 在线探测：定期对本人其他设备的 RustFlows 监听端口做 1-RTT TLS 1.3 指纹验证探测，
//! 用于设备卡片上的真实在线状态。
//!
//! 只校验对方证书指纹与握手签名、不出示客户端证书并立即断开；
//! 代理 TUN 伪造的 TCP SYN-ACK 或共享虚拟网卡 IP（如 VMware `192.168.84.1`）连回本机都会因
//! 无法通过指纹校验而被准确判为离线，且被控端不会弹出同意框或建立会话。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, probe_peer};
use rf_plugin::Waker;

const INTERVAL: Duration = Duration::from_secs(10);
/// 单地址探测总超时（含 TCP 建连与 1-RTT TLS 1.3 握手），兼顾 Wi-Fi 抖动与离线快速返回。
const TIMEOUT: Duration = Duration::from_millis(1000);
/// 并发探测批大小：几十到上百台设备时仍可在 1~3 秒内完成整轮在线状态刷新。
const CONCURRENCY: usize = 12;

type ProbeTarget = (String, Fingerprint, Vec<SocketAddr>);

#[derive(Default)]
struct State {
    targets: Vec<ProbeTarget>,
    targets_rev: u64,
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

/// 判断目标 IP 是否值得做本地 TLS 在线探测：
/// 排除回环地址与本机自身网卡 IP（避免两台设备共用 `192.168.84.1` 等虚拟网段时连回自己），
/// 仅探测与本机真实网卡同 `/24` 网段的 IPv4、同 `/64` ULA IPv6，或双方均具备公网单播 IPv6 的地址。
/// 这样可以避免把无意义的跨网虚拟地址发给系统 TUN 代理，同时真实身份由 `rf_link::probe_peer` 兜底校验。
pub(crate) fn is_probeable_ip(ip: IpAddr, local_addrs: &[IpAddr]) -> bool {
    if ip.is_loopback() || local_addrs.contains(&ip) {
        return false;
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
    wake: Arc<Condvar>,
    stop: Arc<AtomicBool>,
    started: bool,
}

impl Default for Prober {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            wake: Arc::new(Condvar::new()),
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

    /// 更新要探测的设备（指纹与地址）。第一次设置时启动后台线程；目标列表变化时立即唤醒探测。
    pub(crate) fn set_targets(&mut self, targets: Vec<ProbeTarget>) {
        let mut notify = false;
        {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let before = s.online.len();
            s.online
                .retain(|fp, _| targets.iter().any(|(t, _, _)| t == fp));
            if s.online.len() != before {
                s.version = s.version.wrapping_add(1);
            }
            if s.targets != targets {
                s.targets = targets;
                s.targets_rev = s.targets_rev.wrapping_add(1);
                notify = true;
            }
        }
        if !self.started {
            self.started = true;
            let (state, wake, stop) = (self.state.clone(), self.wake.clone(), self.stop.clone());
            let _ = thread::Builder::new()
                .name("rf-kvm-probe".to_owned())
                .spawn(move || run(&state, &wake, &stop));
        } else if notify {
            self.wake.notify_one();
        }
    }

    /// 立即唤醒后台探测线程执行新一轮在线刷新（例如新设备通过局域网反向驻留接入时）。
    pub(crate) fn trigger_now(&self) {
        {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            s.targets_rev = s.targets_rev.wrapping_add(1);
        }
        self.wake.notify_one();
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
        self.wake.notify_one();
    }
}

fn run(state: &Arc<Mutex<State>>, wake: &Arc<Condvar>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        let (targets, seen_rev) = {
            let s = state.lock().unwrap_or_else(PoisonError::into_inner);
            (s.targets.clone(), s.targets_rev)
        };
        for chunk in targets.chunks(CONCURRENCY) {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let results: Vec<(String, bool)> = thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|(fp_str, expected, addrs)| {
                        let fp_str = fp_str.clone();
                        let expected = *expected;
                        let addrs = addrs.clone();
                        scope.spawn(move || {
                            let up = (!stop.load(Ordering::SeqCst)
                                && rf_link::dock::has_live_dock(expected))
                                || addrs.iter().take(4).any(|a| {
                                    !stop.load(Ordering::SeqCst)
                                        && probe_peer(*a, expected, TIMEOUT)
                                });
                            (fp_str, up)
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
        let deadline = Instant::now() + INTERVAL;
        let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
        while !stop.load(Ordering::SeqCst) && s.targets_rev == seen_rev {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if rem.is_zero() {
                break;
            }
            let (guard, timeout_res) = wake
                .wait_timeout(s, rem)
                .unwrap_or_else(PoisonError::into_inner);
            s = guard;
            if timeout_res.timed_out() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use rf_link::{Identity, Listener};

    use super::*;

    fn spawn_rejecting_listener(id: &Identity, count: usize) -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = Listener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), id).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for _ in 0..count {
                // 探测不出示客户端证书，被控端必须静默拒绝。
                let _ = listener.accept(None);
            }
        });
        (addr, handle)
    }

    #[test]
    fn reports_reachable_and_rejects_wrong_fp_and_fake_tcp() {
        let real_id = Identity::generate().unwrap();
        let wrong_id = Identity::generate().unwrap();
        let (up, h_real) = spawn_rejecting_listener(&real_id, 2);

        let fake_tun = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake_addr = fake_tun.local_addr().unwrap();
        let fake_stop = Arc::new(AtomicBool::new(false));
        let fs = fake_stop.clone();
        let _ = fake_tun.set_nonblocking(true);
        let h_fake = thread::spawn(move || {
            let mut held = Vec::new();
            while !fs.load(Ordering::SeqCst) {
                if let Ok((s, _)) = fake_tun.accept() {
                    held.push(s);
                } else {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let down = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let mut p = Prober::default();
        p.set_targets(vec![
            ("real".into(), real_id.fingerprint(), vec![up]),
            ("wrong".into(), wrong_id.fingerprint(), vec![up]),
            ("fake".into(), wrong_id.fingerprint(), vec![fake_addr]),
            ("down".into(), wrong_id.fingerprint(), vec![down]),
        ]);
        let deadline = Instant::now() + Duration::from_secs(6);
        while ["real", "wrong", "fake", "down"]
            .iter()
            .any(|k| p.online(k).is_none())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(p.online("real"), Some(true));
        assert_eq!(p.online("wrong"), Some(false));
        assert_eq!(p.online("fake"), Some(false));
        assert_eq!(p.online("down"), Some(false));
        assert_eq!(p.online("missing"), None);

        drop(p);
        fake_stop.store(true, Ordering::SeqCst);
        let _ = h_real.join();
        let _ = h_fake.join();
    }

    #[test]
    fn probes_twenty_four_devices_in_parallel() {
        let id = Identity::generate().unwrap();
        let (up, h_real) = spawn_rejecting_listener(&id, 12);
        let down = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let mut targets = Vec::new();
        for i in 0..24 {
            let addr = if i % 2 == 0 { up } else { down };
            targets.push((format!("dev-{i:02}"), id.fingerprint(), vec![addr]));
        }
        let mut p = Prober::default();
        p.set_targets(targets);
        let deadline = Instant::now() + Duration::from_secs(8);
        while (0..24).any(|i| p.online(&format!("dev-{i:02}")).is_none())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        for i in 0..24 {
            assert_eq!(p.online(&format!("dev-{i:02}")), Some(i % 2 == 0));
        }
        drop(p);
        let _ = h_real.join();
    }

    #[test]
    fn filters_non_local_and_tun_addresses() {
        let local: Vec<IpAddr> = vec![
            "192.168.31.145".parse().unwrap(),
            "192.168.84.1".parse().unwrap(),
            "198.18.0.1".parse().unwrap(),
            "169.254.10.2".parse().unwrap(),
        ];
        // 回环与本机自身 IP（含共享 VMware 网段）均不应探测。
        assert!(!is_probeable_ip("127.0.0.1".parse().unwrap(), &local));
        assert!(!is_probeable_ip("192.168.31.145".parse().unwrap(), &local));
        assert!(!is_probeable_ip("192.168.84.1".parse().unwrap(), &local));
        assert!(is_probeable_ip("192.168.31.60".parse().unwrap(), &local));
        assert!(is_probeable_ip("192.168.31.126".parse().unwrap(), &local));
        // 跨网段 / WSL / TUN / link-local / 无公网 IPv6 时的 IPv6 均不应探测。
        assert!(!is_probeable_ip("172.19.208.1".parse().unwrap(), &local));
        assert!(!is_probeable_ip("198.18.0.2".parse().unwrap(), &local));
        assert!(!is_probeable_ip("169.254.10.9".parse().unwrap(), &local));
        assert!(!is_probeable_ip("2408:8207::1".parse().unwrap(), &local));

        let local_v6: Vec<IpAddr> = vec!["2408:8207::2".parse().unwrap()];
        assert!(is_probeable_ip("2408:8207::1".parse().unwrap(), &local_v6));
    }
}
