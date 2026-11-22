//! 屏幕排列：本机与对方的全部屏幕在统一桌面坐标（本机全局坐标，逻辑点）中的位置。
//!
//! 对方的屏幕作为一组整体移动（保持对方系统中的相对位置）。松手时吸附到本机某块屏幕的
//! 上、下、左、右边，保证至少有一段共享边且不与本机屏幕重叠，像系统“显示器排列”一样。

use rf_platform::PlatformBackend;
use rf_plugin::{ArrangeScreen, ArrangeView};

/// 一块屏幕。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Screen {
    pub(crate) id: u32,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) w: f64,
    pub(crate) h: f64,
    pub(crate) primary: bool,
}

impl Screen {
    pub(crate) fn right(&self) -> f64 {
        self.x + self.w
    }

    pub(crate) fn bottom(&self) -> f64 {
        self.y + self.h
    }

    fn shifted(&self, (dx, dy): (f64, f64)) -> Screen {
        Screen {
            x: self.x + dx,
            y: self.y + dy,
            ..*self
        }
    }

    /// 内部是否重叠（只共享边不算）。
    pub(crate) fn overlaps(&self, o: &Screen) -> bool {
        const EPS: f64 = 0.5;
        self.x < o.right() - EPS
            && o.x < self.right() - EPS
            && self.y < o.bottom() - EPS
            && o.y < self.bottom() - EPS
    }

    pub(crate) fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// 本机全部屏幕（坐标取整到逻辑点）。系统没有报告显示器列表时退回主显示器。
pub(crate) fn local_screens(platform: &dyn PlatformBackend) -> Vec<Screen> {
    let mut screens: Vec<Screen> = platform
        .displays()
        .into_iter()
        .map(|d| Screen {
            id: d.id,
            x: d.rect.x.round(),
            y: d.rect.y.round(),
            w: d.rect.width.round().max(1.0),
            h: d.rect.height.round().max(1.0),
            primary: d.primary,
        })
        .collect();
    if screens.is_empty()
        && let Some(r) = platform.main_display()
    {
        screens.push(Screen {
            id: 0,
            x: r.x.round(),
            y: r.y.round(),
            w: r.width.round().max(1.0),
            h: r.height.round().max(1.0),
            primary: true,
        });
    }
    screens
}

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

/// 排列状态。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Arrangement {
    pub(crate) local: Vec<Screen>,
    /// 对方屏幕，使用对方自己的全局坐标。
    pub(crate) remote: Vec<Screen>,
    /// 把对方坐标平移到统一桌面坐标的偏移。
    pub(crate) offset: (f64, f64),
}

impl Arrangement {
    /// 默认把对方放在本机全部屏幕的右侧、顶部与本机主屏对齐，然后吸附。
    pub(crate) fn new(local: Vec<Screen>, remote: Vec<Screen>) -> Self {
        let mut a = Self {
            local,
            remote,
            offset: (0.0, 0.0),
        };
        a.offset = a.default_offset();
        a.snap();
        a
    }

    /// 本机全部屏幕右侧、顶部与本机主屏对齐。这个位置一定不与本机屏幕重叠。
    fn default_offset(&self) -> (f64, f64) {
        let (_, ly0, lx1, _) = bbox(&self.local);
        let (rx0, ry0, _, _) = bbox(&self.remote);
        let top = self.local.iter().find(|s| s.primary).map_or(ly0, |s| s.y);
        ((lx1 - rx0).round(), (top - ry0).round())
    }

    /// 使用上次保存的位置（若仍合法则保持，否则吸附到最近的合法位置）。
    pub(crate) fn with_offset(
        local: Vec<Screen>,
        remote: Vec<Screen>,
        offset: Option<(f64, f64)>,
    ) -> Self {
        let mut a = Self::new(local, remote);
        if let Some(o) = offset.filter(|(x, y)| x.is_finite() && y.is_finite()) {
            a.offset = o;
            a.snap();
        }
        a
    }

    /// 排列视图：本机屏幕为第 0 组（不可拖动），对方屏幕为第 1 组。
    pub(crate) fn view(&self) -> ArrangeView {
        let local = self.local.iter().enumerate().map(|(i, s)| ArrangeScreen {
            label: label("本机", i, self.local.len(), s.primary),
            x: s.x,
            y: s.y,
            width: s.w,
            height: s.h,
            group: 0,
            movable: false,
        });
        let placed = self.placed_remote();
        let remote = placed.iter().enumerate().map(|(i, s)| ArrangeScreen {
            label: label("对方", i, placed.len(), s.primary),
            x: s.x,
            y: s.y,
            width: s.w,
            height: s.h,
            group: 1,
            movable: true,
        });
        ArrangeView {
            screens: local.chain(remote).collect(),
            bounds: self.bounds(),
        }
    }

    /// 对方屏幕在统一桌面坐标中的位置。
    pub(crate) fn placed_remote(&self) -> Vec<Screen> {
        self.remote.iter().map(|s| s.shifted(self.offset)).collect()
    }

    /// 排列视图需要容纳的区域：本机屏幕向四周各扩展一个对方屏幕组的大小。
    /// 在拖动过程中保持不变，视图缩放不会跳动。
    pub(crate) fn bounds(&self) -> (f64, f64, f64, f64) {
        let (lx0, ly0, lx1, ly1) = bbox(&self.local);
        let (rx0, ry0, rx1, ry1) = bbox(&self.remote);
        let (rw, rh) = (rx1 - rx0, ry1 - ry0);
        (
            lx0 - rw,
            ly0 - rh,
            (lx1 - lx0) + 2.0 * rw,
            (ly1 - ly0) + 2.0 * rh,
        )
    }

    /// 自由拖动（不吸附），限制在视图区域内。
    pub(crate) fn drag(&mut self, dx: f64, dy: f64) {
        let (bx, by, bw, bh) = self.bounds();
        let (rx0, ry0, rx1, ry1) = bbox(&self.remote);
        let ox = (self.offset.0 + dx).clamp(bx - rx0, bx + bw - rx1);
        let oy = (self.offset.1 + dy).clamp(by - ry0, by + bh - ry1);
        self.offset = (ox, oy);
    }

    fn valid(&self, offset: (f64, f64)) -> bool {
        self.remote
            .iter()
            .map(|r| r.shifted(offset))
            .all(|r| self.local.iter().all(|l| !r.overlaps(l)))
    }

    /// 吸附到离当前位置最近的合法贴边位置。
    pub(crate) fn snap(&mut self) {
        let (ox, oy) = self.offset;
        let mut best: Option<((f64, f64), f64)> = None;
        for l in &self.local {
            for r in &self.remote {
                let shared_v = MIN_SHARED.min(l.h.min(r.h) / 2.0);
                let shared_h = MIN_SHARED.min(l.w.min(r.w) / 2.0);
                let oy_side =
                    clamp_range(oy, l.y - r.bottom() + shared_v, l.bottom() - r.y - shared_v);
                let ox_side =
                    clamp_range(ox, l.x - r.right() + shared_h, l.right() - r.x - shared_h);
                let candidates = [
                    oy_side.map(|y| (l.right() - r.x, y)),
                    oy_side.map(|y| (l.x - r.right(), y)),
                    ox_side.map(|x| (x, l.bottom() - r.y)),
                    ox_side.map(|x| (x, l.y - r.bottom())),
                ];
                for c in candidates.into_iter().flatten() {
                    // 取整到逻辑点：越边拓扑要求相邻的边精确相等。
                    let c = (c.0.round(), c.1.round());
                    if !self.valid(c) {
                        continue;
                    }
                    let d = (c.0 - ox).hypot(c.1 - oy);
                    if best.is_none_or(|(_, bd)| d < bd) {
                        best = Some((c, d));
                    }
                }
            }
        }
        self.offset = match best {
            Some((c, _)) => c,
            None => self.default_offset(),
        };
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

    fn touches(a: &Arrangement) -> bool {
        a.placed_remote().iter().any(|r| {
            a.local.iter().any(|l| {
                let vertical_edge =
                    (r.x - l.right()).abs() < 0.01 || (r.right() - l.x).abs() < 0.01;
                let horizontal_edge =
                    (r.y - l.bottom()).abs() < 0.01 || (r.bottom() - l.y).abs() < 0.01;
                let v_overlap = r.y.max(l.y) < r.bottom().min(l.bottom());
                let h_overlap = r.x.max(l.x) < r.right().min(l.right());
                (vertical_edge && v_overlap) || (horizontal_edge && h_overlap)
            })
        })
    }

    #[test]
    fn default_is_right_of_local_and_valid() {
        let a = Arrangement::new(
            vec![screen(1, 0.0, 0.0, 1440.0, 900.0)],
            vec![screen(7, 0.0, 0.0, 1920.0, 1080.0)],
        );
        assert_eq!(a.placed_remote()[0].x, 1440.0);
        assert!(touches(&a) && a.valid(a.offset));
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
        let mut a = Arrangement::new(local, remote);
        // 拖到本机主屏上方，略有重叠后松手：应贴到主屏上边。
        a.offset = (100.0, -700.0);
        a.snap();
        assert!(a.valid(a.offset) && touches(&a));
        assert_eq!(a.placed_remote()[0].bottom(), 0.0);
        // 拖到左侧屏幕的左边。
        a.offset = (-4300.0, 0.0);
        a.snap();
        assert!(a.valid(a.offset) && touches(&a));
        let right_edge = a
            .placed_remote()
            .iter()
            .map(|s| s.right())
            .fold(f64::MIN, f64::max);
        assert_eq!(right_edge, -1920.0);
    }

    #[test]
    fn drag_stays_within_view_bounds() {
        let mut a = Arrangement::new(
            vec![screen(1, 0.0, 0.0, 1000.0, 800.0)],
            vec![screen(2, 0.0, 0.0, 500.0, 400.0)],
        );
        a.drag(1.0e6, -1.0e6);
        let (bx, by, bw, _) = a.bounds();
        let r = a.placed_remote()[0];
        assert!(r.right() <= bx + bw + 0.01 && r.y >= by - 0.01);
    }
}
