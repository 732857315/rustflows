use crate::subscription::ViewId;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MediaError {
    #[error("queue capacity must be non-zero")]
    QueueCapacityZero,
    #[error("view id must be non-zero")]
    InvalidViewId,
    #[error("subscription dimensions {width}x{height} are invalid")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("frame rate {0} is outside 1..=240")]
    InvalidFps(u16),
    #[error("bitrate bounds are invalid: min {min}, initial {initial}, max {max}")]
    InvalidBitrateBounds { min: u32, initial: u32, max: u32 },
    #[error("bitrate increase step must be non-zero")]
    InvalidBitrateIncrease,
    #[error("bitrate decrease percent {0} is outside 1..=100")]
    InvalidDecreasePercent(u8),
    #[error("loss thresholds are invalid: low {low} ppm, high {high} ppm")]
    InvalidLossThresholds { low: u32, high: u32 },
    #[error("RTT target must be non-zero")]
    InvalidTargetRtt,
    #[error("good sample count must be non-zero")]
    InvalidGoodSamples,
    #[error("bad sample count must be non-zero")]
    InvalidBadSamples,
    #[error("congestion loss {0} ppm exceeds 1000000")]
    InvalidSampleLoss(u32),
    #[error("congestion RTT {0} ms is too large")]
    InvalidSampleRtt(u32),
    #[error("tile weight must be non-zero")]
    InvalidTileWeight,
    #[error("tile bitrate limits are invalid: minimum {minimum}, maximum {maximum}")]
    InvalidTileLimits { minimum: u32, maximum: u32 },
    #[error("duplicate tile for view {view}")]
    DuplicateTile { view: ViewId },
    #[error("decoder capacity is exhausted for view {view}")]
    CapacityExhausted { view: ViewId },
    #[error("snapshot frame rate {0} is outside 1..=30")]
    InvalidSnapshotFps(u16),
}
