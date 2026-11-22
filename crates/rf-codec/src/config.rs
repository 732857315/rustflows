use rf_capture::{Frame, FrameLayout, PixelFormat};

use crate::error::CodecError;
use crate::kind::CodecKind;

pub const MAX_CODEC_DIMENSION: u32 = 16_384;
pub const MAX_FPS: u16 = 240;
pub const MAX_BITRATE_BPS: u32 = 1_000_000_000;
pub const MAX_GOP_FRAMES: u32 = 3_600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowLatencySettings {
    no_b_frames: bool,
    zero_reorder_delay: bool,
    intra_refresh: bool,
}

impl LowLatencySettings {
    pub const fn new(no_b_frames: bool, zero_reorder_delay: bool, intra_refresh: bool) -> Self {
        Self {
            no_b_frames,
            zero_reorder_delay,
            intra_refresh,
        }
    }

    pub const fn no_b_frames(&self) -> bool {
        self.no_b_frames
    }

    pub const fn zero_reorder_delay(&self) -> bool {
        self.zero_reorder_delay
    }

    pub const fn intra_refresh(&self) -> bool {
        self.intra_refresh
    }

    pub const fn is_low_latency(&self) -> bool {
        self.no_b_frames && self.zero_reorder_delay
    }
}

impl Default for LowLatencySettings {
    fn default() -> Self {
        Self::new(true, true, false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecConfig {
    kind: CodecKind,
    width: u32,
    height: u32,
    fps: u16,
    bitrate_bps: u32,
    gop_frames: u32,
    input_format: PixelFormat,
    low_latency: LowLatencySettings,
}

impl CodecConfig {
    pub fn new(
        kind: CodecKind,
        width: u32,
        height: u32,
        input_format: PixelFormat,
    ) -> Result<Self, CodecError> {
        let config = Self {
            kind,
            width,
            height,
            fps: 30,
            bitrate_bps: 8_000_000,
            gop_frames: 60,
            input_format,
            low_latency: LowLatencySettings::default(),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn with_fps(mut self, fps: u16) -> Result<Self, CodecError> {
        if !(1..=MAX_FPS).contains(&fps) {
            return Err(CodecError::InvalidFps(fps));
        }
        self.fps = fps;
        Ok(self)
    }

    pub fn with_bitrate(mut self, bitrate_bps: u32) -> Result<Self, CodecError> {
        if !(1..=MAX_BITRATE_BPS).contains(&bitrate_bps) {
            return Err(CodecError::InvalidBitrate(bitrate_bps));
        }
        self.bitrate_bps = bitrate_bps;
        Ok(self)
    }

    pub fn with_gop(mut self, gop_frames: u32) -> Result<Self, CodecError> {
        if !(1..=MAX_GOP_FRAMES).contains(&gop_frames) {
            return Err(CodecError::InvalidGop(gop_frames));
        }
        self.gop_frames = gop_frames;
        Ok(self)
    }

    pub fn with_low_latency(mut self, low_latency: LowLatencySettings) -> Self {
        self.low_latency = low_latency;
        self
    }

    pub fn with_input_format(mut self, input_format: PixelFormat) -> Result<Self, CodecError> {
        self.input_format = input_format;
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), CodecError> {
        if self.width < 2
            || self.height < 2
            || self.width > MAX_CODEC_DIMENSION
            || self.height > MAX_CODEC_DIMENSION
        {
            return Err(CodecError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if self.input_format.is_yuv420()
            && (!self.width.is_multiple_of(2) || !self.height.is_multiple_of(2))
        {
            return Err(CodecError::OddYuvDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if !(1..=MAX_FPS).contains(&self.fps) {
            return Err(CodecError::InvalidFps(self.fps));
        }
        if !(1..=MAX_BITRATE_BPS).contains(&self.bitrate_bps) {
            return Err(CodecError::InvalidBitrate(self.bitrate_bps));
        }
        if !(1..=MAX_GOP_FRAMES).contains(&self.gop_frames) {
            return Err(CodecError::InvalidGop(self.gop_frames));
        }
        Ok(())
    }

    pub const fn kind(&self) -> CodecKind {
        self.kind
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub const fn fps(&self) -> u16 {
        self.fps
    }

    pub const fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    pub const fn gop_frames(&self) -> u32 {
        self.gop_frames
    }

    pub const fn input_format(&self) -> PixelFormat {
        self.input_format
    }

    pub const fn low_latency(&self) -> LowLatencySettings {
        self.low_latency
    }

    pub fn layout(&self) -> Result<FrameLayout, CodecError> {
        FrameLayout::tight(self.input_format, self.width, self.height).map_err(|_| {
            CodecError::InvalidDimensions {
                width: self.width,
                height: self.height,
            }
        })
    }

    pub fn matches_frame(&self, frame: &Frame) -> bool {
        frame.width() == self.width
            && frame.height() == self.height
            && frame.format() == self.input_format
    }
}
