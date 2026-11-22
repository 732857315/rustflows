//! 被控端会话（sans-IO）。
//!
//! 状态：`AwaitHello → AwaitConsent → Active → Closed`。
//!
//! 安全相关的行为：
//!
//! - 用户同意之前不产出 `Activated`，宿主在此之前不得打开视频、终端或数据流；
//! - 拒绝或超时直接关闭；
//! - 没有 input 能力或没有输入租约时，输入在这里丢弃并计数，而不只是在 UI 上隐藏；
//! - 看门狗超时、序号缺口、心跳摘要不一致时释放全部按键，暂停注入，
//!   直到控制端用心跳确认这次重置；
//! - 断线、关闭时释放全部按键并交还租约。

use std::collections::VecDeque;

use rf_input::{InjectionLedger, InputEvent, LedgerStats, SeqGate, SeqVerdict, Watchdog};
use rf_proto::msg::{
    CloseReason, ConsentGranted, ControlMessage, Heartbeat, Hello, InputMessage, InputReset,
    InputResetReason, control_message::Body as Control, input_message::Body as Input,
};
use rf_proto::{Capability, CapabilitySet, LocalProtocol, Negotiated};

use crate::convert::event_from_wire;
use crate::lease::{InputLease, SessionId};

/// 被控端会话配置。
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// 本地协议能力。
    pub protocol: LocalProtocol,
    /// 等待 Hello 的时限。
    pub hello_timeout_ms: u64,
    /// 等待本地用户同意的时限。
    pub consent_timeout_ms: u64,
    /// 输入看门狗时限。必须明显大于控制端心跳间隔。
    pub watchdog_timeout_ms: u64,
    pub capability_ceiling: CapabilitySet,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            protocol: LocalProtocol::default(),
            hello_timeout_ms: 10_000,
            consent_timeout_ms: 30_000,
            watchdog_timeout_ms: 1_000,
            capability_ceiling: Capability::ALL.into_iter().collect(),
        }
    }
}

/// 本地用户（或管理员显式配置的无人值守策略）的决定。
#[derive(Debug)]
pub enum ConsentDecision {
    /// 同意，授予 `granted`。授予 input 时必须附带本会话的输入租约。
    Accept {
        /// 授予的能力，必须是请求的子集。
        granted: CapabilitySet,
        /// 输入租约。
        input_lease: Option<InputLease>,
    },
    /// 拒绝。
    Deny,
}

/// 同意决定不合法的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentErrorKind {
    /// 会话当前不在等待同意。
    NotAwaitingConsent,
    /// 授予的能力超出请求。
    GrantExceedsRequest,
    GrantExceedsCeiling,
    /// 授予 input 但没有租约。
    InputWithoutLease,
    /// 附带了租约但没有授予 input。
    LeaseWithoutInput,
    /// 租约属于其他会话。
    LeaseSessionMismatch,
}

/// 同意决定被拒绝。附带的租约原样交还，会话状态不变。
#[derive(Debug, thiserror::Error)]
#[error("consent decision rejected: {kind:?}")]
pub struct ConsentRejected {
    /// 原因。
    pub kind: ConsentErrorKind,
    /// 交还的租约。
    pub lease: Option<InputLease>,
}

/// 被控端会话产出。
#[derive(Debug)]
pub enum AgentOutput {
    /// 在 C 通道上发送。
    SendControl(ControlMessage),
    /// 显示原生同意框。
    PromptConsent {
        /// 请求的能力。
        requested: CapabilitySet,
    },
    /// 关闭同意框（超时或会话已结束）。
    DismissConsent,
    /// 会话激活。宿主此时才可以按 `granted` 打开媒体和数据流，并显示常驻状态指示。
    Activated {
        /// 授予的能力。
        granted: CapabilitySet,
        /// 协商结果。
        negotiated: Negotiated,
    },
    /// 通过平台层注入一个输入事件。
    Inject(InputEvent),
    /// 交还输入租约给 [`crate::LeaseArbiter`]。
    ReturnLease(InputLease),
    /// 会话结束。宿主应关闭全部流并移除状态指示。
    Closed {
        /// 原因。
        reason: CloseReason,
    },
}

/// 被控端计数。所有丢弃都计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentStats {
    /// 未授权 input 时收到的输入消息（只读会话）。
    pub dropped_unauthorized: u64,
    /// 重复序号。
    pub dropped_duplicate: u64,
    /// 暂停注入期间收到的事件。
    pub dropped_suspended: u64,
    /// 过时的心跳（序号或重置确认落后）。
    pub stale_heartbeats: u64,
    /// 序号缺口次数。
    pub sequence_gaps: u64,
    /// 看门狗超时次数。
    pub watchdog_expirations: u64,
    /// 心跳摘要不一致次数。
    pub digest_mismatches: u64,
    /// 注入账本计数。
    pub ledger: LedgerStats,
}

#[derive(Debug)]
struct InputPipeline {
    lease: InputLease,
    gate: SeqGate,
    ledger: InjectionLedger,
    watchdog: Watchdog,
    /// 已发出的重置次数，也是最新的 reset_id。
    resets: u64,
    /// 等待控制端确认重置期间为 true。
    suspended: bool,
}

#[derive(Debug)]
enum State {
    AwaitHello {
        deadline: u64,
    },
    AwaitConsent {
        requested: CapabilitySet,
        negotiated: Negotiated,
        deadline: u64,
    },
    Active {
        granted: CapabilitySet,
    },
    Closed {
        reason: CloseReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    AwaitHello,
    AwaitConsent,
    Active,
    Closed,
}

/// 被控端会话。
#[derive(Debug)]
pub struct AgentSession {
    id: SessionId,
    config: AgentConfig,
    state: State,
    input: Option<InputPipeline>,
    outputs: VecDeque<AgentOutput>,
    stats: AgentStats,
}

impl AgentSession {
    /// 新会话，从 `now` 开始等待 Hello。
    pub fn new(id: SessionId, config: AgentConfig, now: u64) -> Self {
        let deadline = now.saturating_add(config.hello_timeout_ms);
        Self {
            id,
            config,
            state: State::AwaitHello { deadline },
            input: None,
            outputs: VecDeque::new(),
            stats: AgentStats::default(),
        }
    }

    /// 会话标识。
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// 是否已激活。
    pub fn is_active(&self) -> bool {
        self.phase() == Phase::Active
    }

    /// 是否已关闭。
    pub fn is_closed(&self) -> bool {
        self.phase() == Phase::Closed
    }

    /// 生效的能力；未激活时为空。
    pub fn granted(&self) -> CapabilitySet {
        match self.state {
            State::Active { granted } => granted,
            _ => CapabilitySet::EMPTY,
        }
    }

    /// 关闭原因。
    pub fn close_reason(&self) -> Option<CloseReason> {
        match self.state {
            State::Closed { reason } => Some(reason),
            _ => None,
        }
    }

    /// 计数。
    pub fn stats(&self) -> AgentStats {
        let mut s = self.stats;
        if let Some(p) = &self.input {
            s.ledger = p.ledger.stats();
        }
        s
    }

    /// 取出下一个产出。
    pub fn poll_output(&mut self) -> Option<AgentOutput> {
        self.outputs.pop_front()
    }

    /// 下一次需要调用 [`Self::handle_timeout`] 的时间。
    pub fn poll_timeout(&self) -> Option<u64> {
        match &self.state {
            State::AwaitHello { deadline } | State::AwaitConsent { deadline, .. } => {
                Some(*deadline)
            }
            State::Active { .. } => self.input.as_ref().and_then(|p| p.watchdog.deadline()),
            State::Closed { .. } => None,
        }
    }

    fn phase(&self) -> Phase {
        match self.state {
            State::AwaitHello { .. } => Phase::AwaitHello,
            State::AwaitConsent { .. } => Phase::AwaitConsent,
            State::Active { .. } => Phase::Active,
            State::Closed { .. } => Phase::Closed,
        }
    }

    /// 处理 C 通道消息。
    pub fn handle_control(&mut self, now: u64, msg: ControlMessage) {
        match (self.phase(), msg.body) {
            (Phase::Closed, _) => {}
            (_, Some(Control::Close(c))) => self.finish(c.reason()),
            (Phase::AwaitHello, Some(Control::Hello(hello))) => self.on_hello(now, &hello),
            _ => self.close(CloseReason::ProtocolViolation),
        }
    }

    fn on_hello(&mut self, now: u64, hello: &Hello) {
        let Ok(requested) = CapabilitySet::from_wire(hello.requested_capabilities) else {
            return self.close(CloseReason::ProtocolViolation);
        };
        if requested.is_empty() {
            return self.close(CloseReason::ProtocolViolation);
        }
        let negotiated = match self.config.protocol.negotiate(hello) {
            Ok(n) => n,
            Err(e) => return self.close(e.close_reason()),
        };
        self.outputs
            .push_back(AgentOutput::SendControl(ControlMessage::new(
                Control::HelloReply(negotiated.reply()),
            )));
        self.outputs
            .push_back(AgentOutput::PromptConsent { requested });
        self.state = State::AwaitConsent {
            requested,
            negotiated,
            deadline: now.saturating_add(self.config.consent_timeout_ms),
        };
    }

    /// 提交本地同意决定。
    pub fn consent(&mut self, now: u64, decision: ConsentDecision) -> Result<(), ConsentRejected> {
        let (granted, input_lease) = match decision {
            ConsentDecision::Deny => {
                if self.phase() != Phase::AwaitConsent {
                    return Err(ConsentRejected {
                        kind: ConsentErrorKind::NotAwaitingConsent,
                        lease: None,
                    });
                }
                self.close(CloseReason::ConsentDenied);
                return Ok(());
            }
            ConsentDecision::Accept {
                granted,
                input_lease,
            } => (granted, input_lease),
        };
        let State::AwaitConsent { requested, .. } = self.state else {
            return Err(ConsentRejected {
                kind: ConsentErrorKind::NotAwaitingConsent,
                lease: input_lease,
            });
        };
        let wants_input = granted.contains(Capability::Input);
        let problem = if !granted.is_subset_of(requested) {
            Some(ConsentErrorKind::GrantExceedsRequest)
        } else if !granted.is_subset_of(self.config.capability_ceiling) {
            Some(ConsentErrorKind::GrantExceedsCeiling)
        } else if wants_input && input_lease.is_none() {
            Some(ConsentErrorKind::InputWithoutLease)
        } else if !wants_input && input_lease.is_some() {
            Some(ConsentErrorKind::LeaseWithoutInput)
        } else if input_lease.as_ref().is_some_and(|l| l.session() != self.id) {
            Some(ConsentErrorKind::LeaseSessionMismatch)
        } else {
            None
        };
        if let Some(kind) = problem {
            return Err(ConsentRejected {
                kind,
                lease: input_lease,
            });
        }

        let previous = std::mem::replace(&mut self.state, State::Active { granted });
        let negotiated = match previous {
            State::AwaitConsent { negotiated, .. } => negotiated,
            // 上面已确认处于 AwaitConsent。
            other => {
                self.state = other;
                return Err(ConsentRejected {
                    kind: ConsentErrorKind::NotAwaitingConsent,
                    lease: input_lease,
                });
            }
        };
        if let Some(lease) = input_lease {
            let mut watchdog = Watchdog::new(self.config.watchdog_timeout_ms);
            watchdog.feed(now);
            self.input = Some(InputPipeline {
                lease,
                gate: SeqGate::new(),
                ledger: InjectionLedger::new(),
                watchdog,
                resets: 0,
                suspended: false,
            });
        }
        self.outputs
            .push_back(AgentOutput::SendControl(ControlMessage::new(
                Control::Consent(ConsentGranted {
                    granted_capabilities: granted.to_wire(),
                }),
            )));
        self.outputs.push_back(AgentOutput::Activated {
            granted,
            negotiated,
        });
        Ok(())
    }

    /// 处理 I 通道消息。
    pub fn handle_input(&mut self, now: u64, msg: InputMessage) {
        match self.phase() {
            Phase::Closed => return,
            Phase::Active => {}
            // 同意之前不应有任何输入。
            Phase::AwaitHello | Phase::AwaitConsent => {
                return self.close(CloseReason::ProtocolViolation);
            }
        }
        if self.input.is_none() {
            self.stats.dropped_unauthorized += 1;
            return;
        }
        match msg.body {
            None => self.close(CloseReason::ProtocolViolation),
            Some(Input::Event(wire)) => match event_from_wire(&wire) {
                Ok((seq, ev)) => self.on_event(now, seq, ev),
                Err(_) => self.close(CloseReason::ProtocolViolation),
            },
            Some(Input::Heartbeat(hb)) => self.on_heartbeat(now, &hb),
        }
    }

    fn on_event(&mut self, now: u64, seq: u64, ev: InputEvent) {
        let Some(p) = self.input.as_mut() else {
            self.stats.dropped_unauthorized += 1;
            return;
        };
        let verdict = p.gate.check(seq);
        let suspended = p.suspended;
        match verdict {
            SeqVerdict::Duplicate => {
                self.stats.dropped_duplicate += 1;
                return;
            }
            SeqVerdict::Gap { .. } if !suspended => {
                self.stats.sequence_gaps += 1;
                self.stats.dropped_suspended += 1;
                self.reset_input(InputResetReason::SequenceGap);
                return;
            }
            _ if suspended => {
                self.stats.dropped_suspended += 1;
                return;
            }
            _ => {}
        }
        if let Some(p) = self.input.as_mut() {
            p.watchdog.feed(now);
            if let Some(e) = p.ledger.admit(ev) {
                self.outputs.push_back(AgentOutput::Inject(e));
            }
        }
    }

    fn on_heartbeat(&mut self, now: u64, hb: &Heartbeat) {
        let Some(p) = self.input.as_mut() else {
            self.stats.dropped_unauthorized += 1;
            return;
        };
        // 有序可靠流上，心跳不可能声明我们没见过的序号或没发出的重置。
        if hb.reset_ack > p.resets || hb.last_seq > p.gate.last() {
            return self.close(CloseReason::ProtocolViolation);
        }
        if hb.reset_ack < p.resets || hb.last_seq < p.gate.last() {
            self.stats.stale_heartbeats += 1;
            return;
        }
        p.suspended = false;
        p.watchdog.feed(now);
        if hb.held_digest != p.ledger.digest() {
            self.stats.digest_mismatches += 1;
            self.reset_input(InputResetReason::HeldDigestMismatch);
        }
    }

    /// 处理定时器。
    pub fn handle_timeout(&mut self, now: u64) {
        match self.state {
            State::AwaitHello { deadline } if now >= deadline => {
                self.close(CloseReason::HandshakeTimeout);
            }
            State::AwaitConsent { deadline, .. } if now >= deadline => {
                self.close(CloseReason::ConsentTimeout);
            }
            State::Active { .. } => {
                let expired = self
                    .input
                    .as_mut()
                    .is_some_and(|p| !p.suspended && p.watchdog.poll_expired(now));
                if expired {
                    self.stats.watchdog_expirations += 1;
                    self.reset_input(InputResetReason::Watchdog);
                }
            }
            _ => {}
        }
    }

    /// 承载断开（无法再发送任何消息）。
    pub fn transport_lost(&mut self) {
        if !self.is_closed() {
            self.finish(CloseReason::TransportLost);
        }
    }

    /// 本地关闭（用户点击断开、撤销等）。
    pub fn close(&mut self, reason: CloseReason) {
        if self.is_closed() {
            return;
        }
        self.outputs
            .push_back(AgentOutput::SendControl(ControlMessage::close(reason)));
        self.finish(reason);
    }

    fn reset_input(&mut self, reason: InputResetReason) {
        let Some(p) = self.input.as_mut() else {
            return;
        };
        for e in p.ledger.release_all() {
            self.outputs.push_back(AgentOutput::Inject(e));
        }
        p.suspended = true;
        p.watchdog.disarm();
        p.resets += 1;
        let reset = InputReset {
            reason: reason as i32,
            last_applied_seq: p.gate.last(),
            reset_id: p.resets,
        };
        self.outputs
            .push_back(AgentOutput::SendControl(ControlMessage::new(
                Control::InputReset(reset),
            )));
    }

    fn finish(&mut self, reason: CloseReason) {
        if let Some(mut p) = self.input.take() {
            for e in p.ledger.release_all() {
                self.outputs.push_back(AgentOutput::Inject(e));
            }
            self.stats.ledger = p.ledger.stats();
            self.outputs.push_back(AgentOutput::ReturnLease(p.lease));
        }
        if self.phase() == Phase::AwaitConsent && reason != CloseReason::ConsentDenied {
            self.outputs.push_back(AgentOutput::DismissConsent);
        }
        self.state = State::Closed { reason };
        self.outputs.push_back(AgentOutput::Closed { reason });
    }
}
