//! 控制端 ↔ 被控端端到端测试。
//!
//! 两端之间经过真实的长度前缀分帧和 protobuf 编解码，时间由测试推进，结果是确定性的。
//! 覆盖 README §6.2 防卡键不变量和 §13.1 安全验收中可以在纯逻辑层验证的部分。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rf_core::{
    AgentConfig, AgentOutput, AgentSession, ConsentDecision, ConsentErrorKind, ControllerConfig,
    ControllerOutput, ControllerSession, LeaseArbiter, SendInputError, SessionId, event_to_wire,
};
use rf_input::{HeldSet, HidUsage, InputEvent};
use rf_proto::msg::{
    CloseReason, Heartbeat, InputMessage, InputResetReason, input_message::Body as Input,
};
use rf_proto::{Capability, CapabilitySet, ChannelKind, LocalFeature, LocalProtocol};
use rf_testkit::MessageWire;

const A: HidUsage = HidUsage::A;
const B: HidUsage = HidUsage::V;
const C: HidUsage = HidUsage::C;
const SHIFT: HidUsage = HidUsage::LEFT_SHIFT;

fn view() -> CapabilitySet {
    CapabilitySet::EMPTY.with(Capability::View)
}

fn view_input() -> CapabilitySet {
    view().with(Capability::Input)
}

struct Harness {
    now: u64,
    arbiter: LeaseArbiter,
    agent: AgentSession,
    ctl: ControllerSession,
    c2a_control: MessageWire,
    c2a_input: MessageWire,
    a2c_control: MessageWire,
    /// 为 true 时，控制端发出的 I 通道消息被截留在 `captured`，不送达被控端。
    stall_input: bool,
    captured: Vec<InputMessage>,
    injected: Vec<InputEvent>,
    prompts: Vec<CapabilitySet>,
    dismissed: usize,
    agent_activated: Option<CapabilitySet>,
    ctl_activated: Option<CapabilitySet>,
    agent_closed: Option<CloseReason>,
    ctl_closed: Option<CloseReason>,
    ctl_resets: Vec<InputResetReason>,
}

impl Harness {
    fn new(ctl_cfg: ControllerConfig, agent_cfg: AgentConfig) -> Self {
        let mut h = Self {
            now: 0,
            arbiter: LeaseArbiter::new(),
            agent: AgentSession::new(SessionId(1), agent_cfg, 0),
            ctl: ControllerSession::new(ctl_cfg, 0),
            c2a_control: MessageWire::new(ChannelKind::Control),
            c2a_input: MessageWire::new(ChannelKind::Input),
            a2c_control: MessageWire::new(ChannelKind::Control),
            stall_input: false,
            captured: Vec::new(),
            injected: Vec::new(),
            prompts: Vec::new(),
            dismissed: 0,
            agent_activated: None,
            ctl_activated: None,
            agent_closed: None,
            ctl_closed: None,
            ctl_resets: Vec::new(),
        };
        h.pump();
        h
    }

    fn default_pair() -> Self {
        Self::new(ControllerConfig::default(), AgentConfig::default())
    }

    /// 在两端之间搬运消息，直到双方都没有新产出。
    fn pump(&mut self) {
        loop {
            let mut progressed = false;
            while let Some(o) = self.ctl.poll_output() {
                progressed = true;
                match o {
                    ControllerOutput::SendControl(m) => {
                        let m = self.c2a_control.carry(&m).unwrap();
                        self.agent.handle_control(self.now, m);
                    }
                    ControllerOutput::SendInput(m) => {
                        let m = self.c2a_input.carry(&m).unwrap();
                        if self.stall_input {
                            self.captured.push(m);
                        } else {
                            self.agent.handle_input(self.now, m);
                        }
                    }
                    ControllerOutput::AwaitingConsent => {}
                    ControllerOutput::Activated { granted, .. } => {
                        self.ctl_activated = Some(granted)
                    }
                    ControllerOutput::InputReset { reason } => self.ctl_resets.push(reason),
                    ControllerOutput::Closed { reason } => self.ctl_closed = Some(reason),
                }
            }
            while let Some(o) = self.agent.poll_output() {
                progressed = true;
                match o {
                    AgentOutput::SendControl(m) => {
                        let m = self.a2c_control.carry(&m).unwrap();
                        self.ctl.handle_control(self.now, m);
                    }
                    AgentOutput::PromptConsent { requested } => self.prompts.push(requested),
                    AgentOutput::DismissConsent => self.dismissed += 1,
                    AgentOutput::Activated { granted, .. } => self.agent_activated = Some(granted),
                    AgentOutput::Inject(e) => self.injected.push(e),
                    AgentOutput::ReturnLease(l) => assert!(self.arbiter.release(l)),
                    AgentOutput::Closed { reason } => self.agent_closed = Some(reason),
                }
            }
            if !progressed {
                break;
            }
        }
    }

    fn accept(&mut self, granted: CapabilitySet) {
        let input_lease = granted
            .contains(Capability::Input)
            .then(|| self.arbiter.try_acquire(self.agent.id()).unwrap());
        self.agent
            .consent(
                self.now,
                ConsentDecision::Accept {
                    granted,
                    input_lease,
                },
            )
            .unwrap();
        self.pump();
    }

    fn advance(&mut self, ms: u64) {
        self.now += ms;
        self.ctl.handle_timeout(self.now);
        self.agent.handle_timeout(self.now);
        self.pump();
    }

    fn send(&mut self, ev: InputEvent) {
        self.ctl.send_input(self.now, ev).unwrap();
        self.pump();
    }

    /// 把截留的 I 通道消息按 `order` 指定的下标顺序送达被控端。
    fn deliver_captured(&mut self, order: &[usize]) {
        let msgs = std::mem::take(&mut self.captured);
        for &i in order {
            self.agent.handle_input(self.now, msgs[i].clone());
        }
        self.pump();
    }

    fn deliver_all_captured(&mut self) {
        let n = self.captured.len();
        self.deliver_captured(&(0..n).collect::<Vec<_>>());
    }
}

fn down(u: HidUsage) -> InputEvent {
    InputEvent::key_down(u)
}

fn up(u: HidUsage) -> InputEvent {
    InputEvent::key_up(u)
}

#[test]
fn handshake_consent_and_input() {
    let mut h = Harness::default_pair();
    assert_eq!(h.prompts, vec![view_input()]);
    assert_eq!(h.agent_activated, None, "同意前不能激活");
    assert_eq!(h.ctl_activated, None);

    h.accept(view_input());
    assert_eq!(h.agent_activated, Some(view_input()));
    assert_eq!(h.ctl_activated, Some(view_input()));
    assert_eq!(h.arbiter.holder(), Some(SessionId(1)));

    h.send(down(A));
    h.send(up(A));
    assert_eq!(h.injected, vec![down(A), up(A)]);
}

#[test]
fn deny_closes_both_sides_without_activation() {
    let mut h = Harness::default_pair();
    h.agent.consent(h.now, ConsentDecision::Deny).unwrap();
    h.pump();
    assert_eq!(h.agent_closed, Some(CloseReason::ConsentDenied));
    assert_eq!(h.ctl_closed, Some(CloseReason::ConsentDenied));
    assert_eq!(h.agent_activated, None);
    assert_eq!(h.ctl_activated, None);
    assert_eq!(h.arbiter.holder(), None);
    assert_eq!(
        h.ctl.send_input(h.now, down(A)),
        Err(SendInputError::NotActive)
    );
}

#[test]
fn consent_timeout_dismisses_prompt_and_closes() {
    let mut h = Harness::default_pair();
    h.advance(29_999);
    assert_eq!(h.agent_closed, None);
    h.advance(1);
    assert_eq!(h.agent_closed, Some(CloseReason::ConsentTimeout));
    assert_eq!(h.ctl_closed, Some(CloseReason::ConsentTimeout));
    assert_eq!(h.dismissed, 1);
    assert_eq!(h.agent_activated, None);
}

#[test]
fn hello_timeout() {
    let mut agent = AgentSession::new(SessionId(9), AgentConfig::default(), 0);
    agent.handle_timeout(9_999);
    assert!(!agent.is_closed());
    agent.handle_timeout(10_000);
    assert_eq!(agent.close_reason(), Some(CloseReason::HandshakeTimeout));
}

#[test]
fn unknown_critical_feature_fails_closed() {
    let ctl_cfg = ControllerConfig {
        protocol: LocalProtocol {
            features: vec![LocalFeature::required("future.feature")],
            ..LocalProtocol::default()
        },
        ..ControllerConfig::default()
    };
    let h = Harness::new(ctl_cfg, AgentConfig::default());
    assert_eq!(h.agent_closed, Some(CloseReason::FeatureMismatch));
    assert_eq!(h.ctl_closed, Some(CloseReason::FeatureMismatch));
    assert!(h.prompts.is_empty(), "协商失败时不应弹出同意框");
}

#[test]
fn read_only_session_drops_input_at_agent_and_counts() {
    let mut h = Harness::default_pair();
    h.accept(view());
    assert_eq!(
        h.ctl.send_input(h.now, down(A)),
        Err(SendInputError::NotGranted)
    );

    // 恶意或有缺陷的控制端绕过本地检查直接发送：被控端必须丢弃并计数。
    let forged = InputMessage {
        body: Some(Input::Event(event_to_wire(1, &down(A)))),
    };
    h.agent.handle_input(h.now, forged);
    h.pump();
    assert!(h.injected.is_empty());
    assert_eq!(h.agent.stats().dropped_unauthorized, 1);
    assert!(h.agent.is_active(), "只读会话丢弃输入但不断开");
}

#[test]
fn input_before_consent_is_a_protocol_violation() {
    let mut h = Harness::default_pair();
    let early = InputMessage {
        body: Some(Input::Event(event_to_wire(1, &down(A)))),
    };
    h.agent.handle_input(h.now, early);
    h.pump();
    assert!(h.injected.is_empty());
    assert_eq!(h.agent_closed, Some(CloseReason::ProtocolViolation));
    assert_eq!(h.ctl_closed, Some(CloseReason::ProtocolViolation));
}

#[test]
fn invalid_consent_is_rejected_and_lease_returned() {
    let mut h = Harness::new(
        ControllerConfig {
            requested: view(),
            ..ControllerConfig::default()
        },
        AgentConfig::default(),
    );

    let err = h
        .agent
        .consent(
            h.now,
            ConsentDecision::Accept {
                granted: view_input(),
                input_lease: None,
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ConsentErrorKind::GrantExceedsRequest);

    // 没有授予 input 却附带了租约。
    let lease = h.arbiter.try_acquire(h.agent.id()).unwrap();
    let err = h
        .agent
        .consent(
            h.now,
            ConsentDecision::Accept {
                granted: view(),
                input_lease: Some(lease),
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ConsentErrorKind::LeaseWithoutInput);
    assert!(h.arbiter.release(err.lease.expect("lease handed back")));

    // 会话状态未改变，仍可正常同意。
    h.accept(view());
    assert_eq!(h.agent_activated, Some(view()));
}

#[test]
fn input_grant_requires_own_lease() {
    let mut h = Harness::default_pair();

    let err = h
        .agent
        .consent(
            h.now,
            ConsentDecision::Accept {
                granted: view_input(),
                input_lease: None,
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ConsentErrorKind::InputWithoutLease);

    let foreign = h.arbiter.try_acquire(SessionId(2)).unwrap();
    let err = h
        .agent
        .consent(
            h.now,
            ConsentDecision::Accept {
                granted: view_input(),
                input_lease: Some(foreign),
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, ConsentErrorKind::LeaseSessionMismatch);
    assert!(h.arbiter.release(err.lease.expect("lease handed back")));
    assert_eq!(h.agent_activated, None);

    h.accept(view_input());
    assert_eq!(h.agent_activated, Some(view_input()));
}

#[test]
fn lease_is_exclusive_per_device() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    assert!(
        h.arbiter.try_acquire(SessionId(2)).is_err(),
        "第二个会话不能同时持有输入"
    );
    h.ctl.close(CloseReason::LocalDisconnect);
    h.pump();
    assert!(
        h.arbiter.try_acquire(SessionId(2)).is_ok(),
        "会话结束后租约被交还"
    );
}

#[test]
fn heartbeats_keep_watchdog_quiet() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.send(down(SHIFT));
    for _ in 0..40 {
        h.advance(250);
    }
    let s = h.agent.stats();
    assert_eq!(s.watchdog_expirations, 0);
    assert_eq!(s.digest_mismatches, 0);
    assert_eq!(s.stale_heartbeats, 0);
    assert!(h.ctl.stats().heartbeats_sent >= 39);
    assert_eq!(
        h.injected,
        vec![down(SHIFT)],
        "按住的键在心跳正常时保持按住"
    );
}

#[test]
fn transport_loss_releases_everything_and_returns_lease() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.send(down(SHIFT));
    h.send(down(A));
    h.agent.transport_lost();
    h.ctl.transport_lost();
    h.pump();
    assert_eq!(h.injected, vec![down(SHIFT), down(A), up(A), up(SHIFT)]);
    assert_eq!(h.agent_closed, Some(CloseReason::TransportLost));
    assert_eq!(h.arbiter.holder(), None);
}

#[test]
fn controller_close_releases_remote_keys_first() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.send(down(A));
    h.ctl.close(CloseReason::LocalDisconnect);
    h.pump();
    assert_eq!(h.injected, vec![down(A), up(A)]);
    assert_eq!(h.agent_closed, Some(CloseReason::LocalDisconnect));
}

/// 输入流停滞（例如路径故障）：被控端在看门狗时限内释放全部按键，
/// 停滞期间积压的旧事件全部丢弃，控制端确认重置后恢复。
#[test]
fn stalled_input_trips_watchdog_then_recovers_after_ack() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.send(down(A));

    h.stall_input = true;
    h.send(down(C)); // 积压，基于重置前的状态
    for _ in 0..4 {
        h.advance(250);
    }
    assert_eq!(h.now, 1_000);
    assert_eq!(h.injected, vec![down(A), up(A)], "看门狗释放 A");
    assert_eq!(h.agent.stats().watchdog_expirations, 1);
    assert_eq!(h.ctl_resets, vec![InputResetReason::Watchdog]);
    assert!(h.ctl.held().is_empty(), "控制端清空对被控端的按住视角");

    h.stall_input = false;
    h.deliver_all_captured();
    let s = h.agent.stats();
    assert_eq!(s.dropped_suspended, 1, "积压的 C 按下被丢弃");
    assert!(s.stale_heartbeats >= 1, "重置前的心跳是过时的");

    h.send(down(B));
    assert_eq!(h.injected, vec![down(A), up(A), down(B)], "确认后恢复注入");
    h.advance(250);
    assert_eq!(h.agent.stats().digest_mismatches, 0, "恢复后双方状态一致");
}

/// 路径迁移后的重发：重复序号丢弃，不会重复点击。
#[test]
fn duplicate_sequence_numbers_are_dropped() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.stall_input = true;
    h.send(down(A));
    h.send(up(A));
    h.deliver_captured(&[0, 0, 1, 0, 1]);
    assert_eq!(h.injected, vec![down(A), up(A)]);
    assert_eq!(h.agent.stats().dropped_duplicate, 3);
}

/// 序号缺口：缺失的事件里可能有松开，因此释放全部并等待确认。
#[test]
fn sequence_gap_releases_and_resynchronizes() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.stall_input = true;
    h.send(down(A)); // seq 1
    h.send(up(A)); //   seq 2（丢失）
    h.send(down(C)); // seq 3
    h.deliver_captured(&[0, 2]);
    assert_eq!(h.injected, vec![down(A), up(A)], "A 被强制释放，C 未注入");
    assert_eq!(h.agent.stats().sequence_gaps, 1);
    assert_eq!(h.ctl_resets, vec![InputResetReason::SequenceGap]);

    // 控制端的确认心跳此时还被截留，送达后恢复。
    h.stall_input = false;
    h.deliver_all_captured();
    h.send(down(B));
    assert_eq!(h.injected.last(), Some(&down(B)));
}

/// 心跳摘要与被控端账本不一致：释放全部。
#[test]
fn held_digest_mismatch_releases() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    h.send(down(A));

    let forged = InputMessage {
        body: Some(Input::Heartbeat(Heartbeat {
            last_seq: 1,
            held_digest: HeldSet::new().digest(),
            reset_ack: 0,
        })),
    };
    h.agent.handle_input(h.now, forged);
    h.pump();
    assert_eq!(h.injected, vec![down(A), up(A)]);
    assert_eq!(h.agent.stats().digest_mismatches, 1);
    assert_eq!(h.ctl_resets, vec![InputResetReason::HeldDigestMismatch]);

    h.send(down(B));
    assert_eq!(h.injected.last(), Some(&down(B)), "控制端确认后恢复");
}

#[test]
fn heartbeat_claiming_unseen_events_is_a_violation() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    let forged = InputMessage {
        body: Some(Input::Heartbeat(Heartbeat {
            last_seq: 5,
            held_digest: HeldSet::new().digest(),
            reset_ack: 0,
        })),
    };
    h.agent.handle_input(h.now, forged);
    h.pump();
    assert_eq!(h.agent_closed, Some(CloseReason::ProtocolViolation));
}

#[test]
fn malformed_wire_event_closes_session() {
    let mut h = Harness::default_pair();
    h.accept(view_input());
    let mut bad = event_to_wire(1, &down(A));
    if let Some(rf_proto::msg::input_event::Kind::Key(k)) = bad.kind.as_mut() {
        k.usage = 0xFFFF;
    }
    h.agent.handle_input(
        h.now,
        InputMessage {
            body: Some(Input::Event(bad)),
        },
    );
    h.pump();
    assert!(h.injected.is_empty());
    assert_eq!(h.agent_closed, Some(CloseReason::ProtocolViolation));
}

#[test]
fn closed_session_ignores_everything() {
    let mut h = Harness::default_pair();
    h.agent.consent(h.now, ConsentDecision::Deny).unwrap();
    h.pump();
    let late = InputMessage {
        body: Some(Input::Event(event_to_wire(1, &down(A)))),
    };
    h.agent.handle_input(h.now, late);
    h.advance(60_000);
    assert!(h.injected.is_empty());
    assert_eq!(h.agent.poll_timeout(), None);
    assert_eq!(h.ctl.poll_timeout(), None);
}

#[test]
fn platform_capability_ceiling_is_enforced_at_consent() {
    let agent = AgentConfig {
        capability_ceiling: view(),
        ..AgentConfig::default()
    };
    let mut h = Harness::new(ControllerConfig::default(), agent);
    let lease = h.arbiter.try_acquire(SessionId(1)).unwrap();
    let error = h
        .agent
        .consent(
            h.now,
            ConsentDecision::Accept {
                granted: view_input(),
                input_lease: Some(lease),
            },
        )
        .unwrap_err();
    assert_eq!(error.kind, ConsentErrorKind::GrantExceedsCeiling);
    assert!(h.arbiter.release(error.lease.expect("lease returned")));
    assert_eq!(h.agent_activated, None);
}
