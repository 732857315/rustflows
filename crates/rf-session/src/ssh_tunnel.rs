//! 经 RustFlows 加密路径转发的受限 SSH 隧道（README §7.2）。
//!
//! 安全不变量：
//! - 被控端只允许转发到本机回环地址（`127.0.0.1` 或 `::1`），防止 agent 成为通用内网跳板；
//! - 转发需要明确授予 `Capability::SshForward`，不会因设备配对自动开放；
//! - 外层由 `rf-link` TLS 1.3 + 公钥指纹固定保护（直连或盲中继）；
//! - 内层由标准 OpenSSH 独立校验 `known_hosts` 主机密钥（不使用 `StrictHostKeyChecking=no`）。

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_core::{ControllerOutput, ControllerSession};
use rf_link::{ChannelKind, Link, LinkEvent, PathKind};
use rf_proto::{Capability, CapabilitySet};

use crate::wire;

const CHUNK_SIZE: usize = 32 * 1024;
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(15);

/// 严格校验为本机回环地址的转发目标（例如 `127.0.0.1:22` 或 `[::1]:22`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LoopbackAddr(SocketAddr);

impl LoopbackAddr {
    /// 解析并校验地址必须是回环 IP 且端口非 0。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let addr = if let Ok(port) = trimmed.parse::<u16>() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
        } else {
            trimmed
                .parse::<SocketAddr>()
                .map_err(|_| format!("无效的 SSH 回环目标：{trimmed}（示例：127.0.0.1:22）"))?
        };
        Self::new(addr)
    }

    /// 构造并校验回环地址。
    pub fn new(addr: SocketAddr) -> Result<Self, String> {
        if !addr.ip().is_loopback() {
            return Err(format!(
                "安全策略拒绝非回环转发目标 {addr}：仅允许 127.0.0.1 或 ::1"
            ));
        }
        if addr.port() == 0 {
            return Err("转发目标端口不能为 0".to_owned());
        }
        Ok(Self(addr))
    }

    /// 底层回环地址。
    pub const fn socket_addr(self) -> SocketAddr {
        self.0
    }
}

/// 被控端受限 SSH 转发器：连接本机回环 sshd 并与 `ChannelKind::Terminal` 双向桥接。
pub(crate) struct AgentSshForwarder {
    tcp: TcpStream,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AgentSshForwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSshForwarder")
            .field("peer", &self.tcp.peer_addr().ok())
            .finish_non_exhaustive()
    }
}

impl AgentSshForwarder {
    /// 连接到已批准的本机回环 SSH 端口，并把收到的字节发往 `ChannelKind::Terminal`。
    pub(crate) fn connect(target: LoopbackAddr, link: Arc<Link>) -> io::Result<Self> {
        let tcp = TcpStream::connect_timeout(&target.socket_addr(), DIAL_TIMEOUT)?;
        tcp.set_nodelay(true)?;
        let mut read_tcp = tcp.try_clone()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let reader = thread::Builder::new()
            .name("rf-ssh-fwd-read".to_owned())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK_SIZE];
                while !flag.load(Ordering::SeqCst) {
                    match read_tcp.read(&mut buf) {
                        Ok(0) => {
                            let _ = link.send(ChannelKind::Terminal, Vec::new());
                            break;
                        }
                        Ok(n) => {
                            if link.send(ChannelKind::Terminal, buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            let _ = link.send(ChannelKind::Terminal, Vec::new());
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            tcp,
            stop,
            reader: Some(reader),
        })
    }

    /// 把控制端发来的终端字节写入本机回环 sshd；空载荷表示对端写入结束。
    pub(crate) fn on_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            let _ = self.tcp.shutdown(Shutdown::Write);
        } else if self.tcp.write_all(data).is_err() {
            let _ = self.tcp.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for AgentSshForwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tcp.shutdown(Shutdown::Both);
        if let Some(t) = self.reader.take() {
            crate::agent::join_bounded(t, Duration::from_millis(250));
        }
    }
}

/// 控制端本地回环代理：先经 `rf-link` 完成 `SshForward` 授权，再在 `127.0.0.1:0` 暴露给 OpenSSH。
pub struct LocalSshProxy {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    link: Arc<Link>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for LocalSshProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSshProxy")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl LocalSshProxy {
    /// 完成 `SshForward` 会话握手并在本机回环开启一次性代理端口，供 OpenSSH 连接。
    pub fn open(link: Arc<Link>) -> Result<Self, String> {
        let mut session = ControllerSession::new(
            crate::controller_config_for(
                link.path_kind(),
                CapabilitySet::EMPTY.with(Capability::SshForward),
            ),
            0,
        );
        let consent_limit = if link.path_kind() == PathKind::Git {
            Duration::from_secs(60)
        } else {
            CONSENT_TIMEOUT
        };
        let start = Instant::now();
        let mut active = false;
        let mut granted = CapabilitySet::EMPTY;
        let mut closed_reason = None;

        let pump = |s: &mut ControllerSession,
                    active: &mut bool,
                    granted: &mut CapabilitySet,
                    closed: &mut Option<String>| {
            while let Some(out) = s.poll_output() {
                match out {
                    ControllerOutput::SendControl(m) => wire::send_control(&link, &m),
                    ControllerOutput::SendInput(m) => wire::send_input(&link, &m),
                    ControllerOutput::Activated { granted: g, .. } => {
                        *active = true;
                        *granted = g;
                    }
                    ControllerOutput::Closed { reason } => {
                        *closed = Some(crate::close_text(reason));
                    }
                    ControllerOutput::AwaitingConsent | ControllerOutput::InputReset { .. } => {}
                }
            }
        };

        pump(&mut session, &mut active, &mut granted, &mut closed_reason);
        while !active && closed_reason.is_none() {
            if start.elapsed() > consent_limit {
                return Err("等待对方授权 SSH 转发超时".to_owned());
            }
            let now = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            match link.recv_timeout(Duration::from_millis(50)) {
                Some(LinkEvent::Frame {
                    kind: ChannelKind::Control,
                    payload,
                }) => {
                    if let Some(m) = wire::decode_control(&payload) {
                        session.handle_control(now, m);
                    }
                }
                Some(LinkEvent::Closed(why)) => {
                    return Err(format!("加密通道在授权前断开：{why}"));
                }
                Some(LinkEvent::Frame { .. }) | None => {
                    session.handle_timeout(now);
                }
            }
            pump(&mut session, &mut active, &mut granted, &mut closed_reason);
        }
        if let Some(why) = closed_reason {
            return Err(why);
        }
        if !granted.contains(Capability::SshForward) {
            return Err("对方未开启或未授予 SSH 转发能力".to_owned());
        }

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map_err(|e| format!("无法绑定本地回环端口：{e}"))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| format!("无法获取本地端口：{e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let link_bg = link.clone();
        let worker = thread::Builder::new()
            .name("rf-ssh-proxy".to_owned())
            .spawn(move || proxy_loop(listener, link_bg, flag))
            .map_err(|e| e.to_string())?;

        Ok(Self {
            local_addr,
            stop,
            link,
            worker: Some(worker),
        })
    }

    /// 本地回环监听地址（供 OpenSSH 连接）。
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for LocalSshProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.link.close();
        let _ = TcpStream::connect_timeout(&self.local_addr, Duration::from_millis(100));
        if let Some(t) = self.worker.take() {
            crate::agent::join_bounded(t, Duration::from_millis(250));
        }
    }
}

fn proxy_loop(listener: TcpListener, link: Arc<Link>, stop: Arc<AtomicBool>) {
    let Ok((mut tcp, _)) = listener.accept() else {
        return;
    };
    if stop.load(Ordering::SeqCst) {
        return;
    }
    let _ = tcp.set_nodelay(true);
    let Ok(mut read_tcp) = tcp.try_clone() else {
        return;
    };
    let link_up = link.clone();
    let flag_up = stop.clone();
    let up = thread::Builder::new()
        .name("rf-ssh-proxy-up".to_owned())
        .spawn(move || {
            let mut buf = vec![0u8; CHUNK_SIZE];
            while !flag_up.load(Ordering::SeqCst) {
                match read_tcp.read(&mut buf) {
                    Ok(0) => {
                        let _ = link_up.send(ChannelKind::Terminal, Vec::new());
                        break;
                    }
                    Ok(n) => {
                        if link_up
                            .send(ChannelKind::Terminal, buf[..n].to_vec())
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

    while !stop.load(Ordering::SeqCst) {
        match link.recv_timeout(Duration::from_millis(50)) {
            Some(LinkEvent::Frame {
                kind: ChannelKind::Terminal,
                payload,
            }) => {
                if payload.is_empty() {
                    let _ = tcp.shutdown(Shutdown::Write);
                    break;
                }
                if tcp.write_all(&payload).is_err() {
                    break;
                }
            }
            Some(LinkEvent::Closed(_)) => break,
            Some(LinkEvent::Frame { .. }) | None => {}
        }
    }
    let _ = tcp.shutdown(Shutdown::Both);
    link.close();
    if let Ok(h) = up {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, AgentOptions};
    use rf_link::{Identity, RelayConfig, RelayServer, RelayService, connect_via_relay};
    use rf_platform::{BackendInfo, Permission, PermissionState, PlatformBackend};

    struct HeadlessBackend;
    impl PlatformBackend for HeadlessBackend {
        fn info(&self) -> BackendInfo {
            BackendInfo::unimplemented("headless-test")
        }
        fn permission(&self, _p: Permission) -> PermissionState {
            PermissionState::Unsupported
        }
    }

    #[test]
    fn loopback_policy_rejects_non_loopback_and_zero_port() {
        assert!(LoopbackAddr::parse("127.0.0.1:22").is_ok());
        assert!(LoopbackAddr::parse("[::1]:2222").is_ok());
        assert_eq!(
            LoopbackAddr::parse("22").unwrap().socket_addr(),
            SocketAddr::from(([127, 0, 0, 1], 22))
        );
        assert!(LoopbackAddr::parse("192.168.1.10:22").is_err());
        assert!(LoopbackAddr::parse("0.0.0.0:22").is_err());
        assert!(LoopbackAddr::parse("8.8.8.8:22").is_err());
        assert!(LoopbackAddr::parse("127.0.0.1:0").is_err());
    }

    #[test]
    fn ssh_tunnel_roundtrips_over_blind_relay() {
        // 1. 模拟本机回环上的 sshd（回显收到的字节）。
        let mock_sshd = TcpListener::bind("127.0.0.1:0").unwrap();
        let sshd_addr = LoopbackAddr::new(mock_sshd.local_addr().unwrap()).unwrap();
        let sshd_thread = thread::spawn(move || {
            let (mut s, _) = mock_sshd.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).unwrap();
            s.write_all(b"SSH-2.0-Mock ").unwrap();
            s.write_all(&buf[..n]).unwrap();
        });

        // 2. 启动盲中继与启用 SshForward 的被控端。
        let relay = RelayServer::start(RelayConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..RelayConfig::default()
        })
        .unwrap();
        let relay_addr = relay.local_addr().to_string();
        let agent_id = Arc::new(Identity::generate().unwrap());
        let ctl_id = Identity::generate().unwrap();

        let mut agent = Agent::new(AgentOptions {
            grantable: CapabilitySet::EMPTY.with(Capability::SshForward),
            required: Capability::SshForward,
            thread_name: "rf-ssh-test-agent",
        })
        .with_ssh_forward(sshd_addr);
        agent.start(&agent_id, None, 0);
        agent.sync_relay(
            agent_id.clone(),
            None,
            RelayService::Terminal,
            Some(relay_addr.clone()),
            None,
        );
        for _ in 0..100 {
            if agent.relay_connected() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(agent.relay_connected());

        // 3. 后台驱动被控端自动同意（模拟同账号/无人值守策略）。
        let stop_agent = Arc::new(AtomicBool::new(false));
        let stop_flag = stop_agent.clone();
        let agent_thread = thread::spawn(move || {
            let backend = HeadlessBackend;
            while !stop_flag.load(Ordering::SeqCst) {
                agent.tick(&backend);
                if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
                    agent.decide(true, &backend);
                }
                thread::sleep(Duration::from_millis(10));
            }
            agent.stop();
        });

        // 4. 控制端经盲中继建立隧道并通过本地回环端口收发 SSH 字节。
        let link = Arc::new(
            connect_via_relay(
                &relay_addr,
                agent_id.fingerprint(),
                RelayService::Terminal,
                None,
                &ctl_id,
                None,
            )
            .unwrap(),
        );
        let proxy = LocalSshProxy::open(link).unwrap();
        let mut client = TcpStream::connect(proxy.local_addr()).unwrap();
        client.write_all(b"hello-sshd").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).unwrap();
        assert_eq!(resp, b"SSH-2.0-Mock hello-sshd");

        drop(proxy);
        stop_agent.store(true, Ordering::SeqCst);
        agent_thread.join().unwrap();
        sshd_thread.join().unwrap();
    }
}
