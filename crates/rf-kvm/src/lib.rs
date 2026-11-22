mod engine;
mod topology;

pub use engine::{ActiveTarget, CrossingPolicy, KvmEngine, KvmOutput, LocalAction};
pub use rf_input::DisplayId;
pub use rf_proto::DeviceId;
pub use topology::{
    Crossing, DesktopTopology, DisplayInfo, DisplayScale, Edge, EdgeOutcome, Epoch, GeometryError,
    LogicalPoint, LogicalRect, NormalizedPoint, Rotation, TopologyEpochs, TopologyError,
};
