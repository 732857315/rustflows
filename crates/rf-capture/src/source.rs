use std::collections::{BTreeMap, VecDeque};

use crate::cursor::CursorState;
use crate::display::{DisplayTopology, TopologyDiff};
use crate::error::CaptureError;
use crate::frame::{Frame, FrameLayout, PixelFormat};
use crate::geometry::DamageRect;
use crate::id::{DisplayId, TopologyEpoch};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    display: DisplayId,
    topology_epoch: TopologyEpoch,
    sequence: u64,
    captured_at_ns: u64,
    frame: Frame,
    damage: Vec<DamageRect>,
}

impl CapturedFrame {
    pub fn new(
        display: DisplayId,
        topology_epoch: TopologyEpoch,
        sequence: u64,
        captured_at_ns: u64,
        frame: Frame,
        damage: Vec<DamageRect>,
    ) -> Result<Self, CaptureError> {
        for rect in &damage {
            rect.validate_within(frame.width(), frame.height())?;
        }
        Ok(Self {
            display,
            topology_epoch,
            sequence,
            captured_at_ns,
            frame,
            damage,
        })
    }

    pub const fn display(&self) -> DisplayId {
        self.display
    }

    pub const fn topology_epoch(&self) -> TopologyEpoch {
        self.topology_epoch
    }

    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    pub const fn captured_at_ns(&self) -> u64 {
        self.captured_at_ns
    }

    pub const fn frame(&self) -> &Frame {
        &self.frame
    }

    pub fn damage(&self) -> &[DamageRect] {
        &self.damage
    }

    pub fn into_frame(self) -> Frame {
        self.frame
    }
}

pub trait CaptureSource {
    fn topology(&self) -> &DisplayTopology;
    fn cursor(&self) -> CursorState;
    fn poll_capture(
        &mut self,
        display: DisplayId,
        now_ns: u64,
    ) -> Result<Option<CapturedFrame>, CaptureError>;
}

#[derive(Debug)]
pub struct MemoryCaptureSource {
    topology: DisplayTopology,
    cursor: CursorState,
    frames: BTreeMap<DisplayId, VecDeque<CapturedFrame>>,
}

impl MemoryCaptureSource {
    pub fn new(topology: DisplayTopology) -> Self {
        Self {
            topology,
            cursor: CursorState::hidden(),
            frames: BTreeMap::new(),
        }
    }

    pub fn push(&mut self, frame: CapturedFrame) -> Result<(), CaptureError> {
        let (expected_width, expected_height) = match self.topology.find(frame.display()) {
            Some(display) => display.pixel_size(),
            None => {
                return Err(CaptureError::UnknownDisplay {
                    id: frame.display(),
                });
            }
        };
        let expected_epoch = self.topology.epoch().get();
        let actual_epoch = frame.topology_epoch().get();
        if actual_epoch != expected_epoch {
            return Err(CaptureError::FrameEpochMismatch {
                expected: expected_epoch,
                actual: actual_epoch,
            });
        }
        if frame.frame().width() != expected_width || frame.frame().height() != expected_height {
            return Err(CaptureError::FrameSizeMismatch {
                id: frame.display(),
                expected_width,
                expected_height,
                actual_width: frame.frame().width(),
                actual_height: frame.frame().height(),
            });
        }
        self.frames
            .entry(frame.display())
            .or_default()
            .push_back(frame);
        Ok(())
    }

    pub fn set_cursor(&mut self, cursor: CursorState) {
        self.cursor = cursor;
    }

    pub fn replace_topology(
        &mut self,
        topology: DisplayTopology,
    ) -> Result<TopologyDiff, CaptureError> {
        let current = self.topology.epoch().get();
        let offered = topology.epoch().get();
        if offered < current {
            return Err(CaptureError::StaleTopology { current, offered });
        }
        let diff = self.topology.diff(&topology);
        self.topology = topology;
        self.frames.clear();
        Ok(diff)
    }

    pub fn queued(&self, display: DisplayId) -> usize {
        self.frames.get(&display).map_or(0, VecDeque::len)
    }
}

impl CaptureSource for MemoryCaptureSource {
    fn topology(&self) -> &DisplayTopology {
        &self.topology
    }

    fn cursor(&self) -> CursorState {
        self.cursor
    }

    fn poll_capture(
        &mut self,
        display: DisplayId,
        now_ns: u64,
    ) -> Result<Option<CapturedFrame>, CaptureError> {
        if !self.topology.contains(display) {
            return Err(CaptureError::UnknownDisplay { id: display });
        }
        let release = matches!(
            self.frames.get(&display).and_then(VecDeque::front),
            Some(frame) if frame.captured_at_ns() <= now_ns
        );
        if !release {
            return Ok(None);
        }
        Ok(self.frames.get_mut(&display).and_then(VecDeque::pop_front))
    }
}

#[derive(Debug, Clone, Copy)]
struct SyntheticSchedule {
    next_ns: u64,
    sequence: u64,
}

#[derive(Debug)]
pub struct SyntheticCaptureSource {
    topology: DisplayTopology,
    cursor: CursorState,
    interval_ns: u64,
    schedules: BTreeMap<DisplayId, SyntheticSchedule>,
}

impl SyntheticCaptureSource {
    pub fn new(topology: DisplayTopology, interval_ns: u64) -> Result<Self, CaptureError> {
        if interval_ns == 0 {
            return Err(CaptureError::InvalidInterval);
        }
        let schedules = topology
            .displays()
            .iter()
            .map(|display| {
                (
                    display.id(),
                    SyntheticSchedule {
                        next_ns: 0,
                        sequence: 0,
                    },
                )
            })
            .collect();
        Ok(Self {
            topology,
            cursor: CursorState::hidden(),
            interval_ns,
            schedules,
        })
    }

    pub const fn interval_ns(&self) -> u64 {
        self.interval_ns
    }

    pub fn set_cursor(&mut self, cursor: CursorState) {
        self.cursor = cursor;
    }

    fn synthetic_byte(sequence: u64, index: usize) -> u8 {
        if index % 4 == 3 {
            255
        } else {
            (sequence as u8).wrapping_add((index as u8).wrapping_mul(17))
        }
    }
}

impl CaptureSource for SyntheticCaptureSource {
    fn topology(&self) -> &DisplayTopology {
        &self.topology
    }

    fn cursor(&self) -> CursorState {
        self.cursor
    }

    fn poll_capture(
        &mut self,
        display: DisplayId,
        now_ns: u64,
    ) -> Result<Option<CapturedFrame>, CaptureError> {
        let (width, height) = match self.topology.find(display) {
            Some(descriptor) => descriptor.pixel_size(),
            None => {
                return Err(CaptureError::UnknownDisplay { id: display });
            }
        };
        let schedule = match self.schedules.get_mut(&display) {
            Some(schedule) if now_ns >= schedule.next_ns => schedule,
            Some(_) => return Ok(None),
            None => {
                return Err(CaptureError::UnknownDisplay { id: display });
            }
        };
        schedule.sequence = schedule.sequence.saturating_add(1);
        schedule.next_ns = now_ns.saturating_add(self.interval_ns);
        let sequence = schedule.sequence;
        let layout = FrameLayout::tight(PixelFormat::Bgra8, width, height)?;
        let mut data = vec![0u8; layout.required_len()];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = Self::synthetic_byte(sequence, index);
        }
        let frame = Frame::new(layout, data)?;
        let damage = vec![DamageRect::full(width, height)?];
        CapturedFrame::new(
            display,
            self.topology.epoch(),
            sequence,
            now_ns,
            frame,
            damage,
        )
        .map(Some)
    }
}
