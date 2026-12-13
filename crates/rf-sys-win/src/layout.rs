//! 显示器布局：物理像素与逻辑点之间的换算。
//!
//! Windows 在每显示器 DPI 感知模式下用物理像素描述所有显示器、光标和注入坐标；
//! 本项目其他平台（以及 KVM 的布局）用逻辑点。这里把每块显示器按自己的缩放换算成逻辑大小，
//! 并让它们在逻辑坐标中保持与主显示器的相邻关系：
//!
//! - 位于主显示器右侧或下方的显示器，按主显示器的缩放换算起点（左/上边缘与主显示器对齐）；
//! - 位于左侧或上方的显示器，按主显示器的缩放换算终点（右/下边缘与主显示器对齐）。
//!
//! 这样常见的“主屏 + 左右或上下扩展屏”在混合缩放下也不会出现缝隙或重叠。

use rf_platform_api::{DisplayDesc, ScreenRect};

/// 一块显示器的物理位置（像素）与缩放。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Monitor {
    /// 编号（`\\.\DISPLAYn` 中的 n）。
    pub id: u32,
    /// 左上角 x（物理像素）。
    pub x: i32,
    /// 左上角 y（物理像素）。
    pub y: i32,
    /// 宽（物理像素）。
    pub width: i32,
    /// 高（物理像素）。
    pub height: i32,
    /// 缩放（有效 DPI / 96）。
    pub scale: f64,
    /// 是否为主显示器。
    pub primary: bool,
}

impl Monitor {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }

    fn distance2(&self, x: i32, y: i32) -> i64 {
        let dx = i64::from((self.x - x).max(0).max(x - (self.x + self.width - 1)));
        let dy = i64::from((self.y - y).max(0).max(y - (self.y + self.height - 1)));
        dx * dx + dy * dy
    }
}

/// 本机全部显示器。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layout {
    monitors: Vec<(Monitor, ScreenRect)>,
}

fn logical_axis(pos: i32, len: i32, scale: f64, primary_scale: f64) -> (f64, f64) {
    let size = f64::from(len) / scale;
    let start = if pos >= 0 {
        f64::from(pos) / primary_scale
    } else {
        f64::from(pos + len) / primary_scale - size
    };
    (start, size)
}

impl Layout {
    /// 由系统枚举到的显示器建立布局。
    pub fn new(mut monitors: Vec<Monitor>) -> Self {
        monitors.retain(|m| m.width > 0 && m.height > 0);
        for m in &mut monitors {
            if !(m.scale.is_finite() && m.scale >= 0.5) {
                m.scale = 1.0;
            }
        }
        let primary_scale = monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .map_or(1.0, |m| m.scale);
        let monitors = monitors
            .into_iter()
            .map(|m| {
                let (x, width) = logical_axis(m.x, m.width, m.scale, primary_scale);
                let (y, height) = logical_axis(m.y, m.height, m.scale, primary_scale);
                (
                    m,
                    ScreenRect {
                        x,
                        y,
                        width,
                        height,
                    },
                )
            })
            .collect();
        Self { monitors }
    }

    /// 显示器列表（逻辑点）。
    pub fn displays(&self) -> Vec<DisplayDesc> {
        self.monitors
            .iter()
            .map(|(m, rect)| DisplayDesc {
                id: m.id,
                rect: *rect,
                primary: m.primary,
            })
            .collect()
    }

    /// 编号对应的显示器；不存在时为主显示器。
    pub fn monitor(&self, id: u32) -> Option<&Monitor> {
        self.monitors
            .iter()
            .map(|(m, _)| m)
            .find(|m| m.id == id)
            .or_else(|| self.primary())
    }

    /// 主显示器。
    pub fn primary(&self) -> Option<&Monitor> {
        self.monitors
            .iter()
            .map(|(m, _)| m)
            .find(|m| m.primary)
            .or_else(|| self.monitors.first().map(|(m, _)| m))
    }

    /// 主显示器物理中心坐标（触控板/绝对指针回退模式下转发输入时，保留四向充足位移余量）。
    pub fn primary_center(&self) -> Option<(i32, i32)> {
        self.primary()
            .map(|m| (m.x + m.width / 2, m.y + m.height / 2))
    }

    /// 虚拟桌面最右下角隐身停泊点：标准 Windows 箭头光标热点在左上角 (0, 0)，
    /// 停在最外侧显示器的 `(right - 1, bottom - 1)` 可让整个光标图案完全落出画面外，
    /// 即使在本地直控模式或系统覆盖层下也彻底消除“残留第二个鼠标”。
    pub fn hidden_park_corner(&self) -> Option<(i32, i32)> {
        self.monitors
            .iter()
            .map(|(m, _)| m)
            .max_by_key(|m| (m.x + m.width, m.y + m.height))
            .map(|m| (m.x + m.width - 1, m.y + m.height - 1))
    }

    /// 返回 `(x_clamped, y_clamped)`：物理坐标 `(x, y)` 在 X / Y 轴上是否正贴虚拟桌面外缘且位移朝外。
    pub fn clamped_edge_axes(&self, x: i32, y: i32, dx: i32, dy: i32) -> (bool, bool) {
        if self.monitors.is_empty() || (dx == 0 && dy == 0) {
            return (false, false);
        }
        let step_x = dx.signum();
        let step_y = dy.signum();
        let next_x_out = step_x != 0
            && !self
                .monitors
                .iter()
                .any(|(m, _)| m.contains(x.saturating_add(step_x), y));
        let next_y_out = step_y != 0
            && !self
                .monitors
                .iter()
                .any(|(m, _)| m.contains(x, y.saturating_add(step_y)));
        (next_x_out, next_y_out)
    }

    /// 判断物理坐标 `(x, y)` 是否正贴在虚拟桌面的外边缘且原始位移 `(dx, dy)` 正试图继续向外推。
    ///
    /// Windows 的 `WH_MOUSE_LL` 在贴边时会把目标点钳位在屏幕边界内导致 `dx == 0`，
    /// 只有这种真正撞到虚拟桌面外缘的方向才需要由 Raw Input（`WM_INPUT`）补发位移，
    /// 避免在屏幕内部或跨本地双屏时重复计入位移。
    pub fn is_clamped_edge_push(&self, x: i32, y: i32, dx: i32, dy: i32) -> bool {
        let (cx, cy) = self.clamped_edge_axes(x, y, dx, dy);
        cx || cy
    }

    /// 包含物理点的显示器；不在任何显示器上时取最近的一块。
    fn at_physical(&self, x: i32, y: i32) -> Option<&(Monitor, ScreenRect)> {
        self.monitors
            .iter()
            .find(|(m, _)| m.contains(x, y))
            .or_else(|| self.monitors.iter().min_by_key(|(m, _)| m.distance2(x, y)))
    }

    /// 物理点所在显示器的缩放。
    pub fn scale_at(&self, x: i32, y: i32) -> f64 {
        self.at_physical(x, y).map_or(1.0, |(m, _)| m.scale)
    }

    /// 物理像素 → 逻辑点。点不在任何显示器上时按 `anchor`（通常是当前光标）所在显示器外推，
    /// 这样顶在屏幕边缘继续移动时仍能得到越过边缘的坐标。
    pub fn to_logical(&self, x: i32, y: i32, anchor: (i32, i32)) -> (f64, f64) {
        let entry = self
            .monitors
            .iter()
            .find(|(m, _)| m.contains(x, y))
            .or_else(|| self.at_physical(anchor.0, anchor.1));
        match entry {
            Some((m, r)) => (
                r.x + f64::from(x - m.x) / m.scale,
                r.y + f64::from(y - m.y) / m.scale,
            ),
            None => (f64::from(x), f64::from(y)),
        }
    }

    /// 逻辑点 → 物理像素，结果总落在某块显示器上。
    pub fn to_physical(&self, x: f64, y: f64) -> (i32, i32) {
        let inside =
            |r: &ScreenRect| x >= r.x && y >= r.y && x < r.x + r.width && y < r.y + r.height;
        let gap = |r: &ScreenRect| {
            let dx = (r.x - x).max(0.0).max(x - (r.x + r.width));
            let dy = (r.y - y).max(0.0).max(y - (r.y + r.height));
            dx * dx + dy * dy
        };
        let entry = self.monitors.iter().find(|(_, r)| inside(r)).or_else(|| {
            self.monitors
                .iter()
                .min_by(|(_, a), (_, b)| gap(a).total_cmp(&gap(b)))
        });
        match entry {
            Some((m, r)) => {
                let px = m.x + ((x - r.x) * m.scale).round() as i32;
                let py = m.y + ((y - r.y) * m.scale).round() as i32;
                (
                    px.clamp(m.x, m.x + m.width - 1),
                    py.clamp(m.y, m.y + m.height - 1),
                )
            }
            None => (x.round() as i32, y.round() as i32),
        }
    }

    /// 物理点限制在显示器范围内：落在某块显示器上则不变，否则贴到 `from` 所在显示器的边缘。
    pub fn clamp_physical(&self, from: (i32, i32), to: (i32, i32)) -> (i32, i32) {
        if self.monitors.iter().any(|(m, _)| m.contains(to.0, to.1)) {
            return to;
        }
        match self.at_physical(from.0, from.1) {
            Some((m, _)) => (
                to.0.clamp(m.x, m.x + m.width - 1),
                to.1.clamp(m.y, m.y + m.height - 1),
            ),
            None => to,
        }
    }

    /// 物理点 → 注入绝对坐标（0..=65535，覆盖整个虚拟桌面，取像素中心）。
    pub fn normalize(&self, x: i32, y: i32) -> (i32, i32) {
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for (m, _) in &self.monitors {
            x0 = x0.min(m.x);
            y0 = y0.min(m.y);
            x1 = x1.max(m.x + m.width);
            y1 = y1.max(m.y + m.height);
        }
        if x0 >= x1 || y0 >= y1 {
            return (0, 0);
        }
        let axis = |p: i32, lo: i32, hi: i32| {
            // 系统按 像素 = 坐标 × 长度 / 65536 取整，取像素中心可以精确落在目标像素上。
            let len = i64::from(hi - lo);
            let v = (2 * i64::from(p - lo) + 1) * 32768 / len;
            v.clamp(0, 65535) as i32
        };
        (axis(x, x0, x1), axis(y, y0, y1))
    }
}

/// 显示器设备名 `\\.\DISPLAY3` 中的编号。
pub fn display_number(device: &str) -> Option<u32> {
    let digits = device.trim_end_matches('\0');
    let start = digits.rfind(|c: char| !c.is_ascii_digit())? + 1;
    digits[start..].parse().ok().filter(|n| *n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: u32, x: i32, y: i32, w: i32, h: i32, scale: f64, primary: bool) -> Monitor {
        Monitor {
            id,
            x,
            y,
            width: w,
            height: h,
            scale,
            primary,
        }
    }

    fn rect(l: &Layout, id: u32) -> (f64, f64, f64, f64) {
        let d = l.displays().into_iter().find(|d| d.id == id).unwrap();
        (d.rect.x, d.rect.y, d.rect.width, d.rect.height)
    }

    #[test]
    fn mixed_scaling_keeps_neighbours_adjacent() {
        // 主屏 4K 200%，右侧 1080p 100%，左侧 1440p 150%。
        let l = Layout::new(vec![
            mon(1, 0, 0, 3840, 2160, 2.0, true),
            mon(2, 3840, 0, 1920, 1080, 1.0, false),
            mon(3, -2560, 0, 2560, 1440, 1.5, false),
        ]);
        assert_eq!(rect(&l, 1), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(rect(&l, 2), (1920.0, 0.0, 1920.0, 1080.0));
        let (x, _, w, _) = rect(&l, 3);
        assert!((x + w).abs() < 1e-9, "左侧显示器的右边缘贴着主屏");
        assert!((w - 2560.0 / 1.5).abs() < 1e-9);
    }

    #[test]
    fn physical_logical_roundtrip_and_extrapolation() {
        let l = Layout::new(vec![
            mon(1, 0, 0, 3840, 2160, 2.0, true),
            mon(2, 3840, 0, 1920, 1080, 1.0, false),
        ]);
        assert_eq!(l.to_logical(3840, 10, (0, 0)), (1920.0, 10.0));
        assert_eq!(l.to_logical(1000, 1000, (0, 0)), (500.0, 500.0));
        assert_eq!(l.to_physical(1920.0, 10.0), (3840, 10));
        assert_eq!(
            l.to_physical(1919.5, 10.0),
            (3839, 20),
            "主屏 200%：半个逻辑点是一个像素"
        );
        assert_eq!(l.to_physical(500.0, 500.0), (1000, 1000));
        // 顶在右边缘继续移动：按光标所在显示器外推到屏幕之外。
        assert_eq!(l.to_logical(5770, 0, (5759, 0)), (3850.0, 0.0));
        // 逻辑点落在屏幕外：贴到最近的显示器。
        assert_eq!(l.to_physical(5000.0, -20.0), (5759, 0));
    }

    #[test]
    fn clamping_and_normalized_coordinates() {
        let l = Layout::new(vec![
            mon(1, 0, 0, 1920, 1080, 1.0, true),
            mon(2, -1280, 0, 1280, 1024, 1.0, false),
        ]);
        assert_eq!(l.clamp_physical((100, 100), (-10, 50)), (-10, 50));
        assert_eq!(l.clamp_physical((100, 100), (100, 2000)), (100, 1079));
        assert_eq!(l.clamp_physical((-100, 100), (-100, 1050)), (-100, 1023));
        // 虚拟桌面从 -1280 到 1920，共 3200 像素。
        assert_eq!(l.normalize(-1280, 0), (10, 30));
        assert_eq!(l.normalize(1919, 1079), (65525, 65505));
        assert_eq!(l.monitor(9).map(|m| m.id), Some(1), "未知编号使用主显示器");
        assert!((l.scale_at(-5, 5) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn bad_scale_and_empty_layouts() {
        let l = Layout::new(vec![mon(1, 0, 0, 800, 600, f64::NAN, false)]);
        assert_eq!(rect(&l, 1), (0.0, 0.0, 800.0, 600.0));
        assert_eq!(l.primary().map(|m| m.id), Some(1));
        let empty = Layout::new(vec![mon(1, 0, 0, 0, 600, 1.0, true)]);
        assert!(empty.displays().is_empty());
        assert_eq!(empty.normalize(5, 5), (0, 0));
        assert_eq!(empty.to_physical(3.4, 4.6), (3, 5));
    }

    #[test]
    fn device_numbers() {
        assert_eq!(display_number(r"\\.\DISPLAY3"), Some(3));
        assert_eq!(display_number("\\\\.\\DISPLAY12\0\0"), Some(12));
        assert_eq!(display_number(r"\\.\DISPLAY"), None);
        assert_eq!(display_number("7"), None);
    }

    #[test]
    fn detects_clamped_outer_edge_push_without_firing_on_interior_or_neighbor_monitor() {
        let l = Layout::new(vec![
            mon(1, 0, 0, 1920, 1080, 1.0, true),
            mon(2, 1920, 0, 1920, 1080, 1.0, false),
        ]);
        assert_eq!(l.primary_center(), Some((960, 540)));
        assert_eq!(l.hidden_park_corner(), Some((3839, 1079)));
        // 主屏内部移动：不是贴边。
        assert!(!l.is_clamped_edge_push(500, 500, 10, 0));
        // 主屏右缘往右推：紧邻副屏 2，未被系统钳位。
        assert!(!l.is_clamped_edge_push(1919, 500, 5, 0));
        // 主屏左缘往左推：已贴虚拟桌面外缘且方向朝外，必须补发 Raw Input。
        assert!(l.is_clamped_edge_push(0, 500, -5, 0));
        // 主屏左缘往右退回屏幕内：不应补发。
        assert!(!l.is_clamped_edge_push(0, 500, 5, 0));
        // 副屏最右缘往右推：外缘。
        assert!(l.is_clamped_edge_push(3839, 500, 3, 0));
        // 顶边往上推：外缘。
        assert!(l.is_clamped_edge_push(500, 0, 0, -2));
    }
}
