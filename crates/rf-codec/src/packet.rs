use rf_capture::{Frame, PixelFormat};

use crate::kind::CodecKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrameMeta {
    pub kind: CodecKind,
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    pub pts_ns: u64,
    pub keyframe: bool,
    pub idr: bool,
    pub depends_on: Option<u64>,
    pub config_generation: u32,
}

impl EncodedFrameMeta {
    pub const fn is_intra(&self) -> bool {
        self.keyframe || self.idr
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    meta: EncodedFrameMeta,
    data: Vec<u8>,
}

impl EncodedFrame {
    pub fn new(meta: EncodedFrameMeta, data: Vec<u8>) -> Self {
        Self { meta, data }
    }

    pub const fn meta(&self) -> &EncodedFrameMeta {
        &self.meta
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn payload_len(&self) -> usize {
        self.data.len()
    }

    pub fn into_parts(self) -> (EncodedFrameMeta, Vec<u8>) {
        (self.meta, self.data)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    frame: Frame,
    sequence: u64,
    pts_ns: u64,
    keyframe: bool,
}

impl DecodedFrame {
    pub fn new(frame: Frame, sequence: u64, pts_ns: u64, keyframe: bool) -> Self {
        Self {
            frame,
            sequence,
            pts_ns,
            keyframe,
        }
    }

    pub const fn frame(&self) -> &Frame {
        &self.frame
    }

    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    pub const fn pts_ns(&self) -> u64 {
        self.pts_ns
    }

    pub const fn keyframe(&self) -> bool {
        self.keyframe
    }

    pub fn into_frame(self) -> Frame {
        self.frame
    }
}
