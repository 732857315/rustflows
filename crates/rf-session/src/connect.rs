//! 控制端发起连接：补全默认端口，先尝试直连地址，失败时自动经零信任密文中继回退。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use rf_link::{Fingerprint, Identity, Link, LinkError, RelayService, Waker};

/// 有中继兜底时，每个局域网直连候选的快速尝试超时。
const DIRECT_FAST_TIMEOUT: Duration = Duration::from_millis(1200);
/// Happy-Eyeballs 错峰等待：首选局域网地址先拨号 150ms，避免同局域网多网卡同时向被控端发起重复竞争连接。
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(150);

/// 经中继连接的兜底目标。
#[derive(Clone)]
pub struct RelayTarget {
    /// 中继地址（含端口）。
    pub addr: String,
    /// 目标服务类型。
    pub service: RelayService,
    /// 可选访问口令。
    pub token: Option<String>,
}

impl std::fmt::Debug for RelayTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayTarget")
            .field("addr", &self.addr)
            .field("service", &self.service)
            .field("has_token", &self.token.is_some())
            .finish()
    }
}

/// 由上层注入的 Git Issue 跨网连接器（先尝试 STUN + UDP P2P 打洞，再尝试可选中继，最终兜底 Git 密文通道）。
pub type GitConnector = Box<
    dyn FnOnce(Arc<Identity>, Fingerprint, Option<Waker>, Option<RelayTarget>) -> Result<Link, LinkError>
        + Send,
>;

/// 拼接主机地址与端口，自动为裸 IPv6 地址加方括号。
pub fn format_host_port(host: &str, port: u16) -> Option<String> {
    let h = host.trim();
    if h.is_empty() {
        return None;
    }
    if h.starts_with('[') {
        if h.ends_with(']') {
            Some(format!("{h}:{port}"))
        } else {
            Some(h.to_owned())
        }
    } else if h.contains(':') {
        Some(format!("[{h}]:{port}"))
    } else {
        Some(format!("{h}:{port}"))
    }
}

/// 补全默认端口；空地址返回 None。支持 IPv4、主机名和 IPv6（带或不带方括号）。
pub fn normalize_addr(input: &str, default_port: u16) -> Option<String> {
    let addr = input.trim();
    if addr.is_empty() {
        return None;
    }
    // 不带端口的 IPv4/主机名，或带方括号的 IPv6。
    if !addr.contains(':') || addr.ends_with(']') {
        return Some(format!("{addr}:{default_port}"));
    }
    // 不带方括号的 IPv6。
    if addr.matches(':').count() > 1 && !addr.starts_with('[') {
        return Some(format!("[{addr}]:{default_port}"));
    }
    Some(addr.to_owned())
}

/// 正在建立的连接。
#[derive(Debug)]
pub struct Connecting {
    /// 结果。
    pub rx: Receiver<Result<Link, LinkError>>,
    /// 连接的地址（按 IP 连接时用于记住设备；连接账号中的设备时为空）。
    pub addr: String,
}

/// 在后台线程中依次尝试直连地址，第一个成功的即为结果。`expected` 为对方的公钥指纹
/// （已知设备）；为 None 时首次连接，双方核对验证码。
pub fn connect_in_background(
    targets: Vec<String>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    connect_with_relay(targets, None, identity, expected, waker, remember_as)
}

/// 优先尝试局域网/直连地址；全部失败且提供了中继与目标指纹时，自动改走零信任密文中继。
pub fn connect_with_relay(
    targets: Vec<String>,
    relay: Option<RelayTarget>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    connect_smart(targets, relay, None, identity, expected, waker, remember_as)
}

fn try_direct_targets(
    targets: &[String],
    has_fallback: bool,
    identity: &Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: &Option<Waker>,
) -> Result<Link, LinkError> {
    if targets.is_empty() {
        return Err(LinkError::Closed);
    }
    if targets.len() == 1 {
        let t = &targets[0];
        return if has_fallback {
            rf_link::connect_with_timeout(
                t,
                DIRECT_FAST_TIMEOUT,
                identity,
                expected,
                waker.clone(),
            )
        } else {
            rf_link::connect(t, identity, expected, waker.clone())
        };
    }
    // Happy-Eyeballs 错峰竞速：先拨最高优先级地址（同网段局域网 IPv4），在 150ms 内成功则不再拨次选地址，
    // 彻底消除多网卡/双栈同时完成 TLS 握手与被控端单连接槽竞争的问题；若首选失败或较慢再并发竞速其余地址。
    let (rtx, rrx) = mpsc::channel();
    let won = Arc::new(AtomicBool::new(false));
    let spawn_dial = |target: String,
                      id: Arc<Identity>,
                      w: Option<Waker>,
                      tx: mpsc::Sender<Result<Link, LinkError>>,
                      won: Arc<AtomicBool>| {
        let _ = thread::Builder::new()
            .name("rf-dial".to_owned())
            .spawn(move || {
                if won.load(Ordering::Acquire) {
                    return;
                }
                let res = if has_fallback {
                    rf_link::connect_with_timeout(
                        &target,
                        DIRECT_FAST_TIMEOUT,
                        &id,
                        expected,
                        w,
                    )
                } else {
                    rf_link::connect(&target, &id, expected, w)
                };
                match res {
                    Ok(link) => {
                        if won.swap(true, Ordering::AcqRel) {
                            // 已有其他候选地址胜出，立即关闭本条多余连接。
                            link.close();
                        } else if tx.send(Ok(link)).is_err() {
                            // 接收端已放弃。
                        }
                    }
                    Err(e) => {
                        if !won.load(Ordering::Acquire) {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            });
    };

    let count = targets.len().min(6);
    spawn_dial(
        targets[0].clone(),
        identity.clone(),
        waker.clone(),
        rtx.clone(),
        won.clone(),
    );
    let mut last_err = LinkError::Closed;
    let mut received = 0usize;
    match rrx.recv_timeout(HAPPY_EYEBALLS_STAGGER) {
        Ok(Ok(link)) => return Ok(link),
        Ok(Err(e)) => {
            last_err = e;
            received += 1;
        }
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => return Err(last_err),
    }
    for t in targets.iter().skip(1).take(count - 1) {
        spawn_dial(
            t.clone(),
            identity.clone(),
            waker.clone(),
            rtx.clone(),
            won.clone(),
        );
    }
    drop(rtx);
    while received < count {
        match rrx.recv() {
            Ok(Ok(link)) => return Ok(link),
            Ok(Err(e)) => {
                last_err = e;
                received += 1;
            }
            Err(_) => break,
        }
    }
    Err(last_err)
}

/// 智能跨网建连：
/// 1. 局域网 IPv4 / VPN / 公网 IPv6 并发直连竞速；
/// 2. Git Issue 信令 + STUN + UDP P2P 打洞（优先于中继与 Git 兜底）；
/// 3. 已配置的零信任密文中继；
/// 4. Git Issue 评论端到端密文通道终极兜底。
pub fn connect_smart(
    targets: Vec<String>,
    relay: Option<RelayTarget>,
    git_connector: Option<GitConnector>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rf-session-connect".to_owned())
        .spawn(move || {
            let has_fallback = (relay.is_some() || git_connector.is_some()) && expected.is_some();
            let mut result =
                try_direct_targets(&targets, has_fallback, &identity, expected, &waker);
            if result.is_err()
                && let Some(target_fp) = expected
            {
                if let Some(git_fn) = git_connector {
                    result = git_fn(identity.clone(), target_fp, waker.clone(), relay);
                } else if let Some(r) = relay {
                    result = rf_link::connect_via_relay(
                        &r.addr,
                        target_fp,
                        r.service,
                        r.token.as_deref(),
                        &identity,
                        waker.clone(),
                    );
                }
            }
            let _ = tx.send(result);
            if let Some(w) = waker {
                w();
            }
        })?;
    Ok(Connecting {
        rx,
        addr: remember_as,
    })
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use rf_link::{PathKind, RelayConfig, RelayServer, RelayStandby};

    use super::*;

    #[test]
    fn address_gets_default_port() {
        let n = |s| normalize_addr(s, 47801);
        assert_eq!(n(" 192.168.1.20 ").as_deref(), Some("192.168.1.20:47801"));
        assert_eq!(n("192.168.1.20:9000").as_deref(), Some("192.168.1.20:9000"));
        assert_eq!(n("mac-mini.local").as_deref(), Some("mac-mini.local:47801"));
        assert_eq!(n("fe80::1").as_deref(), Some("[fe80::1]:47801"));
        assert_eq!(n("[fe80::1]").as_deref(), Some("[fe80::1]:47801"));
        assert_eq!(n("[fe80::1]:9000").as_deref(), Some("[fe80::1]:9000"));
        assert_eq!(n("  "), None);
    }

    #[test]
    fn unreachable_direct_falls_back_to_relay() {
        let relay = RelayServer::start(RelayConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..RelayConfig::default()
        })
        .unwrap();
        let relay_addr = relay.local_addr().to_string();
        let agent_id = Arc::new(Identity::generate().unwrap());
        let ctl_id = Arc::new(Identity::generate().unwrap());
        let (tx, rx) = mpsc::channel();
        let standby = RelayStandby::start(
            relay_addr.clone(),
            RelayService::Desktop,
            None,
            agent_id.clone(),
            tx,
            None,
        )
        .unwrap();
        for _ in 0..100 {
            if standby.is_connected() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(standby.is_connected());

        // 127.0.0.1:1 立即连接拒绝，应自动回退到中继并完成端到端认证。
        let connecting = connect_with_relay(
            vec!["127.0.0.1:1".to_owned()],
            Some(RelayTarget {
                addr: relay_addr,
                service: RelayService::Desktop,
                token: None,
            }),
            ctl_id.clone(),
            Some(agent_id.fingerprint()),
            None,
            String::new(),
        )
        .unwrap();
        let ctl = connecting.rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let agent = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ctl.path_kind(), PathKind::Relay);
        assert_eq!(ctl.peer_fingerprint(), agent_id.fingerprint());
        assert_eq!(agent.peer_fingerprint(), ctl_id.fingerprint());
    }
}
