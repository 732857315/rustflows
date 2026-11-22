use crate::id::DisplayId;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    #[error("display id must be non-zero")]
    InvalidDisplayId,
    #[error("topology epoch must be non-zero")]
    InvalidTopologyEpoch,
    #[error("scale {permille} permille is outside 250..=8000")]
    InvalidScale { permille: u32 },
    #[error("refresh rate {milli_hz} millihertz is outside 1000..=1000000")]
    InvalidRefresh { milli_hz: u32 },
    #[error("rectangle must have non-zero width and height")]
    EmptyRect,
    #[error("rectangle {width}x{height} exceeds the supported extent")]
    RectTooLarge { width: u32, height: u32 },
    #[error("rectangle at ({x}, {y}) with size {width}x{height} exceeds i32 coordinates")]
    RectOutOfBounds {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    #[error("display {id} geometry is inconsistent with logical size, scale and rotation")]
    DisplayGeometryMismatch { id: DisplayId },
    #[error("display {id} dimensions exceed the display limit")]
    DisplayTooLarge { id: DisplayId },
    #[error("duplicate display {id}")]
    DuplicateDisplay { id: DisplayId },
    #[error("display {id} epoch {actual} does not match topology epoch {expected}")]
    DisplayEpochMismatch {
        id: DisplayId,
        expected: u64,
        actual: u64,
    },
    #[error("topology epoch {offered} is older than current epoch {current}")]
    StaleTopology { current: u64, offered: u64 },
    #[error("frame dimensions {width}x{height} are invalid")]
    InvalidFrameDimensions { width: u32, height: u32 },
    #[error("YUV 4:2:0 frame dimensions {width}x{height} must be even")]
    OddYuvDimensions { width: u32, height: u32 },
    #[error("stride {stride} is below the minimum {minimum}")]
    InvalidStride { stride: u32, minimum: u32 },
    #[error("stride {stride} exceeds the maximum {max}")]
    StrideTooLarge { stride: u32, max: u32 },
    #[error("frame buffer has {actual} bytes but {expected} are required")]
    InvalidFrameBuffer { expected: usize, actual: usize },
    #[error("frame size is not representable on this platform")]
    FrameTooLarge,
    #[error("requested plane is not present in this pixel format")]
    InvalidPlane,
    #[error("damage rectangle ({x}, {y}) {width}x{height} lies outside the frame")]
    DamageOutOfBounds {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    #[error("display {id} is not present in the topology")]
    UnknownDisplay { id: DisplayId },
    #[error("frame epoch {actual} does not match topology epoch {expected}")]
    FrameEpochMismatch { expected: u64, actual: u64 },
    #[error(
        "frame for display {id} is {actual_width}x{actual_height}, expected {expected_width}x{expected_height}"
    )]
    FrameSizeMismatch {
        id: DisplayId,
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },
    #[error("capture interval must be non-zero")]
    InvalidInterval,
}
