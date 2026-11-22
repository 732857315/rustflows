use rf_capture::{Frame, FrameLayout, PixelFormat};

use crate::config::CodecConfig;
use crate::error::CodecError;
use crate::packet::{EncodedFrame, EncodedFrameMeta};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EncoderState {
    pub needs_keyframe: bool,
    pub next_sequence: u64,
    pub config_generation: u32,
    pub frames_since_keyframe: u32,
}

pub trait Encoder: std::fmt::Debug {
    fn config(&self) -> &CodecConfig;
    fn state(&self) -> EncoderState;
    fn request_keyframe(&mut self);
    fn reconfigure(&mut self, config: CodecConfig) -> Result<(), CodecError>;
    fn encode(&mut self, frame: &Frame, pts_ns: u64) -> Result<EncodedFrame, CodecError>;
    fn flush(&mut self) -> Result<Vec<EncodedFrame>, CodecError>;
}

#[derive(Debug)]
pub struct RawEncoder {
    config: CodecConfig,
    layout: FrameLayout,
    state: EncoderState,
    last_sequence: Option<u64>,
    force_idr: bool,
}

impl RawEncoder {
    pub fn new(config: CodecConfig) -> Result<Self, CodecError> {
        config.validate()?;
        if !config.kind().is_raw() {
            return Err(CodecError::UnsupportedCodec(config.kind()));
        }
        let layout = config.layout()?;
        Ok(Self {
            config,
            layout,
            state: EncoderState {
                needs_keyframe: true,
                next_sequence: 0,
                config_generation: 0,
                frames_since_keyframe: 0,
            },
            last_sequence: None,
            force_idr: true,
        })
    }

    fn due_for_keyframe(&self) -> bool {
        self.state.needs_keyframe
            || self.force_idr
            || self.last_sequence.is_none()
            || self.state.frames_since_keyframe.saturating_add(1) >= self.config.gop_frames()
    }
}

impl Encoder for RawEncoder {
    fn config(&self) -> &CodecConfig {
        &self.config
    }

    fn state(&self) -> EncoderState {
        self.state
    }

    fn request_keyframe(&mut self) {
        self.state.needs_keyframe = true;
        self.force_idr = true;
    }

    fn reconfigure(&mut self, config: CodecConfig) -> Result<(), CodecError> {
        config.validate()?;
        if !config.kind().is_raw() {
            return Err(CodecError::UnsupportedCodec(config.kind()));
        }
        if config == self.config {
            return Ok(());
        }
        let layout = config.layout()?;
        let generation = self
            .state
            .config_generation
            .checked_add(1)
            .ok_or(CodecError::GenerationExhausted)?;
        self.config = config;
        self.layout = layout;
        self.state.config_generation = generation;
        self.state.needs_keyframe = true;
        self.state.frames_since_keyframe = 0;
        self.last_sequence = None;
        self.force_idr = true;
        Ok(())
    }

    fn encode(&mut self, frame: &Frame, pts_ns: u64) -> Result<EncodedFrame, CodecError> {
        if !self.config.matches_frame(frame) {
            return Err(CodecError::FrameMismatch);
        }
        let sequence = self.state.next_sequence;
        let next_sequence = sequence
            .checked_add(1)
            .ok_or(CodecError::SequenceExhausted)?;
        let keyframe = self.due_for_keyframe();
        let depends_on = if keyframe {
            None
        } else {
            Some(self.last_sequence.ok_or(CodecError::KeyframeRequired)?)
        };
        let data = extract_tight(frame, self.layout)?;
        let meta = EncodedFrameMeta {
            kind: self.config.kind(),
            format: self.config.input_format(),
            width: self.config.width(),
            height: self.config.height(),
            sequence,
            pts_ns,
            keyframe,
            idr: keyframe,
            depends_on,
            config_generation: self.state.config_generation,
        };
        self.state.next_sequence = next_sequence;
        if keyframe {
            self.state.needs_keyframe = false;
            self.state.frames_since_keyframe = 0;
            self.force_idr = false;
        } else {
            self.state.frames_since_keyframe = self.state.frames_since_keyframe.saturating_add(1);
        }
        self.last_sequence = Some(sequence);
        Ok(EncodedFrame::new(meta, data))
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>, CodecError> {
        Ok(Vec::new())
    }
}

fn copy_rows(
    src: &[u8],
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
    dst: &mut Vec<u8>,
) -> Result<(), CodecError> {
    for row in 0..rows {
        let start = row
            .checked_mul(src_stride)
            .ok_or(CodecError::MalformedPayload {
                expected: usize::MAX,
                actual: src.len(),
            })?;
        let end = start
            .checked_add(row_bytes)
            .ok_or(CodecError::MalformedPayload {
                expected: usize::MAX,
                actual: src.len(),
            })?;
        let slice = src.get(start..end).ok_or(CodecError::MalformedPayload {
            expected: end,
            actual: src.len(),
        })?;
        dst.extend_from_slice(slice);
    }
    Ok(())
}

fn extract_tight(frame: &Frame, layout: FrameLayout) -> Result<Vec<u8>, CodecError> {
    if frame.layout() == layout {
        return Ok(frame.data().to_vec());
    }
    if frame.format().is_packed() {
        let bpp = frame
            .format()
            .bytes_per_pixel()
            .ok_or(CodecError::FrameMismatch)? as usize;
        let row_bytes = frame.width() as usize * bpp;
        let rows = frame.height() as usize;
        let mut out = Vec::with_capacity(layout.required_len());
        copy_rows(
            frame.data(),
            frame.stride() as usize,
            row_bytes,
            rows,
            &mut out,
        )?;
        return Ok(out);
    }
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let src_stride = frame.stride() as usize;
    let src_chroma_stride = frame
        .layout()
        .chroma_stride()
        .ok_or(CodecError::FrameMismatch)? as usize;
    let mut out = Vec::with_capacity(layout.required_len());
    copy_rows(
        frame
            .plane(rf_capture::Plane::Y)
            .map_err(|_| CodecError::FrameMismatch)?,
        src_stride,
        width,
        height,
        &mut out,
    )?;
    match frame.format() {
        PixelFormat::Nv12 => {
            copy_rows(
                frame
                    .plane(rf_capture::Plane::Uv)
                    .map_err(|_| CodecError::FrameMismatch)?,
                src_chroma_stride,
                width,
                height / 2,
                &mut out,
            )?;
        }
        PixelFormat::I420 => {
            copy_rows(
                frame
                    .plane(rf_capture::Plane::U)
                    .map_err(|_| CodecError::FrameMismatch)?,
                src_chroma_stride,
                width / 2,
                height / 2,
                &mut out,
            )?;
            copy_rows(
                frame
                    .plane(rf_capture::Plane::V)
                    .map_err(|_| CodecError::FrameMismatch)?,
                src_chroma_stride,
                width / 2,
                height / 2,
                &mut out,
            )?;
        }
        _ => return Err(CodecError::FrameMismatch),
    }
    Ok(out)
}
