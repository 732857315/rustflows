//! 设备自检。
//!
//! 在本进程内让控制端和被控端会话经由真实的长度前缀分帧与 protobuf 编解码互相通信，
//! 验证协议核心在当前平台和 CPU 上的行为。不使用网络，也不调用平台 API。

use std::fmt;
use std::time::Instant;

use bytes::BytesMut;
use rf_core::{
    AgentConfig, AgentOutput, AgentSession, ConsentDecision, ControllerConfig, ControllerOutput,
    ControllerSession, LeaseArbiter, SendInputError, SessionId, event_to_wire,
};
use rf_input::{HidUsage, InputEvent};
use rf_proto::msg::{CloseReason, InputMessage, input_message::Body as Input};
use rf_proto::{
    Capability, CapabilitySet, ChannelKind, FrameDecoder, FrameError, decode_message,
    encode_message,
};

/// 单项检查结果。
#[derive(Debug, Clone)]
pub struct Check {
    /// 检查名称。
    pub name: &'static str,
    /// 是否通过。
    pub passed: bool,
    /// 说明。
    pub detail: String,
}

/// 自检报告。
#[derive(Debug, Clone)]
pub struct SelfTestReport {
    /// 各项检查。
    pub checks: Vec<Check>,
    /// 总用时（微秒）。
    pub elapsed_us: u128,
}

impl SelfTestReport {
    /// 是否全部通过。
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|c| c.passed)
    }

    /// 一行摘要，例如 `7/7 项通过，用时 120 微秒`。
    pub fn summary(&self) -> String {
        let passed = self.checks.iter().filter(|c| c.passed).count();
        format!(
            "{passed}/{} 项通过，用时 {} 微秒",
            self.checks.len(),
            self.elapsed_us
        )
    }
}

impl fmt::Display for SelfTestReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let passed = self.checks.iter().filter(|c| c.passed).count();
        writeln!(
            f,
            "协议核心自检：{passed}/{} 项通过，用时 {} 微秒",
            self.checks.len(),
            self.elapsed_us
        )?;
        for c in &self.checks {
            let mark = if c.passed { "通过" } else { "失败" };
            writeln!(f, "[{mark}] {}：{}", c.name, c.detail)?;
        }
        Ok(())
    }
}

type Outcome = Result<String, String>;
type CheckFn = fn() -> Outcome;

/// 运行全部检查。
pub fn run_selftest() -> SelfTestReport {
    let start = Instant::now();
    let cases: [(&'static str, CheckFn); 7] = [
        ("握手与同意", check_handshake),
        ("输入注入", check_input),
        ("拒绝同意", check_deny),
        ("只读会话", check_read_only),
        ("看门狗", check_watchdog),
        ("断线释放", check_transport_loss),
        ("分帧上限", check_frame_limit),
    ];
    let checks = cases
        .into_iter()
        .map(|(name, f)| match f() {
            Ok(detail) => Check {
                name,
                passed: true,
                detail,
            },
            Err(detail) => Check {
                name,
                passed: false,
                detail,
            },
        })
        .collect();
    SelfTestReport {
        checks,
        elapsed_us: start.elapsed().as_micros(),
    }
}

fn view() -> CapabilitySet {
    CapabilitySet::EMPTY.with(Capability::View)
}

fn view_input() -> CapabilitySet {
    view().with(Capability::Input)
}

fn ensure(cond: bool, msg: &str) -> Result<(), String> {
    if cond { Ok(()) } else { Err(msg.to_owned()) }
}

/// 一个方向上的一条逻辑通道。
struct Wire {
    kind: ChannelKind,
    dec: FrameDecoder,
}

impl Wire {
    fn new(kind: ChannelKind) -> Self {
        Self {
            kind,
            dec: FrameDecoder::for_channel(kind),
        }
    }

    fn carry<M: prost::Message + Default>(&mut self, msg: &M) -> Result<M, String> {
        let mut buf = BytesMut::new();
        encode_message(msg, self.kind, &mut buf).map_err(|e| format!("编码失败：{e}"))?;
        self.dec.push(&buf).map_err(|e| format!("分帧失败：{e}"))?;
        let frame = self
            .dec
            .next_frame()
            .map_err(|e| format!("分帧失败：{e}"))?
            .ok_or("帧不完整")?;
        decode_message(frame).map_err(|e| format!("解码失败：{e}"))
    }
}

/// 进程内的控制端 ↔ 被控端回环。
struct Loopback {
    now: u64,
    arbiter: LeaseArbiter,
    agent: AgentSession,
    ctl: ControllerSession,
    c2a_control: Wire,
    c2a_input: Wire,
    a2c_control: Wire,
    /// 为 true 时控制端的输入流停滞（消息被丢弃），用于模拟路径故障。
    stall_input: bool,
    injected: Vec<InputEvent>,
    prompted: bool,
    agent_active: bool,
    ctl_active: bool,
    agent_closed: Option<CloseReason>,
    ctl_closed: Option<CloseReason>,
}

impl Loopback {
    fn new() -> Result<Self, String> {
        let mut l = Self {
            now: 0,
            arbiter: LeaseArbiter::new(),
            agent: AgentSession::new(SessionId(1), AgentConfig::default(), 0),
            ctl: ControllerSession::new(ControllerConfig::default(), 0),
            c2a_control: Wire::new(ChannelKind::Control),
            c2a_input: Wire::new(ChannelKind::Input),
            a2c_control: Wire::new(ChannelKind::Control),
            stall_input: false,
            injected: Vec::new(),
            prompted: false,
            agent_active: false,
            ctl_active: false,
            agent_closed: None,
            ctl_closed: None,
        };
        l.pump()?;
        Ok(l)
    }

    fn pump(&mut self) -> Result<(), String> {
        for _ in 0..10_000 {
            let mut progressed = false;
            while let Some(o) = self.ctl.poll_output() {
                progressed = true;
                match o {
                    ControllerOutput::SendControl(m) => {
                        let m = self.c2a_control.carry(&m)?;
                        self.agent.handle_control(self.now, m);
                    }
                    ControllerOutput::SendInput(m) => {
                        let m = self.c2a_input.carry(&m)?;
                        if !self.stall_input {
                            self.agent.handle_input(self.now, m);
                        }
                    }
                    ControllerOutput::Activated { .. } => self.ctl_active = true,
                    ControllerOutput::Closed { reason } => self.ctl_closed = Some(reason),
                    ControllerOutput::AwaitingConsent | ControllerOutput::InputReset { .. } => {}
                }
            }
            while let Some(o) = self.agent.poll_output() {
                progressed = true;
                match o {
                    AgentOutput::SendControl(m) => {
                        let m = self.a2c_control.carry(&m)?;
                        self.ctl.handle_control(self.now, m);
                    }
                    AgentOutput::PromptConsent { .. } => self.prompted = true,
                    AgentOutput::Activated { .. } => self.agent_active = true,
                    AgentOutput::Inject(e) => self.injected.push(e),
                    AgentOutput::ReturnLease(lease) => {
                        self.arbiter.release(lease);
                    }
                    AgentOutput::Closed { reason } => self.agent_closed = Some(reason),
                    AgentOutput::DismissConsent => {}
                }
            }
            if !progressed {
                return Ok(());
            }
        }
        Err("消息循环没有收敛".to_owned())
    }

    fn accept(&mut self, granted: CapabilitySet) -> Result<(), String> {
        let input_lease = if granted.contains(Capability::Input) {
            Some(
                self.arbiter
                    .try_acquire(self.agent.id())
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        self.agent
            .consent(
                self.now,
                ConsentDecision::Accept {
                    granted,
                    input_lease,
                },
            )
            .map_err(|e| e.to_string())?;
        self.pump()
    }

    fn send(&mut self, ev: InputEvent) -> Result<(), String> {
        self.ctl
            .send_input(self.now, ev)
            .map_err(|e| e.to_string())?;
        self.pump()
    }

    fn advance(&mut self, ms: u64) -> Result<(), String> {
        self.now += ms;
        self.ctl.handle_timeout(self.now);
        self.agent.handle_timeout(self.now);
        self.pump()
    }
}

fn check_handshake() -> Outcome {
    let mut l = Loopback::new()?;
    ensure(l.prompted, "被控端没有弹出同意请求")?;
    ensure(!l.agent_active && !l.ctl_active, "同意之前会话已激活")?;
    l.accept(view_input())?;
    ensure(l.agent_active && l.ctl_active, "同意后会话未激活")?;
    Ok(format!("双方激活，授予 {}", l.ctl.granted()))
}

fn check_input() -> Outcome {
    let mut l = Loopback::new()?;
    l.accept(view_input())?;
    l.send(InputEvent::key_down(HidUsage::A))?;
    l.send(InputEvent::key_up(HidUsage::A))?;
    ensure(
        l.injected
            == [
                InputEvent::key_down(HidUsage::A),
                InputEvent::key_up(HidUsage::A),
            ],
        "注入的事件与发送的不一致",
    )?;
    Ok("按下与松开按序注入".to_owned())
}

fn check_deny() -> Outcome {
    let mut l = Loopback::new()?;
    l.agent
        .consent(l.now, ConsentDecision::Deny)
        .map_err(|e| e.to_string())?;
    l.pump()?;
    ensure(
        l.agent_closed == Some(CloseReason::ConsentDenied)
            && l.ctl_closed == Some(CloseReason::ConsentDenied),
        "拒绝后双方没有以 ConsentDenied 关闭",
    )?;
    ensure(!l.agent_active && !l.ctl_active, "拒绝后会话仍被激活")?;
    Ok("双方关闭，会话从未激活".to_owned())
}

fn check_read_only() -> Outcome {
    let mut l = Loopback::new()?;
    l.accept(view())?;
    ensure(
        l.ctl.send_input(l.now, InputEvent::key_down(HidUsage::A))
            == Err(SendInputError::NotGranted),
        "控制端允许了未授权的输入",
    )?;
    let forged = InputMessage {
        body: Some(Input::Event(event_to_wire(
            1,
            &InputEvent::key_down(HidUsage::A),
        ))),
    };
    l.agent.handle_input(l.now, forged);
    l.pump()?;
    ensure(l.injected.is_empty(), "只读会话注入了输入")?;
    ensure(
        l.agent.stats().dropped_unauthorized == 1,
        "伪造输入没有被计数",
    )?;
    Ok("伪造输入在被控端丢弃并计数".to_owned())
}

fn check_watchdog() -> Outcome {
    let mut l = Loopback::new()?;
    l.accept(view_input())?;
    l.send(InputEvent::key_down(HidUsage::LEFT_SHIFT))?;
    l.stall_input = true;
    for _ in 0..4 {
        l.advance(250)?;
    }
    ensure(
        l.injected.last() == Some(&InputEvent::key_up(HidUsage::LEFT_SHIFT)),
        "输入停滞后按住的键没有被释放",
    )?;
    ensure(l.agent.stats().watchdog_expirations == 1, "看门狗没有触发")?;
    Ok(format!("输入停滞 {} 毫秒后释放 Shift", l.now))
}

fn check_transport_loss() -> Outcome {
    let mut l = Loopback::new()?;
    l.accept(view_input())?;
    l.send(InputEvent::key_down(HidUsage::A))?;
    l.agent.transport_lost();
    l.pump()?;
    ensure(
        l.injected.last() == Some(&InputEvent::key_up(HidUsage::A)),
        "断线后按住的键没有被释放",
    )?;
    ensure(l.arbiter.holder().is_none(), "断线后输入租约没有交还")?;
    Ok("释放全部按键并交还输入租约".to_owned())
}

fn check_frame_limit() -> Outcome {
    let mut dec = FrameDecoder::for_channel(ChannelKind::Input);
    let declared: u32 = 1 << 30;
    match dec.push(&declared.to_be_bytes()) {
        Err(FrameError::TooLong { .. }) if dec.buffered() == 0 => {
            Ok("声明 1 GiB 的帧在分配内存前被拒绝".to_owned())
        }
        Err(e) => Err(format!("错误类型不符：{e}")),
        Ok(()) => Err("超长帧被接受".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_checks_pass_on_host() {
        let report = run_selftest();
        assert!(report.passed(), "{report}");
        assert_eq!(report.checks.len(), 7);
    }
}
