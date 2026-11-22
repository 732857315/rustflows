//! 输入租约：每个被控设备同一时刻只有一个活动输入控制者（README §1.1）。

/// 会话标识（设备内唯一）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u64);

/// 输入租约令牌。只能由 [`LeaseArbiter`] 签发，不可复制；
/// 会话结束时通过 `AgentOutput::ReturnLease` 交还。
#[derive(Debug, PartialEq, Eq)]
pub struct InputLease {
    session: SessionId,
    epoch: u64,
}

impl InputLease {
    /// 持有者。
    pub fn session(&self) -> SessionId {
        self.session
    }

    /// 签发序号。
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// 租约被其他会话持有。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("input lease is held by session {holder:?}")]
pub struct LeaseBusy {
    /// 当前持有者。
    pub holder: SessionId,
}

/// 设备级输入租约仲裁。多控制端抢占必须由显式策略开启，这里只实现默认的独占规则。
#[derive(Debug, Default)]
pub struct LeaseArbiter {
    holder: Option<(SessionId, u64)>,
    next_epoch: u64,
}

impl LeaseArbiter {
    /// 无持有者。
    pub fn new() -> Self {
        Self::default()
    }

    /// 尝试为会话签发租约。
    pub fn try_acquire(&mut self, session: SessionId) -> Result<InputLease, LeaseBusy> {
        if let Some((holder, _)) = self.holder {
            return Err(LeaseBusy { holder });
        }
        self.next_epoch += 1;
        self.holder = Some((session, self.next_epoch));
        Ok(InputLease {
            session,
            epoch: self.next_epoch,
        })
    }

    /// 交还租约。返回该租约是否为当前租约。
    pub fn release(&mut self, lease: InputLease) -> bool {
        if self.holder == Some((lease.session, lease.epoch)) {
            self.holder = None;
            true
        } else {
            false
        }
    }

    /// 当前持有者。
    pub fn holder(&self) -> Option<SessionId> {
        self.holder.map(|(s, _)| s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive() {
        let mut a = LeaseArbiter::new();
        let l1 = a.try_acquire(SessionId(1)).unwrap();
        assert_eq!(
            a.try_acquire(SessionId(2)),
            Err(LeaseBusy {
                holder: SessionId(1)
            })
        );
        assert!(a.release(l1));
        assert_eq!(a.holder(), None);
        let l2 = a.try_acquire(SessionId(2)).unwrap();
        assert_eq!(l2.epoch(), 2);
    }
}
