use std::collections::BTreeMap;

use rf_input::DisplayId;
use rf_proto::DeviceId;
use thiserror::Error;

pub type Epoch = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LogicalPoint {
    pub x: i64,
    pub y: i64,
}

impl LogicalPoint {
    pub const fn new(x: i64, y: i64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NormalizedPoint {
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum GeometryError {
    #[error("rectangle dimensions must be positive")]
    EmptyRect,
    #[error("display scale {0} is outside 100..=10000")]
    InvalidScale(u32),
    #[error("corner dead zone {0} permille exceeds 500")]
    InvalidDeadZone(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LogicalRect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl LogicalRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Result<Self, GeometryError> {
        if width == 0 || height == 0 {
            Err(GeometryError::EmptyRect)
        } else {
            Ok(Self {
                x,
                y,
                width,
                height,
            })
        }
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

    pub const fn left(self) -> i64 {
        self.x as i64
    }

    pub const fn right(self) -> i64 {
        self.x as i64 + self.width as i64
    }

    pub const fn top(self) -> i64 {
        self.y as i64
    }

    pub const fn bottom(self) -> i64 {
        self.y as i64 + self.height as i64
    }

    pub const fn contains(self, point: LogicalPoint) -> bool {
        point.x >= self.left()
            && point.x < self.right()
            && point.y >= self.top()
            && point.y < self.bottom()
    }

    pub fn clamp_point(self, point: LogicalPoint) -> LogicalPoint {
        LogicalPoint {
            x: point.x.clamp(self.left(), self.right() - 1),
            y: point.y.clamp(self.top(), self.bottom() - 1),
        }
    }

    pub fn center(self) -> LogicalPoint {
        LogicalPoint {
            x: (self.left() + self.right() - 1) / 2,
            y: (self.top() + self.bottom() - 1) / 2,
        }
    }

    pub fn normalize(self, point: LogicalPoint) -> NormalizedPoint {
        let clamped = self.clamp_point(point);
        NormalizedPoint {
            x: normalize_axis(clamped.x - self.left(), self.width),
            y: normalize_axis(clamped.y - self.top(), self.height),
        }
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.left() < other.right()
            && other.left() < self.right()
            && self.top() < other.bottom()
            && other.top() < self.bottom()
    }
}

fn normalize_axis(offset: i64, size: u32) -> u16 {
    if size <= 1 {
        return 0;
    }
    let span = u128::from(size) - 1;
    let offset = offset.clamp(0, i64::from(size) - 1) as u128;
    ((offset * 65_535 + span / 2) / span) as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DisplayScale {
    milli: u32,
}

impl DisplayScale {
    pub const NORMAL: DisplayScale = DisplayScale { milli: 1000 };

    pub const fn new(milli: u32) -> Result<Self, GeometryError> {
        if milli >= 100 && milli <= 10_000 {
            Ok(Self { milli })
        } else {
            Err(GeometryError::InvalidScale(milli))
        }
    }

    pub const fn milli(self) -> u32 {
        self.milli
    }
}

impl Default for DisplayScale {
    fn default() -> Self {
        Self::NORMAL
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    #[default]
    None,
    Cw90,
    Cw180,
    Cw270,
}

impl Rotation {
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Rotation::Cw90 | Rotation::Cw270)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    id: DisplayId,
    device: DeviceId,
    rect: LogicalRect,
    scale: DisplayScale,
    rotation: Rotation,
    scale_epoch: Epoch,
    rotation_epoch: Epoch,
}

impl DisplayInfo {
    pub fn new(
        id: DisplayId,
        device: DeviceId,
        rect: LogicalRect,
        scale: DisplayScale,
        rotation: Rotation,
    ) -> Self {
        Self {
            id,
            device,
            rect,
            scale,
            rotation,
            scale_epoch: 0,
            rotation_epoch: 0,
        }
    }

    pub const fn id(&self) -> DisplayId {
        self.id
    }

    pub const fn device(&self) -> DeviceId {
        self.device
    }

    pub const fn rect(&self) -> LogicalRect {
        self.rect
    }

    pub const fn scale(&self) -> DisplayScale {
        self.scale
    }

    pub const fn rotation(&self) -> Rotation {
        self.rotation
    }

    pub const fn scale_epoch(&self) -> Epoch {
        self.scale_epoch
    }

    pub const fn rotation_epoch(&self) -> Epoch {
        self.rotation_epoch
    }

    pub fn physical_size(&self) -> (u32, u32) {
        let wide = ((u64::from(self.rect.width()) * u64::from(self.scale.milli()) + 500) / 1000)
            .min(u64::from(u32::MAX)) as u32;
        let high = ((u64::from(self.rect.height()) * u64::from(self.scale.milli()) + 500) / 1000)
            .min(u64::from(u32::MAX)) as u32;
        if self.rotation.swaps_axes() {
            (high, wide)
        } else {
            (wide, high)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TopologyEpochs {
    pub topology: Epoch,
    pub scale: Epoch,
    pub rotation: Epoch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub const ALL: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Edge::Left | Edge::Right)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crossing {
    pub from: DisplayId,
    pub edge: Edge,
    pub to: DisplayId,
    pub to_device: DeviceId,
    pub shared_fraction: u16,
    pub entry: LogicalPoint,
    pub target_normalized: NormalizedPoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeOutcome {
    NoNeighbor,
    DeadZone { neighbor: DisplayId },
    Cross(Crossing),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TopologyError {
    #[error(transparent)]
    Geometry(#[from] GeometryError),
    #[error("display {0:?} already exists")]
    DuplicateDisplay(DisplayId),
    #[error("display {0:?} does not exist")]
    UnknownDisplay(DisplayId),
    #[error("display {0:?} overlaps display {1:?}")]
    OverlappingDisplays(DisplayId, DisplayId),
    #[error("display {0:?} has ambiguous {1:?} adjacency")]
    AmbiguousAdjacency(DisplayId, Edge),
    #[error("display {0:?} cannot change device")]
    DeviceMismatch(DisplayId),
}

#[derive(Debug, Clone, Default)]
pub struct DesktopTopology {
    displays: BTreeMap<DisplayId, DisplayInfo>,
    epochs: TopologyEpochs,
    corner_dead_zone_permille: u16,
}

impl DesktopTopology {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_displays(
        displays: impl IntoIterator<Item = DisplayInfo>,
    ) -> Result<Self, TopologyError> {
        let mut topology = Self::new();
        for display in displays {
            topology.add_display(display)?;
        }
        Ok(topology)
    }

    pub const fn epochs(&self) -> TopologyEpochs {
        self.epochs
    }

    pub const fn corner_dead_zone_permille(&self) -> u16 {
        self.corner_dead_zone_permille
    }

    pub fn set_corner_dead_zone(&mut self, permille: u16) -> Result<(), TopologyError> {
        if permille > 500 {
            return Err(GeometryError::InvalidDeadZone(permille).into());
        }
        self.corner_dead_zone_permille = permille;
        Ok(())
    }

    pub fn displays(&self) -> impl Iterator<Item = &DisplayInfo> {
        self.displays.values()
    }

    pub fn display(&self, id: DisplayId) -> Option<&DisplayInfo> {
        self.displays.get(&id)
    }

    pub fn display_at(&self, point: LogicalPoint) -> Option<&DisplayInfo> {
        self.displays
            .values()
            .find(|display| display.rect.contains(point))
    }

    pub fn display_ids_for_device(&self, device: DeviceId) -> impl Iterator<Item = DisplayId> + '_ {
        self.displays
            .values()
            .filter(move |display| display.device == device)
            .map(|display| display.id)
    }

    pub fn nearest_display_for_device(
        &self,
        device: DeviceId,
        point: LogicalPoint,
    ) -> Option<DisplayId> {
        self.displays
            .values()
            .filter(|display| display.device == device)
            .min_by_key(|display| (distance_squared(display.rect, point), display.id))
            .map(|display| display.id)
    }

    pub fn normalized_point(&self, id: DisplayId, point: LogicalPoint) -> Option<NormalizedPoint> {
        self.displays
            .get(&id)
            .map(|display| display.rect.normalize(point))
    }

    pub fn add_display(&mut self, info: DisplayInfo) -> Result<(), TopologyError> {
        if self.displays.contains_key(&info.id) {
            return Err(TopologyError::DuplicateDisplay(info.id));
        }
        let id = info.id;
        self.displays.insert(id, info);
        if let Err(error) = validate_displays(&self.displays) {
            self.displays.remove(&id);
            return Err(error);
        }
        self.epochs.topology = self.epochs.topology.saturating_add(1);
        Ok(())
    }

    pub fn remove_display(&mut self, id: DisplayId) -> Option<DisplayInfo> {
        let removed = self.displays.remove(&id);
        if removed.is_some() {
            self.epochs.topology = self.epochs.topology.saturating_add(1);
        }
        removed
    }

    pub fn replace_display(&mut self, info: DisplayInfo) -> Result<DisplayInfo, TopologyError> {
        let old = self
            .displays
            .get(&info.id)
            .cloned()
            .ok_or(TopologyError::UnknownDisplay(info.id))?;
        if old.device != info.device {
            return Err(TopologyError::DeviceMismatch(info.id));
        }
        let rect_changed = old.rect != info.rect;
        let scale_changed = old.scale != info.scale;
        let rotation_changed = old.rotation != info.rotation;
        let mut next = info;
        next.scale_epoch = old.scale_epoch.saturating_add(u64::from(scale_changed));
        next.rotation_epoch = old
            .rotation_epoch
            .saturating_add(u64::from(rotation_changed));
        self.displays.insert(next.id, next);
        if let Err(error) = validate_displays(&self.displays) {
            self.displays.insert(old.id, old);
            return Err(error);
        }
        if rect_changed {
            self.epochs.topology = self.epochs.topology.saturating_add(1);
        }
        if scale_changed {
            self.epochs.scale = self.epochs.scale.saturating_add(1);
        }
        if rotation_changed {
            self.epochs.rotation = self.epochs.rotation.saturating_add(1);
        }
        Ok(old)
    }

    pub fn probe_edge(
        &self,
        from: DisplayId,
        edge: Edge,
        point: LogicalPoint,
    ) -> Result<EdgeOutcome, TopologyError> {
        let source = self
            .displays
            .get(&from)
            .ok_or(TopologyError::UnknownDisplay(from))?;
        let coordinate = if edge.is_horizontal() {
            point.y.clamp(source.rect.top(), source.rect.bottom() - 1)
        } else {
            point.x.clamp(source.rect.left(), source.rect.right() - 1)
        };
        let mut hit: Option<(i64, i64, DisplayId)> = None;
        for other in self.displays.values() {
            if other.id == from {
                continue;
            }
            let Some((start, end)) = shared_segment(source.rect, other.rect, edge) else {
                continue;
            };
            if coordinate < start || coordinate >= end {
                continue;
            }
            if hit.is_none_or(|(_, _, id)| other.id < id) {
                hit = Some((start, end, other.id));
            }
        }
        let Some((start, end, neighbor_id)) = hit else {
            return Ok(EdgeOutcome::NoNeighbor);
        };
        let span = (end - start) as u128;
        let offset = (coordinate - start) as u128;
        let shared_fraction = ((offset * 65_535 + span / 2) / span) as u16;
        let dead = (u128::from(self.corner_dead_zone_permille) * 65_535 + 500) / 1000;
        if u128::from(shared_fraction) < dead
            || u128::from(shared_fraction) > 65_535u128.saturating_sub(dead)
        {
            return Ok(EdgeOutcome::DeadZone {
                neighbor: neighbor_id,
            });
        }
        let target = self
            .displays
            .get(&neighbor_id)
            .ok_or(TopologyError::UnknownDisplay(neighbor_id))?;
        let entry = match edge {
            Edge::Right => LogicalPoint::new(target.rect.left(), coordinate),
            Edge::Left => LogicalPoint::new(target.rect.right() - 1, coordinate),
            Edge::Bottom => LogicalPoint::new(coordinate, target.rect.top()),
            Edge::Top => LogicalPoint::new(coordinate, target.rect.bottom() - 1),
        };
        Ok(EdgeOutcome::Cross(Crossing {
            from,
            edge,
            to: target.id,
            to_device: target.device,
            shared_fraction,
            entry,
            target_normalized: target.rect.normalize(entry),
        }))
    }
}

fn distance_squared(rect: LogicalRect, point: LogicalPoint) -> u128 {
    let center = rect.center();
    let dx = i128::from(center.x) - i128::from(point.x);
    let dy = i128::from(center.y) - i128::from(point.y);
    (dx * dx + dy * dy) as u128
}

fn shared_segment(a: LogicalRect, b: LogicalRect, edge: Edge) -> Option<(i64, i64)> {
    let (start, end) = match edge {
        Edge::Right if b.left() == a.right() => (a.top().max(b.top()), a.bottom().min(b.bottom())),
        Edge::Left if b.right() == a.left() => (a.top().max(b.top()), a.bottom().min(b.bottom())),
        Edge::Bottom if b.top() == a.bottom() => (a.left().max(b.left()), a.right().min(b.right())),
        Edge::Top if b.bottom() == a.top() => (a.left().max(b.left()), a.right().min(b.right())),
        _ => return None,
    };
    if end > start {
        Some((start, end))
    } else {
        None
    }
}

fn validate_displays(displays: &BTreeMap<DisplayId, DisplayInfo>) -> Result<(), TopologyError> {
    let values: Vec<&DisplayInfo> = displays.values().collect();
    for (index, left) in values.iter().enumerate() {
        for right in values.iter().skip(index + 1) {
            if left.rect.overlaps(right.rect) {
                return Err(TopologyError::OverlappingDisplays(left.id, right.id));
            }
        }
    }
    for display in &values {
        for edge in Edge::ALL {
            let mut segments = Vec::new();
            for other in &values {
                if other.id == display.id {
                    continue;
                }
                if let Some((start, end)) = shared_segment(display.rect, other.rect, edge) {
                    segments.push((start, end, other.id));
                }
            }
            for (index, first) in segments.iter().enumerate() {
                for second in segments.iter().skip(index + 1) {
                    if first.0.max(second.0) < first.1.min(second.1) {
                        return Err(TopologyError::AmbiguousAdjacency(display.id, edge));
                    }
                }
            }
        }
    }
    Ok(())
}
