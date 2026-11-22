use crate::kind::CodecKind;
use crate::registry::{Backend, ImplementationId};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("codec dimensions {width}x{height} are invalid")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("YUV 4:2:0 codec dimensions {width}x{height} must be even")]
    OddYuvDimensions { width: u32, height: u32 },
    #[error("frame rate {0} is outside 1..=240")]
    InvalidFps(u16),
    #[error("bitrate {0} is outside 1..=1000000000")]
    InvalidBitrate(u32),
    #[error("GOP length {0} is outside 1..=3600")]
    InvalidGop(u32),
    #[error("{0} codec is not implemented by this crate")]
    UnsupportedCodec(CodecKind),
    #[error("frame format or dimensions do not match the codec configuration")]
    FrameMismatch,
    #[error("decoder requires a keyframe")]
    KeyframeRequired,
    #[error("reference chain mismatch: expected {expected:?}, got {actual:?}")]
    ReferenceMismatch {
        expected: Option<u64>,
        actual: Option<u64>,
    },
    #[error("encoded packet configuration does not match the decoder configuration")]
    ConfigMismatch,
    #[error("encoded payload has {actual} bytes but {expected} are required")]
    MalformedPayload { expected: usize, actual: usize },
    #[error("encoder sequence counter is exhausted")]
    SequenceExhausted,
    #[error("encoder configuration generation counter is exhausted")]
    GenerationExhausted,
    #[error("implementation id must be non-zero")]
    InvalidImplementationId,
    #[error("implementation {id} is already registered")]
    DuplicateImplementation { id: ImplementationId },
    #[error("{kind} {backend} implementation is unavailable")]
    ImplementationUnavailable { kind: CodecKind, backend: Backend },
    #[error("implementation dimensions {width}x{height} are invalid")]
    InvalidImplementationDimensions { width: u32, height: u32 },
}
