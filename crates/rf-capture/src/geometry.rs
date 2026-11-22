use crate::error::CaptureError;

pub const MAX_RECT_EXTENT: u32 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Result<Self, CaptureError> {
        if width == 0 || height == 0 {
            return Err(CaptureError::EmptyRect);
        }
        if width > MAX_RECT_EXTENT || height > MAX_RECT_EXTENT {
            return Err(CaptureError::RectTooLarge { width, height });
        }
        let right = i64::from(x) + i64::from(width);
        let bottom = i64::from(y) + i64::from(height);
        if right > i64::from(i32::MAX) || bottom > i64::from(i32::MAX) {
            return Err(CaptureError::RectOutOfBounds {
                x,
                y,
                width,
                height,
            });
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub fn from_size(width: u32, height: u32) -> Result<Self, CaptureError> {
        Self::new(0, 0, width, height)
    }

    pub const fn x(self) -> i32 {
        self.x
    }

    pub const fn y(self) -> i32 {
        self.y
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn origin(self) -> Point {
        Point::new(self.x, self.y)
    }

    pub fn right(self) -> i32 {
        self.x + self.width as i32
    }

    pub fn bottom(self) -> i32 {
        self.y + self.height as i32
    }

    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    pub fn contains_point(self, point: Point) -> bool {
        let px = i64::from(point.x);
        let py = i64::from(point.y);
        px >= i64::from(self.x)
            && py >= i64::from(self.y)
            && px < i64::from(self.right())
            && py < i64::from(self.bottom())
    }

    pub fn contains_rect(self, other: Self) -> bool {
        self.intersection(other) == Some(other)
    }

    pub fn intersects(self, other: Self) -> bool {
        self.intersection(other).is_some()
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let left = i64::from(self.x).max(i64::from(other.x));
        let top = i64::from(self.y).max(i64::from(other.y));
        let right = i64::from(self.right()).min(i64::from(other.right()));
        let bottom = i64::from(self.bottom()).min(i64::from(other.bottom()));
        if right <= left || bottom <= top {
            return None;
        }
        Some(Self {
            x: left as i32,
            y: top as i32,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
        })
    }

    pub fn clamp_to(self, bounds: Self) -> Option<Self> {
        self.intersection(bounds)
    }

    pub fn translated(self, dx: i32, dy: i32) -> Result<Self, CaptureError> {
        let x = i64::from(self.x) + i64::from(dx);
        let y = i64::from(self.y) + i64::from(dy);
        if x < i64::from(i32::MIN)
            || y < i64::from(i32::MIN)
            || x > i64::from(i32::MAX)
            || y > i64::from(i32::MAX)
        {
            return Err(CaptureError::RectOutOfBounds {
                x: self.x,
                y: self.y,
                width: self.width,
                height: self.height,
            });
        }
        Self::new(x as i32, y as i32, self.width, self.height)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl DamageRect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Result<Self, CaptureError> {
        if width == 0 || height == 0 {
            return Err(CaptureError::EmptyRect);
        }
        let right = u64::from(x) + u64::from(width);
        let bottom = u64::from(y) + u64::from(height);
        if right > u64::from(MAX_RECT_EXTENT)
            || bottom > u64::from(MAX_RECT_EXTENT)
            || width > MAX_RECT_EXTENT
            || height > MAX_RECT_EXTENT
        {
            return Err(CaptureError::RectTooLarge { width, height });
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub fn full(width: u32, height: u32) -> Result<Self, CaptureError> {
        Self::new(0, 0, width, height)
    }

    pub const fn x(self) -> u32 {
        self.x
    }

    pub const fn y(self) -> u32 {
        self.y
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub fn right(self) -> u32 {
        self.x + self.width
    }

    pub fn bottom(self) -> u32 {
        self.y + self.height
    }

    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    pub fn validate_within(self, frame_width: u32, frame_height: u32) -> Result<(), CaptureError> {
        if self.right() > frame_width || self.bottom() > frame_height {
            Err(CaptureError::DamageOutOfBounds {
                x: self.x,
                y: self.y,
                width: self.width,
                height: self.height,
            })
        } else {
            Ok(())
        }
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            return None;
        }
        Self::new(left, top, right - left, bottom - top).ok()
    }

    pub fn clamp_to(self, frame_width: u32, frame_height: u32) -> Option<Self> {
        if frame_width == 0 || frame_height == 0 {
            return None;
        }
        self.intersection(Self {
            x: 0,
            y: 0,
            width: frame_width,
            height: frame_height,
        })
    }
}
