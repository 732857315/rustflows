use crate::error::CaptureError;
use crate::geometry::Rect;
use crate::id::{
    DisplayId, MAX_DISPLAY_DIMENSION, MAX_LOGICAL_DIMENSION, RefreshRate, Rotation, ScaleFactor,
    TopologyEpoch,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayDescriptor {
    id: DisplayId,
    physical_rect: Rect,
    logical_rect: Rect,
    scale: ScaleFactor,
    rotation: Rotation,
    refresh: RefreshRate,
    epoch: TopologyEpoch,
}

impl DisplayDescriptor {
    pub fn new(
        id: DisplayId,
        physical_rect: Rect,
        logical_rect: Rect,
        scale: ScaleFactor,
        rotation: Rotation,
        refresh: RefreshRate,
        epoch: TopologyEpoch,
    ) -> Result<Self, CaptureError> {
        if physical_rect.width() > MAX_DISPLAY_DIMENSION
            || physical_rect.height() > MAX_DISPLAY_DIMENSION
            || logical_rect.width() > MAX_LOGICAL_DIMENSION
            || logical_rect.height() > MAX_LOGICAL_DIMENSION
        {
            return Err(CaptureError::DisplayTooLarge { id });
        }
        let (logical_width, logical_height) = if rotation.swaps_axes() {
            (logical_rect.height(), logical_rect.width())
        } else {
            (logical_rect.width(), logical_rect.height())
        };
        let expected_width = scale.scaled(logical_width);
        let expected_height = scale.scaled(logical_height);
        let width_delta = (i64::from(physical_rect.width()) - expected_width as i64).abs();
        let height_delta = (i64::from(physical_rect.height()) - expected_height as i64).abs();
        if width_delta > 1 || height_delta > 1 {
            return Err(CaptureError::DisplayGeometryMismatch { id });
        }
        Ok(Self {
            id,
            physical_rect,
            logical_rect,
            scale,
            rotation,
            refresh,
            epoch,
        })
    }

    pub const fn id(&self) -> DisplayId {
        self.id
    }

    pub const fn physical_rect(&self) -> Rect {
        self.physical_rect
    }

    pub const fn logical_rect(&self) -> Rect {
        self.logical_rect
    }

    pub const fn scale(&self) -> ScaleFactor {
        self.scale
    }

    pub const fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub const fn refresh(&self) -> RefreshRate {
        self.refresh
    }

    pub const fn epoch(&self) -> TopologyEpoch {
        self.epoch
    }

    pub const fn pixel_size(&self) -> (u32, u32) {
        (self.physical_rect.width(), self.physical_rect.height())
    }

    pub const fn logical_size(&self) -> (u32, u32) {
        (self.logical_rect.width(), self.logical_rect.height())
    }

    pub fn pixel_count(&self) -> u64 {
        self.physical_rect.area()
    }

    pub fn contains_physical_point(&self, x: i32, y: i32) -> bool {
        self.physical_rect
            .contains_point(crate::geometry::Point::new(x, y))
    }

    pub fn same_layout(&self, other: &Self) -> bool {
        self.id == other.id
            && self.physical_rect == other.physical_rect
            && self.logical_rect == other.logical_rect
            && self.scale == other.scale
            && self.rotation == other.rotation
            && self.refresh == other.refresh
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayChange {
    pub id: DisplayId,
    pub before: DisplayDescriptor,
    pub after: DisplayDescriptor,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopologyDiff {
    pub from_epoch: u64,
    pub to_epoch: u64,
    pub added: Vec<DisplayDescriptor>,
    pub removed: Vec<DisplayDescriptor>,
    pub changed: Vec<DisplayChange>,
    pub unchanged: Vec<DisplayId>,
}

impl TopologyDiff {
    pub fn has_changes(&self) -> bool {
        !self.added.is_empty() || !self.removed.is_empty() || !self.changed.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTopology {
    epoch: TopologyEpoch,
    displays: Vec<DisplayDescriptor>,
}

impl DisplayTopology {
    pub fn new(
        epoch: TopologyEpoch,
        mut displays: Vec<DisplayDescriptor>,
    ) -> Result<Self, CaptureError> {
        displays.sort_by_key(|display| display.id());
        for display in &displays {
            if display.epoch() != epoch {
                return Err(CaptureError::DisplayEpochMismatch {
                    id: display.id(),
                    expected: epoch.get(),
                    actual: display.epoch().get(),
                });
            }
        }
        for pair in displays.windows(2) {
            if pair[0].id() == pair[1].id() {
                return Err(CaptureError::DuplicateDisplay { id: pair[0].id() });
            }
        }
        Ok(Self { epoch, displays })
    }

    pub const fn epoch(&self) -> TopologyEpoch {
        self.epoch
    }

    pub fn displays(&self) -> &[DisplayDescriptor] {
        &self.displays
    }

    pub fn len(&self) -> usize {
        self.displays.len()
    }

    pub fn is_empty(&self) -> bool {
        self.displays.is_empty()
    }

    pub fn find(&self, id: DisplayId) -> Option<&DisplayDescriptor> {
        self.displays
            .binary_search_by_key(&id, |display| display.id())
            .ok()
            .map(|index| &self.displays[index])
    }

    pub fn contains(&self, id: DisplayId) -> bool {
        self.find(id).is_some()
    }

    pub fn diff(&self, next: &Self) -> TopologyDiff {
        let mut diff = TopologyDiff {
            from_epoch: self.epoch.get(),
            to_epoch: next.epoch.get(),
            ..TopologyDiff::default()
        };
        for display in &self.displays {
            match next.find(display.id()) {
                Some(after) if display.same_layout(after) => {
                    diff.unchanged.push(display.id());
                }
                Some(after) => diff.changed.push(DisplayChange {
                    id: display.id(),
                    before: display.clone(),
                    after: after.clone(),
                }),
                None => diff.removed.push(display.clone()),
            }
        }
        for display in &next.displays {
            if !self.contains(display.id()) {
                diff.added.push(display.clone());
            }
        }
        diff
    }
}
