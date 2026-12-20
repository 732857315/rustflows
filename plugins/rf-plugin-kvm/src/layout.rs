//! 多设备屏幕排列：本机与任意多台远端设备的全部屏幕在统一桌面坐标（本机全局坐标，逻辑点）中的位置。
//!
//! 每台远端设备作为独立屏幕组（`group = slot`，`slot >= 1`）整体移动（保持该设备系统内的相对位置）。
//! 松手时吸附到本机或其他已放置远端组的上、下、左、右边，保证至少有一段共享边且不与任何已有屏幕重叠，
//! 像系统“显示器排列”一样支持 A | B | C、L 形、上下堆叠等任意多机拓扑。

use rf_plugin::{ArrangeScreen, ArrangeView};
use rf_session::Screen;

fn label(owner: &str, index: usize, count: usize, primary: bool) -> String {
    match (count, primary) {
        (1, _) => owner.to_owned(),
        (_, true) => format!("{owner} {} · 主", index + 1),
        _ => format!("{owner} {}", index + 1),
    }
}

/// 共享边的最小长度（逻辑点），不超过较短一边的一半。
const MIN_SHARED: f64 = 64.0;

fn bbox(screens: &[Screen]) -> (f64, f64, f64, f64) {
    screens.iter().fold(
        (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
        |(x0, y0, x1, y1), s| {
            (
                x0.min(s.x),
                y0.min(s.y),
                x1.max(s.right()),
                y1.max(s.bottom()),
            )
        },
    )
}

fn clamp_range(v: f64, lo: f64, hi: f64) -> Option<f64> {
    (lo <= hi).then(|| v.clamp(lo, hi))
}

/// 单个远端设备的屏幕组。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Group {
    /// 组号 / 槽位（`>= 1`；`0` 保留给本机）。
    pub(crate) slot: u32,
    /// 显示标签（通常为设备名）。
    pub(crate) label: String,
    /// 对方屏幕，使用对方自己的全局坐标。
    pub(crate) remote: Vec<Screen>,
    /// 把对方坐标平移到统一桌面坐标的偏移。
    pub(crate) offset: (f64, f64),
}

impl Group {
    pub(crate) fn placed(&self) -> Vec<Screen> {
        self.remote.iter().map(|s| s.shifted(self.offset)).collect()
    }
}

/// 快捷一键贴边方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapSide {
    Left,
    Right,
    Top,
    Bottom,
}

/// 多远端屏幕排列状态。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layout {
    pub(crate) local: Vec<Screen>,
    pub(crate) groups: Vec<Group>,
}

impl Layout {
    pub(crate) fn new(local: Vec<Screen>) -> Self {
        Self {
            local,
            groups: Vec::new(),
        }
    }

    pub(crate) fn group(&self, slot: u32) -> Option<&Group> {
        self.groups.iter().find(|g| g.slot == slot)
    }

    #[cfg(test)]
    pub(crate) fn placed(&self, slot: u32) -> Vec<Screen> {
        self.group(slot).map(Group::placed).unwrap_or_default()
    }

    /// 收集除了 `exclude_slot` 之外的所有锚点屏幕（本机 + 其他已放置远端组）。
    fn anchors_excluding(&self, exclude_slot: u32) -> Vec<Screen> {
        let mut out = self.local.clone();
        for g in &self.groups {
            if g.slot != exclude_slot && !g.remote.is_empty() {
                out.extend(g.placed());
            }
        }
        out
    }

    /// 默认把指定远端组放到“本机 + 其他已放置组”最右侧边缘、顶部与本机主屏对齐，
    /// 形成 A | B | C 链式相邻布局，便于 B↔C 直接越边切换。
    fn default_offset(&self, slot: u32) -> (f64, f64) {
        let Some(g) = self.group(slot) else {
            return (0.0, 0.0);
        };
        if g.remote.is_empty() {
            return (0.0, 0.0);
        }
        let anchors = self.anchors_excluding(slot);
        let (_, ly0, lx1, _) = bbox(&self.local);
        let ax1 = if anchors.is_empty() {
            lx1
        } else {
            bbox(&anchors).2
        };
        let (rx0, ry0, _, _) = bbox(&g.remote);
        let top = self.local.iter().find(|s| s.primary).map_or(ly0, |s| s.y);
        ((ax1 - rx0).round(), (top - ry0).round())
    }

    /// 新增或替换一个远端组；优先使用 `saved` 偏移，若重叠或不合法则吸附到最近合法边。
    pub(crate) fn add_group(
        &mut self,
        slot: u32,
        label: String,
        remote: Vec<Screen>,
        saved: Option<(f64, f64)>,
    ) {
        self.groups.retain(|g| g.slot != slot);
        let saved_valid = saved.filter(|(x, y)| x.is_finite() && y.is_finite());
        self.groups.push(Group {
            slot,
            label,
            remote,
            offset: saved_valid.unwrap_or((0.0, 0.0)),
        });
        if let Some(g) = self.groups.iter().find(|g| g.slot == slot)
            && !g.remote.is_empty()
        {
            let init = saved_valid.unwrap_or_else(|| self.default_offset(slot));
            if let Some(g_mut) = self.groups.iter_mut().find(|g| g.slot == slot) {
                g_mut.offset = init;
            }
            self.snap(slot);
        }
    }

    /// 更新指定远端组的屏幕列表，保留其当前偏移并重新吸附保证合法。
    pub(crate) fn set_group_remote(&mut self, slot: u32, remote: Vec<Screen>) {
        let need_default;
        if let Some(g) = self.groups.iter_mut().find(|g| g.slot == slot) {
            g.remote = remote;
            need_default = g.offset == (0.0, 0.0);
        } else {
            self.groups.push(Group {
                slot,
                label: format!("设备 {slot}"),
                remote,
                offset: (0.0, 0.0),
            });
            need_default = true;
        }
        if need_default && !self.valid(slot, (0.0, 0.0)) {
            let def = self.default_offset(slot);
            if let Some(g_mut) = self.groups.iter_mut().find(|g| g.slot == slot) {
                g_mut.offset = def;
            }
        }
        if self.group(slot).is_some_and(|g| !g.remote.is_empty()) {
            self.snap(slot);
        }
    }

    /// 移除指定远端组（其余组保持原有位置不变）。
    pub(crate) fn remove_group(&mut self, slot: u32) {
        self.groups.retain(|g| g.slot != slot);
    }

    /// 更新本机屏幕后，依次对各远端组重新吸附避免与新本机屏幕重叠。
    pub(crate) fn set_local(&mut self, local: Vec<Screen>) {
        self.local = local;
        let slots: Vec<u32> = self.groups.iter().map(|g| g.slot).collect();
        for slot in slots {
            if self.group(slot).is_some_and(|g| !g.remote.is_empty()) {
                self.snap(slot);
            }
        }
    }

    /// 一键把指定远端组对齐放到本机屏幕组的左 / 右 / 上 / 下方并吸附。
    pub(crate) fn snap_to(&mut self, slot: u32, side: SnapSide) -> Option<(f64, f64)> {
        let g = self.group(slot)?;
        if g.remote.is_empty() || self.local.is_empty() {
            return None;
        }
        let (lx0, ly0, lx1, ly1) = bbox(&self.local);
        let (rx0, ry0, rx1, ry1) = bbox(&g.remote);
        let top = self.local.iter().find(|s| s.primary).map_or(ly0, |s| s.y);
        let left = self.local.iter().find(|s| s.primary).map_or(lx0, |s| s.x);
        let r_top = g.remote.iter().find(|s| s.primary).map_or(ry0, |s| s.y);
        let r_left = g.remote.iter().find(|s| s.primary).map_or(rx0, |s| s.x);
        let offset = match side {
            SnapSide::Right => ((lx1 - rx0).round(), (top - r_top).round()),
            SnapSide::Left => ((lx0 - rx1).round(), (top - r_top).round()),
            SnapSide::Top => ((left - r_left).round(), (ly0 - ry1).round()),
            SnapSide::Bottom => ((left - r_left).round(), (ly1 - ry0).round()),
        };
        if let Some(g_mut) = self.groups.iter_mut().find(|g| g.slot == slot) {
            g_mut.offset = offset;
        }
        self.snap(slot);
        self.group(slot).map(|g| g.offset)
    }

    /// 排列视图：本机为第 0 组（不可拖动），各远端组为 `group = slot`（可拖动）。
    pub(crate) fn view(&self, active_group: Option<u32>) -> ArrangeView {
        let mut screens: Vec<ArrangeScreen> = self
            .local
            .iter()
            .enumerate()
            .map(|(i, s)| ArrangeScreen {
                label: label("本机", i, self.local.len(), s.primary),
                x: s.x,
                y: s.y,
                width: s.w,
                height: s.h,
                group: 0,
                movable: false,
            })
            .collect();
        for g in &self.groups {
            let placed = g.placed();
            let count = placed.len();
            for (i, s) in placed.iter().enumerate() {
                screens.push(ArrangeScreen {
                    label: label(&g.label, i, count, s.primary),
                    x: s.x,
                    y: s.y,
                    width: s.w,
                    height: s.h,
                    group: g.slot,
                    movable: true,
                });
            }
        }
        ArrangeView {
            screens,
            bounds: self.bounds(),
            active_group,
            cursor: None,
        }
    }

    /// 排列视图容纳区域：本机屏幕向四周各扩展所有远端组宽高之和，拖动过程中保持不变。
    pub(crate) fn bounds(&self) -> (f64, f64, f64, f64) {
        if self.local.is_empty() {
            return (0.0, 0.0, 1.0, 1.0);
        }
        let (lx0, ly0, lx1, ly1) = bbox(&self.local);
        let (mut sum_w, mut sum_h) = (0.0, 0.0);
        for g in &self.groups {
            if !g.remote.is_empty() {
                let (rx0, ry0, rx1, ry1) = bbox(&g.remote);
                sum_w += rx1 - rx0;
                sum_h += ry1 - ry0;
            }
        }
        (
            lx0 - sum_w,
            ly0 - sum_h,
            (lx1 - lx0) + 2.0 * sum_w,
            (ly1 - ly0) + 2.0 * sum_h,
        )
    }

    /// 自由拖动指定远端组（不吸附，不改变越边拓扑），限制在视图区域内。
    pub(crate) fn drag(&mut self, slot: u32, dx: f64, dy: f64) {
        let (bx, by, bw, bh) = self.bounds();
        let Some(g) = self.groups.iter_mut().find(|g| g.slot == slot) else {
            return;
        };
        if g.remote.is_empty() {
            return;
        }
        let (rx0, ry0, rx1, ry1) = bbox(&g.remote);
        let ox = (g.offset.0 + dx).clamp(bx - rx0, bx + bw - rx1);
        let oy = (g.offset.1 + dy).clamp(by - ry0, by + bh - ry1);
        g.offset = (ox, oy);
    }

    fn valid(&self, slot: u32, offset: (f64, f64)) -> bool {
        let Some(g) = self.group(slot) else {
            return false;
        };
        let anchors = self.anchors_excluding(slot);
        g.remote
            .iter()
            .map(|r| r.shifted(offset))
            .all(|r| anchors.iter().all(|a| !r.overlaps(a)))
    }

    /// 吸附指定远端组到离当前位置最近的合法贴边位置（可贴本机或其他已放置远端组）。
    pub(crate) fn snap(&mut self, slot: u32) {
        let Some(g) = self.group(slot) else {
            return;
        };
        if g.remote.is_empty() {
            return;
        }
        let ox = g.offset.0;
        let oy = g.offset.1;
        let remote = g.remote.clone();
        let anchors = self.anchors_excluding(slot);
        let mut best: Option<((f64, f64), f64)> = None;
        for a in &anchors {
            for r in &remote {
                let shared_v = MIN_SHARED.min(a.h.min(r.h) / 2.0);
                let shared_h = MIN_SHARED.min(a.w.min(r.w) / 2.0);
                let oy_side =
                    clamp_range(oy, a.y - r.bottom() + shared_v, a.bottom() - r.y - shared_v);
                let ox_side =
                    clamp_range(ox, a.x - r.right() + shared_h, a.right() - r.x - shared_h);
                let candidates = [
                    oy_side.map(|y| (a.right() - r.x, y)),
                    oy_side.map(|y| (a.x - r.right(), y)),
                    ox_side.map(|x| (x, a.bottom() - r.y)),
                    ox_side.map(|x| (x, a.y - r.bottom())),
                ];
                for c in candidates.into_iter().flatten() {
                    // 取整到逻辑点：越边拓扑要求相邻的边精确相等。
                    let c = (c.0.round(), c.1.round());
                    if !self.valid(slot, c) {
                        continue;
                    }
                    let d = (c.0 - ox).hypot(c.1 - oy);
                    if best.is_none_or(|(_, bd)| d < bd) {
                        best = Some((c, d));
                    }
                }
            }
        }
        let chosen = match best {
            Some((c, _)) => c,
            None => self.default_offset(slot),
        };
        if let Some(g_mut) = self.groups.iter_mut().find(|g| g.slot == slot) {
            g_mut.offset = chosen;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u32, x: f64, y: f64, w: f64, h: f64) -> Screen {
        Screen {
            id,
            x,
            y,
            w,
            h,
            primary: id == 1,
        }
    }

    fn rects_touch(a: &Screen, b: &Screen) -> bool {
        let vertical_edge = (a.x - b.right()).abs() < 0.01 || (a.right() - b.x).abs() < 0.01;
        let horizontal_edge = (a.y - b.bottom()).abs() < 0.01 || (a.bottom() - b.y).abs() < 0.01;
        let v_overlap = a.y.max(b.y) < a.bottom().min(b.bottom());
        let h_overlap = a.x.max(b.x) < a.right().min(b.right());
        (vertical_edge && v_overlap) || (horizontal_edge && h_overlap)
    }

    fn touches_anchors(layout: &Layout, slot: u32) -> bool {
        let placed = layout.placed(slot);
        let anchors = layout.anchors_excluding(slot);
        placed
            .iter()
            .any(|r| anchors.iter().any(|a| rects_touch(r, a)))
    }

    #[test]
    fn default_is_right_of_local_and_valid() {
        let mut l = Layout::new(vec![screen(1, 0.0, 0.0, 1440.0, 900.0)]);
        l.add_group(1, "B".to_owned(), vec![screen(7, 0.0, 0.0, 1920.0, 1080.0)], None);
        assert_eq!(l.placed(1)[0].x, 1440.0);
        assert!(touches_anchors(&l, 1) && l.valid(1, l.group(1).unwrap().offset));
    }

    #[test]
    fn drop_snaps_to_nearest_edge_without_overlap() {
        let local = vec![
            screen(1, 0.0, 0.0, 1440.0, 900.0),
            screen(2, -1920.0, -100.0, 1920.0, 1080.0),
        ];
        let remote = vec![
            screen(5, 0.0, 0.0, 1280.0, 800.0),
            screen(6, 1280.0, 0.0, 1280.0, 800.0),
        ];
        let mut l = Layout::new(local);
        l.add_group(1, "B".to_owned(), remote, None);
        // 拖到本机主屏上方，略有重叠后松手：应贴到主屏上边。
        l.groups[0].offset = (100.0, -700.0);
        l.snap(1);
        assert!(l.valid(1, l.group(1).unwrap().offset) && touches_anchors(&l, 1));
        assert_eq!(l.placed(1)[0].bottom(), 0.0);
        // 拖到左侧屏幕的左边。
        l.groups[0].offset = (-4300.0, 0.0);
        l.snap(1);
        assert!(l.valid(1, l.group(1).unwrap().offset) && touches_anchors(&l, 1));
        let right_edge = l
            .placed(1)
            .iter()
            .map(Screen::right)
            .fold(f64::MIN, f64::max);
        assert_eq!(right_edge, -1920.0);
    }

    #[test]
    fn drag_stays_within_view_bounds() {
        let mut l = Layout::new(vec![screen(1, 0.0, 0.0, 1000.0, 800.0)]);
        l.add_group(1, "B".to_owned(), vec![screen(2, 0.0, 0.0, 500.0, 400.0)], None);
        l.drag(1, 1.0e6, -1.0e6);
        let (bx, by, bw, _) = l.bounds();
        let r = l.placed(1)[0];
        assert!(r.right() <= bx + bw + 0.01 && r.y >= by - 0.01);
    }

    #[test]
    fn three_groups_default_chain_a_b_c_and_b_touches_c() {
        let mut l = Layout::new(vec![screen(1, 0.0, 0.0, 1000.0, 800.0)]);
        l.add_group(1, "WinB".to_owned(), vec![screen(10, 0.0, 0.0, 1920.0, 1080.0)], None);
        l.add_group(2, "PhoneC".to_owned(), vec![screen(20, 0.0, 0.0, 1080.0, 2400.0)], None);
        let b = l.placed(1)[0];
        let c = l.placed(2)[0];
        assert_eq!(b.x, 1000.0);
        assert_eq!(c.x, b.right());
        assert!(rects_touch(&l.local[0], &b));
        assert!(rects_touch(&b, &c));
        assert!(l.valid(1, l.group(1).unwrap().offset));
        assert!(l.valid(2, l.group(2).unwrap().offset));
        let v = l.view(Some(2));
        assert_eq!(v.active_group, Some(2));
        assert_eq!(v.screens.len(), 3);
        assert_eq!(v.screens.iter().filter(|s| s.movable).count(), 2);
        assert_eq!(v.screens[1].group, 1);
        assert_eq!(v.screens[2].group, 2);
    }

    #[test]
    fn group_can_snap_to_other_remote_group_edge() {
        let mut l = Layout::new(vec![screen(1, 0.0, 0.0, 1000.0, 800.0)]);
        l.add_group(1, "B".to_owned(), vec![screen(1, 0.0, 0.0, 1200.0, 900.0)], None);
        l.add_group(2, "C".to_owned(), vec![screen(1, 0.0, 0.0, 800.0, 600.0)], None);
        // 把 C 拖到 B 的下方附近并松手，应吸附到 B 下边（x≈1000, y=900）。
        l.groups[1].offset = (1050.0, 930.0);
        l.snap(2);
        let b = l.placed(1)[0];
        let c = l.placed(2)[0];
        assert_eq!(c.y, b.bottom());
        assert!(rects_touch(&b, &c));
        assert!(l.valid(2, l.group(2).unwrap().offset));
    }

    #[test]
    fn groups_never_overlap_each_other() {
        let mut l = Layout::new(vec![screen(1, 0.0, 0.0, 1000.0, 800.0)]);
        l.add_group(1, "B".to_owned(), vec![screen(1, 0.0, 0.0, 1000.0, 800.0)], None);
        // 故意传入与 B 完全重合的保存偏移，add_group 必须自动吸附到不重叠的合法边。
        l.add_group(
            2,
            "C".to_owned(),
            vec![screen(1, 0.0, 0.0, 1000.0, 800.0)],
            Some((1000.0, 0.0)),
        );
        let a = l.local[0];
        let b = l.placed(1)[0];
        let c = l.placed(2)[0];
        assert!(!a.overlaps(&b));
        assert!(!a.overlaps(&c));
        assert!(!b.overlaps(&c));
        assert!(touches_anchors(&l, 2));
    }

    #[test]
    fn remove_group_keeps_others_placed() {
        let mut l = Layout::new(vec![screen(1, 0.0, 0.0, 1000.0, 800.0)]);
        l.add_group(1, "B".to_owned(), vec![screen(1, 0.0, 0.0, 1200.0, 800.0)], None);
        l.add_group(2, "C".to_owned(), vec![screen(1, 0.0, 0.0, 800.0, 800.0)], None);
        let b_before = l.placed(1);
        l.remove_group(2);
        assert_eq!(l.groups.len(), 1);
        assert_eq!(l.placed(1), b_before);
        assert!(l.placed(2).is_empty());
    }
}
