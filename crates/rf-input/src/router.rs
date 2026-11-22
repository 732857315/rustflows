//! 控制端输入路由（README §6.2 不变量 1、4、7）。
//!
//! 远程视图窗口输入和全局 KVM 输入都经过这里：调用方给出当前目标设备，
//! 路由器决定每个事件实际发往哪台设备。
//!
//! - 按下发往当前目标，并记录归属；
//! - 松开永远发往接收了对应按下的设备，即使当前目标已经切换；
//! - 指针和滚轮发往当前目标；
//! - 本地退出热键的触发键在转发之前处理，按下和松开都不会发送到任何远端。

use std::collections::{BTreeMap, BTreeSet};

use crate::event::{InputEvent, MouseButton};
use crate::held::HeldSet;
use crate::hid::HidUsage;

/// 本地退出热键：`modifiers` 全部物理按住时按下 `trigger`。
///
/// 修饰键按 usage 精确匹配（左 Ctrl 与右 Ctrl 不等价）。修饰键本身会照常转发，
/// 热键触发时路由器会立即向远端释放它们；触发键永远不转发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscapeHotkey {
    modifiers: BTreeSet<HidUsage>,
    trigger: HidUsage,
}

impl EscapeHotkey {
    /// 构造热键。
    pub fn new(modifiers: impl IntoIterator<Item = HidUsage>, trigger: HidUsage) -> Self {
        Self {
            modifiers: modifiers.into_iter().collect(),
            trigger,
        }
    }

    /// 触发键。
    pub fn trigger(&self) -> HidUsage {
        self.trigger
    }
}

/// 路由结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routed<T> {
    /// 把事件发给 `target`。
    Forward {
        /// 目标设备。
        target: T,
        /// 事件。
        event: InputEvent,
    },
    /// 本地退出热键触发。调用方应把当前目标切回本地。
    /// 同一批输出中紧随其后的是对所有远端的释放事件。
    Escape,
}

/// 输入路由器。`T` 为目标设备标识。
#[derive(Debug)]
pub struct InputRouter<T> {
    key_owner: BTreeMap<HidUsage, T>,
    button_owner: BTreeMap<MouseButton, T>,
    /// 本地物理按住的键（无论发往何处），用于匹配退出热键。
    physical: BTreeSet<HidUsage>,
    /// 已被热键吞掉、其后续重复和松开也必须吞掉的键。
    swallowed: BTreeSet<HidUsage>,
    escape: Option<EscapeHotkey>,
}

impl<T: Copy + PartialEq> InputRouter<T> {
    /// 新路由器。
    pub fn new(escape: Option<EscapeHotkey>) -> Self {
        Self {
            key_owner: BTreeMap::new(),
            button_owner: BTreeMap::new(),
            physical: BTreeSet::new(),
            swallowed: BTreeSet::new(),
            escape,
        }
    }

    /// 路由一个本地输入事件。`current` 为当前目标，`None` 表示本地。
    pub fn route(&mut self, ev: InputEvent, current: Option<T>) -> Vec<Routed<T>> {
        match ev {
            InputEvent::Key {
                usage,
                pressed: true,
            } => {
                self.physical.insert(usage);
                if self.swallowed.contains(&usage) {
                    return Vec::new();
                }
                if self.is_escape_trigger(usage) {
                    self.swallowed.insert(usage);
                    let mut out = vec![Routed::Escape];
                    out.extend(self.release_all());
                    return out;
                }
                let target = self.key_owner.get(&usage).copied().or(current);
                match target {
                    Some(t) => {
                        self.key_owner.insert(usage, t);
                        vec![Routed::Forward {
                            target: t,
                            event: ev,
                        }]
                    }
                    None => Vec::new(),
                }
            }
            InputEvent::Key {
                usage,
                pressed: false,
            } => {
                self.physical.remove(&usage);
                if self.swallowed.remove(&usage) {
                    return Vec::new();
                }
                self.key_owner
                    .remove(&usage)
                    .map(|t| Routed::Forward {
                        target: t,
                        event: ev,
                    })
                    .into_iter()
                    .collect()
            }
            InputEvent::Button {
                button,
                pressed: true,
            } => {
                let target = self.button_owner.get(&button).copied().or(current);
                match target {
                    Some(t) => {
                        self.button_owner.insert(button, t);
                        vec![Routed::Forward {
                            target: t,
                            event: ev,
                        }]
                    }
                    None => Vec::new(),
                }
            }
            InputEvent::Button {
                button,
                pressed: false,
            } => self
                .button_owner
                .remove(&button)
                .map(|t| Routed::Forward {
                    target: t,
                    event: ev,
                })
                .into_iter()
                .collect(),
            InputEvent::PointerAbsolute { .. }
            | InputEvent::PointerRelative { .. }
            | InputEvent::Wheel { .. } => current
                .map(|t| Routed::Forward {
                    target: t,
                    event: ev,
                })
                .into_iter()
                .collect(),
        }
    }

    fn is_escape_trigger(&self, usage: HidUsage) -> bool {
        self.escape
            .as_ref()
            .is_some_and(|h| h.trigger == usage && h.modifiers.is_subset(&self.physical))
    }

    /// 释放某个目标上的全部按住状态（设备切换、该会话断开、租约丢失时调用）。
    pub fn release_target(&mut self, target: T) -> Vec<Routed<T>> {
        self.release_where(|t| *t == target)
    }

    /// 释放所有目标上的全部按住状态。
    pub fn release_all(&mut self) -> Vec<Routed<T>> {
        self.release_where(|_| true)
    }

    /// 本地窗口失焦：释放全部，并忘记本地物理按键状态（失焦期间收不到松开事件）。
    pub fn focus_lost(&mut self) -> Vec<Routed<T>> {
        self.physical.clear();
        self.swallowed.clear();
        self.release_all()
    }

    /// 控制端视角下某目标的按住集合，用于生成心跳摘要。
    pub fn held_on(&self, target: T) -> HeldSet {
        let mut set = HeldSet::new();
        for (k, _) in self.key_owner.iter().filter(|(_, t)| **t == target) {
            set.apply(&InputEvent::key_down(*k));
        }
        for (b, _) in self.button_owner.iter().filter(|(_, t)| **t == target) {
            set.apply(&InputEvent::button_down(*b));
        }
        set
    }

    /// 被控端已经自行释放（收到 InputReset）：只清除记录，不生成释放事件。
    pub fn forget_target(&mut self, target: T) {
        self.key_owner.retain(|_, t| *t != target);
        self.button_owner.retain(|_, t| *t != target);
    }

    /// 顺序：按钮 → 普通键 → 修饰键（对每个目标都成立）。
    fn release_where(&mut self, mut pred: impl FnMut(&T) -> bool) -> Vec<Routed<T>> {
        let mut out = Vec::new();
        let buttons: Vec<_> = self
            .button_owner
            .iter()
            .filter(|(_, t)| pred(t))
            .map(|(b, t)| (*b, *t))
            .collect();
        for (b, t) in buttons {
            self.button_owner.remove(&b);
            out.push(Routed::Forward {
                target: t,
                event: InputEvent::button_up(b),
            });
        }
        let keys: Vec<_> = self
            .key_owner
            .iter()
            .filter(|(_, t)| pred(t))
            .map(|(k, t)| (*k, *t))
            .collect();
        let (mods, plain): (Vec<_>, Vec<_>) = keys.into_iter().partition(|(k, _)| k.is_modifier());
        for (k, t) in plain.into_iter().chain(mods) {
            self.key_owner.remove(&k);
            out.push(Routed::Forward {
                target: t,
                event: InputEvent::key_up(k),
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::InjectionLedger;

    type Dev = u8;

    fn fwd(target: Dev, event: InputEvent) -> Routed<Dev> {
        Routed::Forward { target, event }
    }

    #[test]
    fn key_up_follows_key_down_across_switch() {
        let mut r = InputRouter::<Dev>::new(None);
        let a = HidUsage::A;
        assert_eq!(
            r.route(InputEvent::key_down(a), Some(1)),
            vec![fwd(1, InputEvent::key_down(a))]
        );
        // 切到设备 2 后松开：仍发给 1。
        assert_eq!(
            r.route(InputEvent::key_up(a), Some(2)),
            vec![fwd(1, InputEvent::key_up(a))]
        );
        // 本地按下的键，松开时不发给任何远端。
        assert!(r.route(InputEvent::key_down(a), None).is_empty());
        assert!(r.route(InputEvent::key_up(a), Some(2)).is_empty());
    }

    #[test]
    fn repeats_stay_with_owner() {
        let mut r = InputRouter::<Dev>::new(None);
        let a = HidUsage::A;
        r.route(InputEvent::key_down(a), Some(1));
        assert_eq!(
            r.route(InputEvent::key_down(a), Some(2)),
            vec![fwd(1, InputEvent::key_down(a))]
        );
    }

    #[test]
    fn escape_trigger_never_forwarded_and_releases_remote() {
        let hk = EscapeHotkey::new([HidUsage::LEFT_CTRL, HidUsage::LEFT_ALT], HidUsage::PAUSE);
        let mut r = InputRouter::<Dev>::new(Some(hk));
        r.route(InputEvent::key_down(HidUsage::LEFT_CTRL), Some(1));
        r.route(InputEvent::key_down(HidUsage::LEFT_ALT), Some(1));
        let out = r.route(InputEvent::key_down(HidUsage::PAUSE), Some(1));
        assert_eq!(out[0], Routed::Escape);
        assert!(out.iter().all(|o| !matches!(
            o,
            Routed::Forward {
                event: InputEvent::Key {
                    usage: HidUsage::PAUSE,
                    ..
                },
                ..
            }
        )));
        // 修饰键已在远端释放。
        assert!(r.held_on(1).is_empty());
        assert_eq!(out.len(), 3);
        // 触发键的重复和松开都被吞掉；修饰键的物理松开也不再发往远端。
        assert!(
            r.route(InputEvent::key_down(HidUsage::PAUSE), Some(1))
                .is_empty()
        );
        assert!(
            r.route(InputEvent::key_up(HidUsage::PAUSE), Some(1))
                .is_empty()
        );
        assert!(
            r.route(InputEvent::key_up(HidUsage::LEFT_ALT), Some(1))
                .is_empty()
        );
    }

    #[test]
    fn trigger_alone_is_forwarded() {
        let hk = EscapeHotkey::new([HidUsage::LEFT_CTRL], HidUsage::PAUSE);
        let mut r = InputRouter::<Dev>::new(Some(hk));
        assert_eq!(
            r.route(InputEvent::key_down(HidUsage::PAUSE), Some(1)),
            vec![fwd(1, InputEvent::key_down(HidUsage::PAUSE))]
        );
    }

    #[test]
    fn release_target_only_touches_that_target() {
        let mut r = InputRouter::<Dev>::new(None);
        r.route(InputEvent::key_down(HidUsage::LEFT_SHIFT), Some(1));
        r.route(InputEvent::key_down(HidUsage::A), Some(1));
        r.route(InputEvent::key_down(HidUsage::C), Some(2));
        assert_eq!(
            r.release_target(1),
            vec![
                fwd(1, InputEvent::key_up(HidUsage::A)),
                fwd(1, InputEvent::key_up(HidUsage::LEFT_SHIFT))
            ]
        );
        assert!(r.held_on(1).is_empty());
        assert!(r.held_on(2).contains_key(HidUsage::C));
    }

    /// 小型确定性 PRNG，避免为测试引入依赖。
    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// 随机操作序列下：每个目标收到的事件流在被控端账本里从不出现孤立松开，
    /// 控制端视角与被控端账本始终一致，全部释放后所有账本为空。
    #[test]
    fn randomized_router_and_ledgers_stay_consistent() {
        const TARGETS: usize = 3;
        let keys = [
            HidUsage::A,
            HidUsage::C,
            HidUsage::SPACE,
            HidUsage::LEFT_CTRL,
            HidUsage::LEFT_ALT,
            HidUsage::PAUSE,
        ];
        let buttons = [MouseButton::Left, MouseButton::Right];
        let hk = EscapeHotkey::new([HidUsage::LEFT_CTRL, HidUsage::LEFT_ALT], HidUsage::PAUSE);

        for seed in 1..=200u64 {
            let mut rng = XorShift(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut router = InputRouter::<usize>::new(Some(hk.clone()));
            let mut ledgers: Vec<InjectionLedger> =
                (0..TARGETS).map(|_| InjectionLedger::new()).collect();
            let mut current: Option<usize> = Some(0);

            let deliver = |out: Vec<Routed<usize>>, ledgers: &mut Vec<InjectionLedger>| {
                for o in out {
                    if let Routed::Forward { target, event } = o {
                        ledgers[target].admit(event);
                    }
                }
            };

            for _ in 0..500 {
                let out = match rng.below(10) {
                    0..=4 => {
                        let k = keys[rng.below(keys.len() as u64) as usize];
                        let pressed = rng.below(2) == 0;
                        router.route(InputEvent::Key { usage: k, pressed }, current)
                    }
                    5 => {
                        let b = buttons[rng.below(2) as usize];
                        let pressed = rng.below(2) == 0;
                        router.route(InputEvent::Button { button: b, pressed }, current)
                    }
                    6 => {
                        current = match rng.below(TARGETS as u64 + 1) {
                            n if n as usize == TARGETS => None,
                            n => Some(n as usize),
                        };
                        Vec::new()
                    }
                    7 => router.release_target(rng.below(TARGETS as u64) as usize),
                    8 => router.focus_lost(),
                    _ => router.route(InputEvent::PointerRelative { dx: 1, dy: -1 }, current),
                };
                if out.contains(&Routed::Escape) {
                    current = None;
                }
                deliver(out, &mut ledgers);
                for (t, l) in ledgers.iter().enumerate() {
                    assert_eq!(l.held(), &router.held_on(t), "seed {seed}, target {t}");
                    assert_eq!(l.stats().orphan_releases, 0, "seed {seed}, target {t}");
                }
            }
            let out = router.release_all();
            deliver(out, &mut ledgers);
            assert!(ledgers.iter().all(|l| l.held().is_empty()), "seed {seed}");
        }
    }
}
