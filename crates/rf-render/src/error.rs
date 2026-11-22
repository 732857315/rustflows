use rf_capture::PixelFormat;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RenderError {
    #[error("render dimensions {width}x{height} are invalid")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("YUV dimensions {width}x{height} must be even")]
    OddDimensions { width: u32, height: u32 },
    #[error("pixel format {0} is not supported by this path")]
    UnsupportedFormat(PixelFormat),
    #[error("stride {stride} is below the minimum {minimum}")]
    InvalidStride { stride: usize, minimum: usize },
    #[error("buffer has {actual} bytes but {required} are required")]
    BufferTooSmall { required: usize, actual: usize },
    #[error("grid columns must be non-zero")]
    InvalidColumns(u16),
    #[error("grid gap or padding is invalid")]
    InvalidGridSpacing,
    #[error("viewport is too small for the requested grid")]
    InsufficientGridSpace,
    #[error("source region does not fit inside the source image")]
    InvalidSourceRegion,
}
