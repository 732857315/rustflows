use std::fmt;

use crate::error::CaptureError;

pub const MAX_DISPLAY_DIMENSION: u32 = 16_384;
pub const MAX_LOGICAL_DIMENSION: u32 = 65_535;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayId(u64);

impl DisplayId {
    pub fn new(raw: u64) -> Result<Self, CaptureError> {
        if raw == 0 {
            Err(CaptureError::InvalidDisplayId)
        } else {
            Ok(Self(raw))
        }
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DisplayId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TopologyEpoch(u64);

impl TopologyEpoch {
    pub fn new(raw: u64) -> Result<Self, CaptureError> {
        if raw == 0 {
            Err(CaptureError::InvalidTopologyEpoch)
        } else {
            Ok(Self(raw))
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TopologyEpoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

pub const MIN_SCALE_PERMILLE: u32 = 250;
pub const MAX_SCALE_PERMILLE: u32 = 8_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScaleFactor(u32);

impl ScaleFactor {
    pub fn from_permille(permille: u32) -> Result<Self, CaptureError> {
        if (MIN_SCALE_PERMILLE..=MAX_SCALE_PERMILLE).contains(&permille) {
            Ok(Self(permille))
        } else {
            Err(CaptureError::InvalidScale { permille })
        }
    }

    pub fn from_percent(percent: u16) -> Result<Self, CaptureError> {
        let permille = u32::from(percent)
            .checked_mul(10)
            .ok_or(CaptureError::InvalidScale { permille: u32::MAX })?;
        Self::from_permille(permille)
    }

    pub const fn permille(self) -> u32 {
        self.0
    }

    pub fn scaled(self, value: u32) -> u64 {
        (u64::from(value) * u64::from(self.0) + 500) / 1_000
    }
}

pub const MIN_REFRESH_MILLI_HZ: u32 = 1_000;
pub const MAX_REFRESH_MILLI_HZ: u32 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RefreshRate(u32);

impl RefreshRate {
    pub fn from_milli_hz(milli_hz: u32) -> Result<Self, CaptureError> {
        if (MIN_REFRESH_MILLI_HZ..=MAX_REFRESH_MILLI_HZ).contains(&milli_hz) {
            Ok(Self(milli_hz))
        } else {
            Err(CaptureError::InvalidRefresh { milli_hz })
        }
    }

    pub fn from_hz(hz: u32) -> Result<Self, CaptureError> {
        let milli_hz = hz
            .checked_mul(1_000)
            .ok_or(CaptureError::InvalidRefresh { milli_hz: u32::MAX })?;
        Self::from_milli_hz(milli_hz)
    }

    pub const fn milli_hz(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Rotation {
    #[default]
    None,
    Rotate90,
    Rotate180,
    Rotate270,
}

impl Rotation {
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Self::Rotate90 | Self::Rotate270)
    }

    pub const fn degrees(self) -> u16 {
        match self {
            Self::None => 0,
            Self::Rotate90 => 90,
            Self::Rotate180 => 180,
            Self::Rotate270 => 270,
        }
    }
}
