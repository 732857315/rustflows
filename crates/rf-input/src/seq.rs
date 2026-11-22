//! 输入序号闸门（README §6.2 不变量 8）。

/// 序号检查结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqVerdict {
    /// 恰好是下一个序号。
    Next,
    /// 不大于已处理的最大序号：重复（例如路径迁移后的重发），必须丢弃。
    Duplicate,
    /// 跳过了若干序号。中间可能包含丢失的松开事件，调用方应释放全部。
    Gap {
        /// 期望的序号。
        expected: u64,
        /// 实际收到的序号。
        got: u64,
    },
}

/// 严格递增序号检查。序号从 1 开始，0 永远视为重复。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeqGate {
    last: u64,
}

impl SeqGate {
    /// 尚未处理任何事件。
    pub fn new() -> Self {
        Self::default()
    }

    /// 检查并在 `Next` / `Gap` 时推进。
    pub fn check(&mut self, seq: u64) -> SeqVerdict {
        if seq <= self.last {
            return SeqVerdict::Duplicate;
        }
        let expected = self.last + 1;
        self.last = seq;
        if seq == expected {
            SeqVerdict::Next
        } else {
            SeqVerdict::Gap { expected, got: seq }
        }
    }

    /// 已处理的最大序号。
    pub fn last(&self) -> u64 {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts() {
        let mut g = SeqGate::new();
        assert_eq!(g.check(0), SeqVerdict::Duplicate);
        assert_eq!(g.check(1), SeqVerdict::Next);
        assert_eq!(g.check(2), SeqVerdict::Next);
        assert_eq!(g.check(2), SeqVerdict::Duplicate);
        assert_eq!(g.check(1), SeqVerdict::Duplicate);
        assert_eq!(
            g.check(5),
            SeqVerdict::Gap {
                expected: 3,
                got: 5
            }
        );
        assert_eq!(g.last(), 5);
        assert_eq!(g.check(6), SeqVerdict::Next);
    }
}
