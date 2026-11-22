//! 被控端：监听加密连接，每次连接都需要本机用户同意，同意后把收到的键鼠注入本机。
//!
//! - 同一时间只允许一个控制端（rf-core 输入租约）；已有会话时新的连接直接关闭；
//! - 输入经 rf-core 会话的序号检查、看门狗和按键账本后才注入；断线、超时或会话结束时释放全部按键；
//! - 授予的能力 = 对方请求 ∩ 本机系统允许 ∩ {键鼠}。

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rf_core::{AgentConfig, AgentOutput, AgentSession, ConsentDecision, LeaseArbiter, SessionId};
use rf_input::InputEvent;
use rf_link::{ChannelKind, Identity, Link, LinkEvent, Listener, Waker};
use rf_platform::{InputInjector, Os, PlatformBackend};
use rf_proto::msg::CloseReason;
use rf_proto::{Capability, CapabilitySet};

use crate::controller::close_text;
use crate::layout::{Screen, local_screens};
use crate::wire;

/// 默认监听端口。
pub(crate) const DEFAULT_PORT: u16 = 47801;

/// 被控期间检查本机显示器变化的间隔。
const DISPLAY_POLL: Duration = Duration::from_secs(2);

struct ListenerHandle {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 连接一次自己，唤醒阻塞在 accept 上的线程。
        let _ = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], self.addr.port())));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 一个控制端连接。
pub(crate) struct AgentConn {
    link: Link,
    session: AgentSession,
    start: Instant,
    injector: Option<Box<dyn InputInjector>>,
    pub(crate) prompt: Option<CapabilitySet>,
    pub(crate) active: bool,
    pub(crate) injected: u64,
    /// 对方是本账号的设备时为它的名称（已直接允许）。
    pub(crate) trusted: Option<String>,
    /// 承载断开的原因，用于提示。
    lost: Option<String>,
    /// 本机全部显示器，会话激活后告知控制端，变化时再次告知。
    displays: Vec<Screen>,
    displays_polled: Instant,
}

impl AgentConn {
    pub(crate) fn peer_fingerprint(&self) -> rf_link::Fingerprint {
        self.link.peer_fingerprint()
    }

    /// 本连接的验证码，与控制端显示的相同。
    pub(crate) fn code(&self) -> String {
        self.link.verification_code()
    }

    pub(crate) fn remote(&self) -> String {
        self.link.remote_addr().ip().to_string()
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }
}

/// 被控端状态。
#[derive(Default)]
pub(crate) struct Agent {
    listener: Option<ListenerHandle>,
    incoming: Option<Receiver<Link>>,
    pub(crate) conn: Option<AgentConn>,
    arbiter: LeaseArbiter,
    next_session: u64,
    pub(crate) message: Option<String>,
    attention: bool,
}

impl Agent {
    pub(crate) fn listening(&self) -> Option<SocketAddr> {
        self.listener.as_ref().map(|l| l.addr)
    }

    pub(crate) fn start(&mut self, identity: &Identity, waker: Option<Waker>, port: u16) {
        if self.listener.is_some() {
            return;
        }
        let listener = match Listener::bind(SocketAddr::from(([0, 0, 0, 0], port)), identity) {
            Ok(l) => l,
            Err(e) => {
                self.message = Some(format!("无法监听端口 {port}：{e}"));
                return;
            }
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(e) => {
                self.message = Some(e.to_string());
                return;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name("rf-kvm-listen".to_owned())
            .spawn(move || {
                while !flag.load(Ordering::SeqCst) {
                    // 握手失败（端口扫描、指纹不符等）只影响这一个连接。
                    if let Ok(link) = listener.accept(waker.clone()) {
                        if flag.load(Ordering::SeqCst) || tx.send(link).is_err() {
                            break;
                        }
                        if let Some(w) = &waker {
                            w();
                        }
                    }
                }
            });
        match thread {
            Ok(t) => {
                self.listener = Some(ListenerHandle {
                    stop,
                    addr,
                    thread: Some(t),
                });
                self.incoming = Some(rx);
                self.message = None;
            }
            Err(e) => self.message = Some(e.to_string()),
        }
    }

    pub(crate) fn stop(&mut self) {
        self.disconnect();
        self.listener = None;
        self.incoming = None;
    }

    /// 本机用户的决定。
    pub(crate) fn decide(&mut self, allow: bool, platform: &dyn PlatformBackend) {
        let Some(conn) = &mut self.conn else {
            return;
        };
        let Some(requested) = conn.prompt.take() else {
            return;
        };
        conn.displays = local_screens(platform);
        conn.displays_polled = Instant::now();
        if !allow {
            let now = conn.now();
            let _ = conn.session.consent(now, ConsentDecision::Deny);
        } else {
            let granted = requested
                .intersection(Os::current().agent_capability_ceiling())
                .intersection(CapabilitySet::EMPTY.with(Capability::Input));
            let injector = if granted.contains(Capability::Input) {
                match platform.input_injector() {
                    Ok(i) => Some(i),
                    Err(e) => {
                        self.message = Some(format!("无法注入键鼠：{e}"));
                        None
                    }
                }
            } else {
                None
            };
            // 创建注入器可能较慢：在它之后再取时间，避免看门狗以过时的时间起算而误触发。
            let now = conn.now();
            match (injector, self.arbiter.try_acquire(conn.session.id())) {
                (Some(inj), Ok(lease)) => {
                    conn.injector = Some(inj);
                    if let Err(e) = conn.session.consent(
                        now,
                        ConsentDecision::Accept {
                            granted,
                            input_lease: Some(lease),
                        },
                    ) {
                        if let Some(l) = e.lease {
                            self.arbiter.release(l);
                        }
                        let _ = conn.session.consent(now, ConsentDecision::Deny);
                    }
                }
                (_, Ok(lease)) => {
                    self.arbiter.release(lease);
                    let _ = conn.session.consent(now, ConsentDecision::Deny);
                }
                (_, Err(_)) => {
                    let _ = conn.session.consent(now, ConsentDecision::Deny);
                }
            }
        }
        self.pump();
    }

    /// 本机主动断开当前控制端。
    pub(crate) fn disconnect(&mut self) {
        if let Some(conn) = &mut self.conn {
            conn.session.close(CloseReason::LocalDisconnect);
        }
        self.pump();
        self.conn = None;
    }

    pub(crate) fn take_attention(&mut self) -> bool {
        std::mem::take(&mut self.attention)
    }

    /// 处理新连接、收到的消息、超时，并注入输入。
    pub(crate) fn tick(&mut self, platform: &dyn PlatformBackend) {
        if let Some(rx) = &self.incoming {
            while let Ok(link) = rx.try_recv() {
                if self.conn.is_some() {
                    // 已有控制端：直接关闭新的连接。
                    link.close();
                    continue;
                }
                self.next_session += 1;
                self.message = None;
                let config = AgentConfig {
                    capability_ceiling: Os::current().agent_capability_ceiling(),
                    ..AgentConfig::default()
                };
                self.conn = Some(AgentConn {
                    link,
                    session: AgentSession::new(SessionId(self.next_session), config, 0),
                    start: Instant::now(),
                    injector: None,
                    prompt: None,
                    active: false,
                    injected: 0,
                    trusted: None,
                    lost: None,
                    displays: Vec::new(),
                    displays_polled: Instant::now(),
                });
            }
        }
        if let Some(conn) = &mut self.conn {
            while let Some(event) = conn.link.try_recv() {
                let now = conn.now();
                match event {
                    LinkEvent::Frame {
                        kind: ChannelKind::Control,
                        payload,
                    } => {
                        if let Some(m) = wire::decode_control(&payload) {
                            conn.session.handle_control(now, m);
                        }
                    }
                    LinkEvent::Frame {
                        kind: ChannelKind::Input,
                        payload,
                    } => {
                        if let Some(m) = wire::decode_input(&payload) {
                            conn.session.handle_input(now, m);
                        }
                    }
                    LinkEvent::Frame { .. } => {}
                    LinkEvent::Closed(reason) => {
                        conn.lost = Some(reason);
                        conn.session.transport_lost();
                    }
                }
            }
            let now = conn.now();
            conn.session.handle_timeout(now);
            if conn.active && conn.displays_polled.elapsed() >= DISPLAY_POLL {
                conn.displays_polled = Instant::now();
                let screens = local_screens(platform);
                if !screens.is_empty() && screens != conn.displays {
                    conn.displays = screens;
                    let _ = conn
                        .link
                        .send(ChannelKind::Data, wire::encode_displays(&conn.displays));
                }
            }
        }
        self.pump();
    }

    fn pump(&mut self) {
        let mut finished: Option<(CloseReason, Option<String>)> = None;
        if let Some(conn) = &mut self.conn {
            while let Some(out) = conn.session.poll_output() {
                match out {
                    AgentOutput::SendControl(m) => wire::send_control(&conn.link, &m),
                    AgentOutput::PromptConsent { requested } => {
                        conn.prompt = Some(requested);
                        self.attention = true;
                    }
                    AgentOutput::DismissConsent => conn.prompt = None,
                    AgentOutput::Activated { .. } => {
                        conn.active = true;
                        self.message = None;
                        if !conn.displays.is_empty() {
                            let _ = conn
                                .link
                                .send(ChannelKind::Data, wire::encode_displays(&conn.displays));
                        }
                    }
                    AgentOutput::Inject(event) => {
                        if let Some(inj) = &mut conn.injector {
                            inject(inj.as_mut(), event);
                            conn.injected += 1;
                        }
                    }
                    AgentOutput::ReturnLease(lease) => {
                        self.arbiter.release(lease);
                    }
                    AgentOutput::Closed { reason } => finished = Some((reason, conn.lost.clone())),
                }
            }
        }
        if let Some((reason, lost)) = finished {
            self.message = Some(match lost {
                Some(detail) if reason == CloseReason::TransportLost => {
                    format!("连接中断：{detail}")
                }
                _ => close_text(reason),
            });
            if let Some(conn) = self.conn.take() {
                conn.link.close();
            }
        }
    }
}

fn inject(inj: &mut dyn InputInjector, event: InputEvent) {
    match event {
        InputEvent::Key { usage, pressed } => inj.key(usage.get(), pressed),
        InputEvent::Button { button, pressed } => inj.button(button.to_wire() as u8, pressed),
        InputEvent::PointerAbsolute { display, x, y } => inj.pointer_absolute(display.0, x, y),
        InputEvent::PointerRelative { dx, dy } => inj.pointer_relative(dx, dy),
        InputEvent::Wheel { dx, dy } => inj.wheel(dx, dy),
    }
}
