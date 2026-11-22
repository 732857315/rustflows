use std::collections::BTreeMap;
use std::fmt;

use thiserror::Error;

use crate::file::{ChunkDescriptor, TransferId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StorageFault {
    #[error("storage quota exceeded")]
    QuotaExceeded,
    #[error("chunk already exists")]
    AlreadyExists,
    #[error("chunk data length does not match descriptor")]
    LengthMismatch,
    #[error("storage backend failure: {0}")]
    Backend(&'static str),
}

pub trait ChunkStorage {
    fn put_chunk(
        &mut self,
        transfer: TransferId,
        descriptor: ChunkDescriptor,
        data: &[u8],
    ) -> Result<(), StorageFault>;

    fn get_chunk(&self, transfer: TransferId, index: u32) -> Option<Vec<u8>>;

    fn descriptor(&self, transfer: TransferId, index: u32) -> Option<ChunkDescriptor>;

    fn contains_chunk(&self, transfer: TransferId, index: u32) -> bool {
        self.descriptor(transfer, index).is_some()
    }

    fn remove_transfer(&mut self, transfer: TransferId) -> Result<u64, StorageFault>;

    fn used_bytes(&self) -> u64;

    fn capacity(&self) -> Option<u64>;
}

#[derive(Clone)]
struct StoredChunk {
    descriptor: ChunkDescriptor,
    data: Vec<u8>,
}

#[derive(Clone, Default)]
pub struct MemoryChunkStore {
    quota: Option<u64>,
    used: u64,
    transfers: BTreeMap<TransferId, BTreeMap<u32, StoredChunk>>,
}

impl MemoryChunkStore {
    pub fn new(quota: Option<u64>) -> Self {
        Self {
            quota,
            used: 0,
            transfers: BTreeMap::new(),
        }
    }

    pub fn quota(&self) -> Option<u64> {
        self.quota
    }

    pub fn transfer_count(&self) -> usize {
        self.transfers.len()
    }

    pub fn chunk_count(&self, transfer: TransferId) -> usize {
        self.transfers.get(&transfer).map_or(0, BTreeMap::len)
    }

    pub fn descriptors(&self, transfer: TransferId) -> Vec<ChunkDescriptor> {
        self.transfers
            .get(&transfer)
            .map(|chunks| chunks.values().map(|chunk| chunk.descriptor).collect())
            .unwrap_or_default()
    }
}

impl fmt::Debug for MemoryChunkStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let chunks: usize = self.transfers.values().map(BTreeMap::len).sum();
        formatter
            .debug_struct("MemoryChunkStore")
            .field("quota", &self.quota)
            .field("used", &self.used)
            .field("transfers", &self.transfers.len())
            .field("chunks", &chunks)
            .finish()
    }
}

impl ChunkStorage for MemoryChunkStore {
    fn put_chunk(
        &mut self,
        transfer: TransferId,
        descriptor: ChunkDescriptor,
        data: &[u8],
    ) -> Result<(), StorageFault> {
        if data.len() != descriptor.length as usize {
            return Err(StorageFault::LengthMismatch);
        }
        if let Some(existing) = self
            .transfers
            .get(&transfer)
            .and_then(|chunks| chunks.get(&descriptor.index))
        {
            if existing.descriptor == descriptor && existing.data == data {
                return Ok(());
            }
            return Err(StorageFault::AlreadyExists);
        }
        let requested = data.len() as u64;
        if let Some(quota) = self.quota
            && self.used.saturating_add(requested) > quota
        {
            return Err(StorageFault::QuotaExceeded);
        }
        self.transfers.entry(transfer).or_default().insert(
            descriptor.index,
            StoredChunk {
                descriptor,
                data: data.to_vec(),
            },
        );
        self.used = self.used.saturating_add(requested);
        Ok(())
    }

    fn get_chunk(&self, transfer: TransferId, index: u32) -> Option<Vec<u8>> {
        self.transfers
            .get(&transfer)
            .and_then(|chunks| chunks.get(&index))
            .map(|chunk| chunk.data.clone())
    }

    fn descriptor(&self, transfer: TransferId, index: u32) -> Option<ChunkDescriptor> {
        self.transfers
            .get(&transfer)
            .and_then(|chunks| chunks.get(&index))
            .map(|chunk| chunk.descriptor)
    }

    fn remove_transfer(&mut self, transfer: TransferId) -> Result<u64, StorageFault> {
        let freed = self
            .transfers
            .remove(&transfer)
            .map(|chunks| {
                chunks
                    .values()
                    .map(|chunk| chunk.data.len() as u64)
                    .sum::<u64>()
            })
            .unwrap_or(0);
        self.used = self.used.saturating_sub(freed);
        Ok(freed)
    }

    fn used_bytes(&self) -> u64 {
        self.used
    }

    fn capacity(&self) -> Option<u64> {
        self.quota
    }
}
