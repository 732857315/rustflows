use rf_capture::{Frame, FrameLayout};

use crate::config::CodecConfig;
use crate::error::CodecError;
use crate::packet::{DecodedFrame, EncodedFrame};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DecoderState {
    pub needs_keyframe: bool,
    pub broken: bool,
    pub last_sequence: Option<u64>,
    pub decoded_frames: u64,
}

pub trait Decoder: std::fmt::Debug {
    fn config(&self) -> &CodecConfig;
    fn state(&self) -> DecoderState;
    fn reconfigure(&mut self, config: CodecConfig) -> Result<(), CodecError>;
    fn decode(&mut self, packet: &EncodedFrame) -> Result<DecodedFrame, CodecError>;
}

#[derive(Debug)]
pub struct RawDecoder {
    config: CodecConfig,
    layout: FrameLayout,
    state: DecoderState,
}

impl RawDecoder {
    pub fn new(config: CodecConfig) -> Result<Self, CodecError> {
        config.validate()?;
        if !config.kind().is_raw() {
            return Err(CodecError::UnsupportedCodec(config.kind()));
        }
        let layout = config.layout()?;
        Ok(Self {
            config,
            layout,
            state: DecoderState {
                needs_keyframe: true,
                broken: false,
                last_sequence: None,
                decoded_frames: 0,
            },
        })
    }

    fn require_recovery(&mut self) {
        self.state.needs_keyframe = true;
        self.state.broken = true;
        self.state.last_sequence = None;
    }
}

impl Decoder for RawDecoder {
    fn config(&self) -> &CodecConfig {
        &self.config
    }

    fn state(&self) -> DecoderState {
        self.state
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
        self.config = config;
        self.layout = layout;
        self.state.needs_keyframe = true;
        self.state.broken = false;
        self.state.last_sequence = None;
        Ok(())
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<DecodedFrame, CodecError> {
        let meta = packet.meta();
        if meta.kind != self.config.kind()
            || meta.format != self.config.input_format()
            || meta.width != self.config.width()
            || meta.height != self.config.height()
        {
            self.require_recovery();
            return Err(CodecError::ConfigMismatch);
        }
        if self.state.needs_keyframe && !meta.keyframe {
            return Err(CodecError::KeyframeRequired);
        }
        if !self.state.needs_keyframe
            && !meta.keyframe
            && meta.depends_on != self.state.last_sequence
        {
            let expected = self.state.last_sequence;
            let actual = meta.depends_on;
            self.require_recovery();
            return Err(CodecError::ReferenceMismatch { expected, actual });
        }
        let expected = self.layout.required_len();
        let actual = packet.payload_len();
        if expected != actual {
            self.require_recovery();
            return Err(CodecError::MalformedPayload { expected, actual });
        }
        let frame = Frame::new(self.layout, packet.data().to_vec())
            .map_err(|_| CodecError::MalformedPayload { expected, actual })?;
        self.state.needs_keyframe = false;
        self.state.broken = false;
        self.state.last_sequence = Some(meta.sequence);
        self.state.decoded_frames = self.state.decoded_frames.saturating_add(1);
        Ok(DecodedFrame::new(
            frame,
            meta.sequence,
            meta.pts_ns,
            meta.keyframe,
        ))
    }
}
