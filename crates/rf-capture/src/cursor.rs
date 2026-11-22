use crate::geometry::{Point, Rect};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorState {
    visible: bool,
    position: Point,
    hotspot: Point,
    shape_id: u32,
}

impl CursorState {
    pub const fn new(visible: bool, position: Point, hotspot: Point, shape_id: u32) -> Self {
        Self {
            visible,
            position,
            hotspot,
            shape_id,
        }
    }

    pub const fn hidden() -> Self {
        Self {
            visible: false,
            position: Point::new(0, 0),
            hotspot: Point::new(0, 0),
            shape_id: 0,
        }
    }

    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    pub const fn position(&self) -> Point {
        self.position
    }

    pub const fn hotspot(&self) -> Point {
        self.hotspot
    }

    pub const fn shape_id(&self) -> u32 {
        self.shape_id
    }

    pub fn clamped_to(&self, bounds: Rect) -> Self {
        let max_x = i64::from(bounds.right()) - 1;
        let max_y = i64::from(bounds.bottom()) - 1;
        let x = i64::from(self.position.x).clamp(i64::from(bounds.x()), max_x);
        let y = i64::from(self.position.y).clamp(i64::from(bounds.y()), max_y);
        Self {
            visible: self.visible,
            position: Point::new(x as i32, y as i32),
            hotspot: self.hotspot,
            shape_id: self.shape_id,
        }
    }
}
