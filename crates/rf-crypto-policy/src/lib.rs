//! INTL、CN、混合密码 profile 与抗降级策略
//!
//! 职责与边界见 README §11.3。

pub mod migration;
pub mod negotiation;
pub mod policy;
pub mod profile;
pub mod transcript;

pub use migration::{MigrationError, MigrationPlan, MigrationRequest, check_migration};
pub use negotiation::{
    ConfirmedSession, EndpointPolicy, NegotiatedSession, NegotiationError, NegotiationOptions,
    NegotiationRequest, negotiate,
};
pub use policy::{CryptoPolicy, PolicyError, PolicyMode, ProfileRule};
pub use profile::{
    Profile, ProfileError, ProfileId, ProfileKind, ProfileRegistry, ProfileVersion, Transport,
    TransportSet,
};
pub use transcript::{
    Nonce, TranscriptAuthenticator, TranscriptBinding, TranscriptError, TranscriptParty,
};
