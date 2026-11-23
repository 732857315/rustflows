//! 屏幕：设备的显示器在系统全局坐标（逻辑点）中的位置。

use rf_platform::PlatformBackend;

/// 一块屏幕。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    /// 系统中的显示器编号。
    pub id: u32,
    /// 左上角 x。
    pub x: f64,
    /// 左上角 y。
    pub y: f64,
    /// 宽。
    pub w: f64,
    /// 高。
    pub h: f64,
    /// 是否为主显示器。
    pub primary: bool,
}

impl Screen {
    /// 右边缘。
    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    /// 下边缘。
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    /// 平移后的屏幕。
    pub fn shifted(&self, (dx, dy): (f64, f64)) -> Screen {
        Screen {
            x: self.x + dx,
            y: self.y + dy,
            ..*self
        }
    }

    /// 内部是否重叠（只共享边不算）。
    pub fn overlaps(&self, o: &Screen) -> bool {
        const EPS: f64 = 0.5;
        self.x < o.right() - EPS
            && o.x < self.right() - EPS
            && self.y < o.bottom() - EPS
            && o.y < self.bottom() - EPS
    }

    /// 点是否在屏幕内。
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
}

/// 本机全部屏幕（坐标取整到逻辑点）。系统没有报告显示器列表时退回主显示器。
pub fn local_screens(platform: &dyn PlatformBackend) -> Vec<Screen> {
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
