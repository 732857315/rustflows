use rf_proto::{Capability, CapabilitySet};
use thiserror::Error;

use crate::path::PathError;
use crate::storage::StorageFault;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDomain {
    Clipboard,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Inbound,
    Outbound,
}

impl TransferDirection {
    pub const fn required_capability(self, domain: TransferDomain) -> Capability {
        match (domain, self) {
            (TransferDomain::Clipboard, TransferDirection::Inbound) => Capability::ClipboardOut,
            (TransferDomain::Clipboard, TransferDirection::Outbound) => Capability::ClipboardIn,
            (TransferDomain::File, TransferDirection::Inbound) => Capability::FileOut,
            (TransferDomain::File, TransferDirection::Outbound) => Capability::FileIn,
        }
    }
}

pub fn authorize(
    capabilities: CapabilitySet,
    domain: TransferDomain,
    direction: TransferDirection,
) -> Result<(), TransferError> {
    let required = direction.required_capability(domain);
    if capabilities.contains(required) {
        Ok(())
    } else {
        Err(TransferError::Unauthorized { required })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransferError {
    #[error("transfer requires capability {required:?}")]
    Unauthorized { required: Capability },
    #[error("invalid clipboard payload: {0}")]
    Clipboard(&'static str),
    #[error("unsafe destination path: {0}")]
    Path(#[from] PathError),
    #[error("file size {size} exceeds limit {limit}")]
    FileTooLarge { size: u64, limit: u64 },
    #[error("chunk size {chunk_size} exceeds limit {limit} or is zero")]
    InvalidChunkSize { chunk_size: u32, limit: u32 },
    #[error("file requires {chunks} chunks, limit {limit}")]
    TooManyChunks { chunks: u64, limit: u32 },
    #[error("chunk {index} does not match the transfer layout")]
    InvalidChunk { index: u32 },
    #[error("chunk {index} data length {actual} does not match expected {expected}")]
    ChunkLength {
        index: u32,
        expected: u32,
        actual: u32,
    },
    #[error("chunk {index} digest mismatch")]
    ChunkDigestMismatch { index: u32 },
    #[error("duplicate chunk {index} has conflicting content")]
    ChunkConflict { index: u32 },
    #[error("chunk {index} exceeds quota: {used} + {requested} > {quota}")]
    QuotaExceeded {
        index: u32,
        used: u64,
        requested: u64,
        quota: u64,
    },
    #[error("file digest mismatch")]
    FileDigestMismatch,
    #[error("transfer was cancelled")]
    Cancelled,
    #[error("transfer is already complete")]
    AlreadyComplete,
    #[error("transfer failed")]
    Failed,
    #[error("resume state does not match storage at chunk {index}")]
    ResumeMismatch { index: u32 },
    #[error("storage failure: {0}")]
    Storage(#[from] StorageFault),
}
