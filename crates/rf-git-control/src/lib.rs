//! GitHub/Gitee/本地 Git 控制面适配
//!
//! 职责与边界见 README §8.2–§8.4。

mod sensitive;
mod text;

pub mod command;
pub mod invitation;
pub mod repository;
pub mod route;
pub mod snapshot;
pub mod sync;
pub mod transport;

pub use command::{
    CommandError, CommitMessage, GitInvocation, InvalidCommitMessage, InvalidRemoteName,
    RemoteName, SafeRemoteUrl, SafeRemoteUrlError,
};
pub use invitation::{
    InvalidInvitation, InvalidInvitationId, Invitation, InvitationError, InvitationId,
    InvitationLedger,
};
pub use repository::{
    BranchName, GitProvider, GitRevision, HostName, InvalidGitRevision, RefComponent,
    RefErrorReason, RepositoryName, RepositoryRef, RepositoryRefError,
};
pub use route::{
    InvalidRouteId, PrivacyMode, RegionId, RouteId, RouteIdErrorReason, RouteRecord, RouteTransport,
};
pub use snapshot::{ControlSnapshot, DeviceSnapshot, SnapshotError};
pub use sync::{SnapshotSync, SyncError, SyncResult, SyncState};
pub use transport::{GitTransport, InMemoryGitTransport, RemoteSnapshot, TransportError};
