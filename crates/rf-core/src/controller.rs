//! 控制端会话（sans-IO）。
//!
//! 状态：`AwaitReply → AwaitConsent → Active → Closed`。
//!
//! 控制端为每个事件分配严格递增的序号，并按固定间隔发送心跳，心跳携带
//! 最后序号、按住集合摘要和已处理的重置编号。多设备时每个被控端一个会话，
//! 由 [`rf_input::InputRouter`] 决定事件发给哪个会话。

use std::collections::VecDeque;

use rf_input::{HeldSet, InputEvent};
use rf_proto::msg::{
    CloseReason, ControlMessage, Heartbeat, InputMessage, InputResetReason,
    control_message::Body as Control, input_message::Body as Input,
};
use rf_proto::{Capability, CapabilitySet, LocalProtocol, Negotiated};

use crate::convert::event_to_wire;

/// 控制端会话配置。
#[derive(Debug, Clone)]
pub struct ControllerConfig {
    /// 本地协议能力。
    pub protocol: LocalProtocol,
    /// 请求的能力。
    pub requested: CapabilitySet,
    /// 心跳间隔。必须明显小于被控端看门狗时限。
    pub heartbeat_interval_ms: u64,
    /// 等待 HelloReply 的时限。
    pub reply_timeout_ms: u64,
    /// 等待远端用户同意的时限。默认大于被控端的同意时限，让被控端先给出明确结果。
    pub consent_timeout_ms: u64,
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            protocol: LocalProtocol::default(),
            requested: CapabilitySet::EMPTY
                .with(Capability::View)
                .with(Capability::Input),
            heartbeat_interval_ms: 250,
            reply_timeout_ms: 10_000,
            consent_timeout_ms: 35_000,
        }
    }
}

/// 控制端会话产出。
#[derive(Debug)]
pub enum ControllerOutput {
    /// 在 C 通道上发送。
    SendControl(ControlMessage),
    /// 在 I 通道上发送。
    SendInput(InputMessage),
    /// 协商完成，正在等待远端用户同意。
    AwaitingConsent,
    /// 会话激活。
    Activated {
        /// 实际授予的能力。
        granted: CapabilitySet,
        /// 协商结果。
        negotiated: Negotiated,
    },
    /// 被控端已释放全部按键。宿主应调用 `InputRouter::forget_target`。
    InputReset {
        /// 原因。
        reason: InputResetReason,
    },
    /// 会话结束。
    Closed {
        /// 原因。
        reason: CloseReason,
    },
}

/// 发送输入失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendInputError {
    /// 会话未激活。
    #[error("session is not active")]
    NotActive,
    /// 未被授予 input 能力。
    #[error("input capability not granted")]
    NotGranted,
}

/// 控制端计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ControllerStats {
    /// 已发送事件数。
    pub events_sent: u64,
    /// 已发送心跳数。
    pub heartbeats_sent: u64,
    /// 收到的 InputReset 数。
    pub input_resets: u64,
    /// 没有对应按下、因而未发送的松开。
    pub skipped_orphan_releases: u64,
}

#[derive(Debug)]
enum State {
    AwaitReply {
        deadline: u64,
    },
    AwaitConsent {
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
    AwaitReply,
    AwaitConsent,
    Active,
    Closed,
}

/// 控制端会话。
#[derive(Debug)]
pub struct ControllerSession {
    config: ControllerConfig,
    state: State,
    outputs: VecDeque<ControllerOutput>,
    next_seq: u64,
    held: HeldSet,
    next_heartbeat: Option<u64>,
    acked_reset: u64,
    stats: ControllerStats,
}

impl ControllerSession {
    /// 新会话，立即产出 Hello。
    pub fn new(config: ControllerConfig, now: u64) -> Self {
        let hello = config.protocol.hello(config.requested);
        let deadline = now.saturating_add(config.reply_timeout_ms);
        let mut outputs = VecDeque::new();
        outputs.push_back(ControllerOutput::SendControl(ControlMessage::new(
            Control::Hello(hello),
        )));
        Self {
            config,
            state: State::AwaitReply { deadline },
            outputs,
            next_seq: 1,
            held: HeldSet::new(),
            next_heartbeat: None,
            acked_reset: 0,
            stats: ControllerStats::default(),
        }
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

    /// 控制端视角下被控端的按住集合。
    pub fn held(&self) -> &HeldSet {
        &self.held
    }

    /// 计数。
    pub fn stats(&self) -> ControllerStats {
        self.stats
    }

    /// 取出下一个产出。
    pub fn poll_output(&mut self) -> Option<ControllerOutput> {
        self.outputs.pop_front()
    }

    /// 下一次需要调用 [`Self::handle_timeout`] 的时间。
    pub fn poll_timeout(&self) -> Option<u64> {
        match &self.state {
            State::AwaitReply { deadline } | State::AwaitConsent { deadline, .. } => {
                Some(*deadline)
            }
            State::Active { .. } => self.next_heartbeat,
            State::Closed { .. } => None,
        }
    }

    fn phase(&self) -> Phase {
        match self.state {
            State::AwaitReply { .. } => Phase::AwaitReply,
            State::AwaitConsent { .. } => Phase::AwaitConsent,
            State::Active { .. } => Phase::Active,
            State::Closed { .. } => Phase::Closed,
        }
    }

    fn input_granted(&self) -> bool {
        self.granted().contains(Capability::Input)
    }

    /// 处理 C 通道消息。
    pub fn handle_control(&mut self, now: u64, msg: ControlMessage) {
        match (self.phase(), msg.body) {
            (Phase::Closed, _) => {}
            (_, Some(Control::Close(c))) => self.finish(c.reason()),
            (Phase::AwaitReply, Some(Control::HelloReply(reply))) => {
                match self.config.protocol.verify_reply(&reply) {
                    Ok(negotiated) => {
                        self.state = State::AwaitConsent {
                            negotiated,
                            deadline: now.saturating_add(self.config.consent_timeout_ms),
                        };
                        self.outputs.push_back(ControllerOutput::AwaitingConsent);
                    }
                    Err(e) => self.close(e.close_reason()),
                }
            }
            (Phase::AwaitConsent, Some(Control::Consent(c))) => {
                let granted = match CapabilitySet::from_wire(c.granted_capabilities) {
                    Ok(g) if !g.is_empty() && g.is_subset_of(self.config.requested) => g,
                    _ => return self.close(CloseReason::ProtocolViolation),
                };
                let previous = std::mem::replace(&mut self.state, State::Active { granted });
                let State::AwaitConsent { negotiated, .. } = previous else {
                    self.state = previous;
                    return self.close(CloseReason::ProtocolViolation);
                };
                if granted.contains(Capability::Input) {
                    self.next_heartbeat =
                        Some(now.saturating_add(self.config.heartbeat_interval_ms));
                }
                self.outputs.push_back(ControllerOutput::Activated {
                    granted,
                    negotiated,
                });
            }
            (Phase::Active, Some(Control::InputReset(r))) => {
                if !self.input_granted() || r.reset_id <= self.acked_reset {
                    return self.close(CloseReason::ProtocolViolation);
                }
                self.acked_reset = r.reset_id;
                self.held.clear();
                self.stats.input_resets += 1;
                self.outputs
                    .push_back(ControllerOutput::InputReset { reason: r.reason() });
                // 立即确认，被控端收到后恢复注入。
                self.send_heartbeat(now);
            }
            _ => self.close(CloseReason::ProtocolViolation),
        }
    }

    /// 发送一个本地输入事件。没有对应按下的松开不会发送。
    pub fn send_input(&mut self, _now: u64, ev: InputEvent) -> Result<(), SendInputError> {
        if !self.is_active() {
            return Err(SendInputError::NotActive);
        }
        if !self.input_granted() {
            return Err(SendInputError::NotGranted);
        }
        let changed = self.held.apply(&ev);
        let is_release = matches!(
            ev,
            InputEvent::Key { pressed: false, .. } | InputEvent::Button { pressed: false, .. }
        );
        if is_release && !changed {
            self.stats.skipped_orphan_releases += 1;
            return Ok(());
        }
        self.push_event(ev);
        Ok(())
    }

    /// 释放控制端视角下该被控端的全部按住状态（窗口失焦、切换设备时）。
    pub fn release_all(&mut self) -> Result<(), SendInputError> {
        if !self.is_active() {
            return Err(SendInputError::NotActive);
        }
        if !self.input_granted() {
            return Err(SendInputError::NotGranted);
        }
        for e in self.held.drain_releases() {
            self.push_event(e);
        }
        Ok(())
    }

    fn push_event(&mut self, ev: InputEvent) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.stats.events_sent += 1;
        self.outputs
            .push_back(ControllerOutput::SendInput(InputMessage {
                body: Some(Input::Event(event_to_wire(seq, &ev))),
            }));
    }

    fn send_heartbeat(&mut self, now: u64) {
        let hb = Heartbeat {
            last_seq: self.next_seq - 1,
            held_digest: self.held.digest(),
            reset_ack: self.acked_reset,
        };
        self.stats.heartbeats_sent += 1;
        self.outputs
            .push_back(ControllerOutput::SendInput(InputMessage {
                body: Some(Input::Heartbeat(hb)),
            }));
        self.next_heartbeat = Some(now.saturating_add(self.config.heartbeat_interval_ms));
    }

    /// 处理定时器。
    pub fn handle_timeout(&mut self, now: u64) {
        match self.state {
            State::AwaitReply { deadline } if now >= deadline => {
                self.close(CloseReason::HandshakeTimeout);
            }
            State::AwaitConsent { deadline, .. } if now >= deadline => {
                self.close(CloseReason::ConsentTimeout);
            }
            State::Active { .. } if self.next_heartbeat.is_some_and(|t| now >= t) => {
                self.send_heartbeat(now);
            }
            _ => {}
        }
    }

    /// 承载断开。
    pub fn transport_lost(&mut self) {
        if !self.is_closed() {
            self.finish(CloseReason::TransportLost);
        }
    }

    /// 本地关闭：先释放远端按键，再发送关闭。
    pub fn close(&mut self, reason: CloseReason) {
        if self.is_closed() {
            return;
        }
        if self.is_active() && self.input_granted() {
            for e in self.held.drain_releases() {
                self.push_event(e);
            }
        }
        self.outputs
            .push_back(ControllerOutput::SendControl(ControlMessage::close(reason)));
        self.finish(reason);
    }

    fn finish(&mut self, reason: CloseReason) {
        self.held.clear();
        self.next_heartbeat = None;
        self.state = State::Closed { reason };
        self.outputs.push_back(ControllerOutput::Closed { reason });
    }
}
