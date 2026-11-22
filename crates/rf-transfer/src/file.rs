use std::collections::BTreeSet;
use std::fmt;

use sha2::{Digest, Sha256};

use crate::error::TransferError;
use crate::path::DestinationPath;
use crate::storage::ChunkStorage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TransferId(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub fn of(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Self(hasher.finalize().into())
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        self.to_string()
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sha256Digest({self})")
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDescriptor {
    pub path: DestinationPath,
    pub size: u64,
    pub digest: Sha256Digest,
}

impl FileDescriptor {
    pub const fn new(path: DestinationPath, size: u64, digest: Sha256Digest) -> Self {
        Self { path, size, digest }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkDescriptor {
    pub index: u32,
    pub offset: u64,
    pub length: u32,
    pub digest: Sha256Digest,
}

impl ChunkDescriptor {
    pub const fn new(index: u32, offset: u64, length: u32, digest: Sha256Digest) -> Self {
        Self {
            index,
            offset,
            length,
            digest,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferState {
    Active,
    Complete,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferLimits {
    pub max_file_bytes: u64,
    pub max_chunk_bytes: u32,
    pub max_chunks: u32,
    pub max_out_of_order: u32,
    pub quota_bytes: u64,
}

impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 8 * 1024 * 1024 * 1024,
            max_chunk_bytes: 1024 * 1024,
            max_chunks: 1_000_000,
            max_out_of_order: 64,
            quota_bytes: 256 * 1024 * 1024,
        }
    }
}

impl TransferLimits {
    pub const fn new(
        max_file_bytes: u64,
        max_chunk_bytes: u32,
        max_chunks: u32,
        max_out_of_order: u32,
        quota_bytes: u64,
    ) -> Self {
        Self {
            max_file_bytes,
            max_chunk_bytes,
            max_chunks,
            max_out_of_order,
            quota_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkOutcome {
    Stored {
        index: u32,
        received: u32,
        remaining: u32,
    },
    Duplicate {
        index: u32,
    },
    Backpressure {
        index: u32,
        buffered: u32,
        window: u32,
    },
    Complete {
        received_bytes: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferResume {
    pub id: TransferId,
    pub descriptor: FileDescriptor,
    pub chunk_size: u32,
    pub received: Vec<u32>,
    pub state: TransferState,
}

#[derive(Debug)]
pub struct FileTransfer {
    id: TransferId,
    descriptor: FileDescriptor,
    chunk_size: u32,
    limits: TransferLimits,
    chunk_count: u32,
    received: BTreeSet<u32>,
    contiguous: u32,
    received_bytes: u64,
    state: TransferState,
}

impl FileTransfer {
    pub fn new(
        id: TransferId,
        descriptor: FileDescriptor,
        chunk_size: u32,
        limits: TransferLimits,
    ) -> Result<Self, TransferError> {
        if descriptor.size > limits.max_file_bytes {
            return Err(TransferError::FileTooLarge {
                size: descriptor.size,
                limit: limits.max_file_bytes,
            });
        }
        if chunk_size == 0 || chunk_size > limits.max_chunk_bytes {
            return Err(TransferError::InvalidChunkSize {
                chunk_size,
                limit: limits.max_chunk_bytes,
            });
        }
        let chunks = if descriptor.size == 0 {
            0
        } else {
            descriptor.size.div_ceil(u64::from(chunk_size))
        };
        if chunks > u64::from(limits.max_chunks) || chunks > u64::from(u32::MAX) {
            return Err(TransferError::TooManyChunks {
                chunks,
                limit: limits.max_chunks,
            });
        }
        let mut state = TransferState::Active;
        if chunks == 0 {
            if descriptor.digest != Sha256Digest::of(&[]) {
                return Err(TransferError::FileDigestMismatch);
            }
            state = TransferState::Complete;
        }
        Ok(Self {
            id,
            descriptor,
            chunk_size,
            limits,
            chunk_count: chunks as u32,
            received: BTreeSet::new(),
            contiguous: 0,
            received_bytes: 0,
            state,
        })
    }

    pub const fn id(&self) -> TransferId {
        self.id
    }

    pub fn descriptor(&self) -> &FileDescriptor {
        &self.descriptor
    }

    pub const fn chunk_size(&self) -> u32 {
        self.chunk_size
    }

    pub const fn limits(&self) -> TransferLimits {
        self.limits
    }

    pub const fn state(&self) -> TransferState {
        self.state
    }

    pub const fn chunk_count(&self) -> u32 {
        self.chunk_count
    }

    pub fn received_count(&self) -> u32 {
        self.received.len() as u32
    }

    pub const fn received_bytes(&self) -> u64 {
        self.received_bytes
    }

    pub const fn total_bytes(&self) -> u64 {
        self.descriptor.size
    }

    pub fn is_complete(&self) -> bool {
        self.state == TransferState::Complete
    }

    pub fn next_missing(&self) -> Option<u32> {
        (self.contiguous < self.chunk_count).then_some(self.contiguous)
    }

    pub fn missing_chunks(&self) -> Vec<u32> {
        (0..self.chunk_count)
            .filter(|index| !self.received.contains(index))
            .collect()
    }

    pub fn received_chunks(&self) -> Vec<u32> {
        self.received.iter().copied().collect()
    }

    pub fn resume_state(&self) -> TransferResume {
        TransferResume {
            id: self.id,
            descriptor: self.descriptor.clone(),
            chunk_size: self.chunk_size,
            received: self.received.iter().copied().collect(),
            state: self.state,
        }
    }

    pub fn restore<S: ChunkStorage>(
        resume: TransferResume,
        limits: TransferLimits,
        storage: &mut S,
    ) -> Result<Self, TransferError> {
        if resume.state == TransferState::Cancelled {
            return Err(TransferError::Cancelled);
        }
        if resume.state == TransferState::Failed {
            return Err(TransferError::Failed);
        }
        let mut transfer = Self::new(resume.id, resume.descriptor, resume.chunk_size, limits)?;
        for index in resume.received {
            if index >= transfer.chunk_count || !transfer.received.insert(index) {
                return Err(TransferError::ResumeMismatch { index });
            }
            let expected = transfer
                .expected_length(index)
                .ok_or(TransferError::InvalidChunk { index })?;
            let offset = u64::from(index) * u64::from(transfer.chunk_size);
            let stored = storage
                .descriptor(transfer.id, index)
                .ok_or(TransferError::ResumeMismatch { index })?;
            if stored.index != index || stored.offset != offset || stored.length != expected {
                return Err(TransferError::ResumeMismatch { index });
            }
            let data = storage
                .get_chunk(transfer.id, index)
                .ok_or(TransferError::ResumeMismatch { index })?;
            if data.len() != expected as usize {
                return Err(TransferError::ResumeMismatch { index });
            }
            if Sha256Digest::of(&data) != stored.digest {
                return Err(TransferError::ChunkDigestMismatch { index });
            }
            transfer.received_bytes = transfer.received_bytes.saturating_add(data.len() as u64);
        }
        while transfer.received.contains(&transfer.contiguous) {
            transfer.contiguous = transfer.contiguous.saturating_add(1);
        }
        if transfer.received.len() == transfer.chunk_count as usize {
            let digest = transfer.compute_file_digest(storage)?;
            if digest != transfer.descriptor.digest {
                transfer.state = TransferState::Failed;
                storage
                    .remove_transfer(transfer.id)
                    .map_err(TransferError::Storage)?;
                return Err(TransferError::FileDigestMismatch);
            }
            transfer.state = TransferState::Complete;
        } else if resume.state == TransferState::Complete {
            return Err(TransferError::ResumeMismatch {
                index: transfer.contiguous,
            });
        }
        Ok(transfer)
    }

    pub fn accept_chunk<S: ChunkStorage>(
        &mut self,
        storage: &mut S,
        chunk: ChunkDescriptor,
        data: &[u8],
    ) -> Result<ChunkOutcome, TransferError> {
        match self.state {
            TransferState::Active => {}
            TransferState::Complete => return Err(TransferError::AlreadyComplete),
            TransferState::Cancelled => return Err(TransferError::Cancelled),
            TransferState::Failed => return Err(TransferError::Failed),
        }
        let expected = self
            .expected_length(chunk.index)
            .ok_or(TransferError::InvalidChunk { index: chunk.index })?;
        let expected_offset = u64::from(chunk.index) * u64::from(self.chunk_size);
        if chunk.offset != expected_offset || chunk.length != expected {
            return Err(TransferError::InvalidChunk { index: chunk.index });
        }
        if data.len() != expected as usize {
            return Err(TransferError::ChunkLength {
                index: chunk.index,
                expected,
                actual: data.len() as u32,
            });
        }
        if Sha256Digest::of(data) != chunk.digest {
            return Err(TransferError::ChunkDigestMismatch { index: chunk.index });
        }
        if self.received.contains(&chunk.index) {
            let stored = storage
                .descriptor(self.id, chunk.index)
                .ok_or(TransferError::ResumeMismatch { index: chunk.index })?;
            if stored != chunk {
                return Err(TransferError::ChunkConflict { index: chunk.index });
            }
            return Ok(ChunkOutcome::Duplicate { index: chunk.index });
        }
        let buffered = self.received.len() as u32 - self.contiguous;
        if chunk.index > self.contiguous && buffered >= self.limits.max_out_of_order {
            return Ok(ChunkOutcome::Backpressure {
                index: chunk.index,
                buffered,
                window: self.limits.max_out_of_order,
            });
        }
        let requested = data.len() as u64;
        if self.received_bytes.saturating_add(requested) > self.limits.quota_bytes {
            return Err(TransferError::QuotaExceeded {
                index: chunk.index,
                used: self.received_bytes,
                requested,
                quota: self.limits.quota_bytes,
            });
        }
        storage
            .put_chunk(self.id, chunk, data)
            .map_err(TransferError::Storage)?;
        self.received.insert(chunk.index);
        self.received_bytes = self.received_bytes.saturating_add(requested);
        while self.received.contains(&self.contiguous) {
            self.contiguous = self.contiguous.saturating_add(1);
        }
        if self.received.len() == self.chunk_count as usize {
            let digest = self.compute_file_digest(storage)?;
            if digest != self.descriptor.digest {
                self.state = TransferState::Failed;
                self.received.clear();
                self.received_bytes = 0;
                self.contiguous = 0;
                storage
                    .remove_transfer(self.id)
                    .map_err(TransferError::Storage)?;
                return Err(TransferError::FileDigestMismatch);
            }
            self.state = TransferState::Complete;
            return Ok(ChunkOutcome::Complete {
                received_bytes: self.received_bytes,
            });
        }
        Ok(ChunkOutcome::Stored {
            index: chunk.index,
            received: self.received.len() as u32,
            remaining: self.chunk_count - self.received.len() as u32,
        })
    }

    pub fn cancel<S: ChunkStorage>(&mut self, storage: &mut S) -> Result<u64, TransferError> {
        match self.state {
            TransferState::Cancelled => return Ok(0),
            TransferState::Complete => return Err(TransferError::AlreadyComplete),
            TransferState::Failed => return Err(TransferError::Failed),
            TransferState::Active => {}
        }
        let freed = storage
            .remove_transfer(self.id)
            .map_err(TransferError::Storage)?;
        self.state = TransferState::Cancelled;
        self.received.clear();
        self.received_bytes = 0;
        self.contiguous = 0;
        Ok(freed)
    }

    fn expected_length(&self, index: u32) -> Option<u32> {
        if index >= self.chunk_count {
            return None;
        }
        let offset = u64::from(index) * u64::from(self.chunk_size);
        let remaining = self.descriptor.size - offset;
        Some(remaining.min(u64::from(self.chunk_size)) as u32)
    }

    fn compute_file_digest<S: ChunkStorage>(
        &self,
        storage: &S,
    ) -> Result<Sha256Digest, TransferError> {
        let mut hasher = Sha256::new();
        for index in 0..self.chunk_count {
            let expected = self
                .expected_length(index)
                .ok_or(TransferError::InvalidChunk { index })?;
            let data = storage
                .get_chunk(self.id, index)
                .ok_or(TransferError::ResumeMismatch { index })?;
            if data.len() != expected as usize {
                return Err(TransferError::ChunkLength {
                    index,
                    expected,
                    actual: data.len() as u32,
                });
            }
            hasher.update(&data);
        }
        Ok(Sha256Digest::from_bytes(hasher.finalize().into()))
    }
}
