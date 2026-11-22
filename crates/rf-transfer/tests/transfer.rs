#![allow(clippy::unwrap_used)]

use rf_proto::{Capability, CapabilitySet};
use rf_transfer::{
    ChunkDescriptor, ChunkOutcome, ChunkStorage, ClipboardFormat, ClipboardItem, ClipboardLimits,
    ClipboardPayload, FileDescriptor, FileTransfer, MemoryChunkStore, PathError, Sensitivity,
    Sha256Digest, StorageFault, SymlinkPolicy, TransferDirection, TransferDomain, TransferError,
    TransferId, TransferLimits, TransferState, authorize, validate_destination,
    validate_relative_path,
};

fn limits() -> TransferLimits {
    TransferLimits::new(4096, 64, 1024, 8, 8192)
}

fn build(
    data: &[u8],
    chunk_size: u32,
    limits: TransferLimits,
) -> (FileTransfer, Vec<ChunkDescriptor>, Vec<Vec<u8>>) {
    let path = validate_destination("staging/file.bin").unwrap();
    let descriptor = FileDescriptor::new(path, data.len() as u64, Sha256Digest::of(data));
    let transfer = FileTransfer::new(TransferId(1), descriptor, chunk_size, limits).unwrap();
    let descriptors: Vec<ChunkDescriptor> = data
        .chunks(chunk_size as usize)
        .enumerate()
        .map(|(index, chunk)| {
            ChunkDescriptor::new(
                index as u32,
                index as u64 * u64::from(chunk_size),
                chunk.len() as u32,
                Sha256Digest::of(chunk),
            )
        })
        .collect();
    let pieces = data
        .chunks(chunk_size as usize)
        .map(<[u8]>::to_vec)
        .collect();
    (transfer, descriptors, pieces)
}

#[test]
fn lexical_path_validation_rejects_traversal_and_prefixes() {
    assert_eq!(validate_relative_path(""), Err(PathError::Empty));
    assert_eq!(
        validate_relative_path("/etc/passwd"),
        Err(PathError::Absolute)
    );
    assert_eq!(
        validate_relative_path(r"C:\temp\secret"),
        Err(PathError::WindowsPrefix)
    );
    assert_eq!(
        validate_relative_path(r"C:secret"),
        Err(PathError::WindowsPrefix)
    );
    assert_eq!(
        validate_relative_path(r"\\server\share"),
        Err(PathError::WindowsPrefix)
    );
    assert_eq!(
        validate_relative_path("../secret"),
        Err(PathError::ParentTraversal)
    );
    assert_eq!(
        validate_relative_path(r"a\..\..\secret"),
        Err(PathError::ParentTraversal)
    );
    assert_eq!(
        validate_relative_path("a//b"),
        Err(PathError::EmptyComponent)
    );
    assert_eq!(
        validate_relative_path("a/./b"),
        Err(PathError::CurrentDirectory)
    );
    assert_eq!(validate_relative_path("CON"), Err(PathError::ReservedName));
    assert_eq!(
        validate_relative_path("dir/aux.txt"),
        Err(PathError::ReservedName)
    );
    assert_eq!(
        validate_relative_path("dir/report."),
        Err(PathError::WindowsTrailing)
    );
    assert_eq!(
        validate_relative_path("dir/re port "),
        Err(PathError::WindowsTrailing)
    );
    assert_eq!(
        validate_relative_path("dir/file\u{1}name"),
        Err(PathError::ControlCharacter)
    );
    assert_eq!(
        validate_relative_path("dir/file:stream"),
        Err(PathError::WindowsPrefix)
    );
    let accepted = validate_relative_path("文档/sub dir/report.txt").unwrap();
    assert_eq!(accepted.as_str(), "文档/sub dir/report.txt");
    assert_eq!(
        accepted.components().collect::<Vec<_>>(),
        vec!["文档", "sub dir", "report.txt"]
    );
    let backslash = validate_relative_path(r"dir\file.txt").unwrap();
    assert_eq!(backslash.as_str(), "dir/file.txt");
}

#[test]
fn destination_carries_symlink_enforcement_policy() {
    let destination = validate_destination("staging/file.bin").unwrap();
    assert_eq!(
        destination.symlink_policy(),
        SymlinkPolicy::StorageMustRejectLinks
    );
    assert_eq!(destination.as_str(), "staging/file.bin");
}

#[test]
fn authorization_maps_direction_and_domain_to_capabilities() {
    assert_eq!(
        authorize(
            CapabilitySet::EMPTY,
            TransferDomain::Clipboard,
            TransferDirection::Outbound
        ),
        Err(TransferError::Unauthorized {
            required: Capability::ClipboardIn
        })
    );
    assert_eq!(
        TransferDirection::Inbound.required_capability(TransferDomain::Clipboard),
        Capability::ClipboardOut
    );
    assert_eq!(
        TransferDirection::Outbound.required_capability(TransferDomain::File),
        Capability::FileIn
    );
    assert_eq!(
        TransferDirection::Inbound.required_capability(TransferDomain::File),
        Capability::FileOut
    );
    let clipboard_in = CapabilitySet::EMPTY.with(Capability::ClipboardIn);
    assert!(
        authorize(
            clipboard_in,
            TransferDomain::Clipboard,
            TransferDirection::Outbound
        )
        .is_ok()
    );
    assert_eq!(
        authorize(
            clipboard_in,
            TransferDomain::Clipboard,
            TransferDirection::Inbound
        ),
        Err(TransferError::Unauthorized {
            required: Capability::ClipboardOut
        })
    );
}

#[test]
fn clipboard_items_validate_size_type_and_text() {
    let limits = ClipboardLimits::default();
    let text = ClipboardItem::text("hello");
    let png = ClipboardItem::new(ClipboardFormat::Png, vec![1, 2, 3], Sensitivity::Ordinary);
    let payload = ClipboardPayload::new(vec![text, png], &limits).unwrap();
    assert_eq!(payload.items().len(), 2);
    assert_eq!(payload.total_bytes(), 8);
    assert!(!payload.is_sensitive());
    let metadata = payload.metadata();
    assert_eq!(metadata[0].format, ClipboardFormat::Text);
    assert_eq!(metadata[0].byte_len, 5);
    assert_eq!(metadata[0].digest, Sha256Digest::of(b"hello"));
    assert_eq!(metadata[1].format, ClipboardFormat::Png);
    assert_eq!(payload.digest(), payload.digest());

    assert!(matches!(
        ClipboardPayload::new(Vec::new(), &limits),
        Err(TransferError::Clipboard(_))
    ));
    assert!(matches!(
        ClipboardPayload::new(
            vec![ClipboardItem::text("a"), ClipboardItem::text("b")],
            &ClipboardLimits::new(1, 100, 100, ClipboardFormat::ALL)
        ),
        Err(TransferError::Clipboard(_))
    ));
    assert!(matches!(
        ClipboardPayload::new(
            vec![ClipboardItem::text("abcd")],
            &ClipboardLimits::new(4, 3, 100, ClipboardFormat::ALL)
        ),
        Err(TransferError::Clipboard(_))
    ));
    assert!(matches!(
        ClipboardPayload::new(
            vec![ClipboardItem::text("abc"), ClipboardItem::text("def")],
            &ClipboardLimits::new(4, 10, 5, ClipboardFormat::ALL)
        ),
        Err(TransferError::Clipboard(_))
    ));
    assert!(matches!(
        ClipboardPayload::new(
            vec![ClipboardItem::new(
                ClipboardFormat::Png,
                vec![1],
                Sensitivity::Ordinary
            )],
            &ClipboardLimits::new(4, 10, 10, [ClipboardFormat::Text])
        ),
        Err(TransferError::Clipboard(_))
    ));
    assert!(matches!(
        ClipboardPayload::new(
            vec![ClipboardItem::new(
                ClipboardFormat::Text,
                vec![0xff],
                Sensitivity::Ordinary
            )],
            &limits
        ),
        Err(TransferError::Clipboard(_))
    ));
}

#[test]
fn sensitive_clipboard_metadata_never_renders_contents() {
    let item = ClipboardItem::sensitive_text("hunter2");
    assert_eq!(item.sensitivity(), Sensitivity::Sensitive);
    assert_eq!(item.len(), 7);
    assert_eq!(item.bytes(), b"hunter2");
    let item_debug = format!("{item:?}");
    assert!(!item_debug.contains("hunter2"));
    assert!(item_debug.contains("Sensitive"));
    let payload = ClipboardPayload::new(vec![item], &ClipboardLimits::default()).unwrap();
    assert!(payload.is_sensitive());
    assert_eq!(payload.metadata()[0].sensitivity, Sensitivity::Sensitive);
    let payload_debug = format!("{payload:?}");
    assert!(!payload_debug.contains("hunter2"));
    assert!(payload_debug.contains("sensitive: true"));
    let capabilities = CapabilitySet::EMPTY.with(Capability::ClipboardIn);
    assert!(
        payload
            .authorize(capabilities, TransferDirection::Outbound)
            .is_ok()
    );
    assert!(matches!(
        payload.authorize(CapabilitySet::EMPTY, TransferDirection::Outbound),
        Err(TransferError::Unauthorized { .. })
    ));
}

#[test]
fn out_of_order_and_duplicate_chunks_complete_the_file() {
    let data = b"abcdefghijklmnopqrstuvwxyz";
    let (mut transfer, descriptors, pieces) = build(data, 8, limits());
    let mut storage = MemoryChunkStore::new(None);
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[1], &pieces[1]),
        Ok(ChunkOutcome::Stored {
            index: 1,
            received: 1,
            remaining: 3
        })
    );
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[0], &pieces[0]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[2], &pieces[2]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[1], &pieces[1]),
        Ok(ChunkOutcome::Duplicate { index: 1 })
    );
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[3], &pieces[3]),
        Ok(ChunkOutcome::Complete { received_bytes: 26 })
    );
    assert_eq!(transfer.state(), TransferState::Complete);
    assert_eq!(transfer.received_chunks(), vec![0, 1, 2, 3]);
    assert!(transfer.missing_chunks().is_empty());
    assert_eq!(storage.used_bytes(), 26);
    let mut rebuilt = Vec::new();
    for index in 0..4 {
        rebuilt.extend(storage.get_chunk(TransferId(1), index).unwrap());
    }
    assert_eq!(rebuilt, data);
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[0], &pieces[0]),
        Err(TransferError::AlreadyComplete)
    );
}

#[test]
fn chunk_corruption_and_conflicting_duplicates_are_rejected() {
    let data = b"0123456789abcdef";
    let (mut transfer, descriptors, pieces) = build(data, 8, limits());
    let mut storage = MemoryChunkStore::new(None);
    let mut corrupted = pieces[1].clone();
    corrupted[0] ^= 0xff;
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[1], &corrupted),
        Err(TransferError::ChunkDigestMismatch { index: 1 })
    );
    assert_eq!(storage.used_bytes(), 0);
    transfer
        .accept_chunk(&mut storage, descriptors[0], &pieces[0])
        .unwrap();
    let mut altered = pieces[0].clone();
    altered[1] ^= 0xff;
    let conflicting = ChunkDescriptor::new(0, 0, 8, Sha256Digest::of(&altered));
    assert_eq!(
        transfer.accept_chunk(&mut storage, conflicting, &altered),
        Err(TransferError::ChunkConflict { index: 0 })
    );
    assert_eq!(storage.get_chunk(TransferId(1), 0).unwrap(), pieces[0]);
}

#[test]
fn whole_file_digest_mismatch_fails_and_cleans_storage() {
    let data = b"payload bytes";
    let path = validate_destination("staging/file.bin").unwrap();
    let descriptor = FileDescriptor::new(path, data.len() as u64, Sha256Digest::of(b"different"));
    let mut transfer = FileTransfer::new(TransferId(7), descriptor, 4, limits()).unwrap();
    let mut storage = MemoryChunkStore::new(None);
    let descriptors: Vec<ChunkDescriptor> = data
        .chunks(4)
        .enumerate()
        .map(|(index, chunk)| {
            ChunkDescriptor::new(
                index as u32,
                index as u64 * 4,
                chunk.len() as u32,
                Sha256Digest::of(chunk),
            )
        })
        .collect();
    for (index, chunk) in data.chunks(4).enumerate() {
        let result = transfer.accept_chunk(&mut storage, descriptors[index], chunk);
        if index + 1 == descriptors.len() {
            assert_eq!(result, Err(TransferError::FileDigestMismatch));
        } else {
            assert!(matches!(result, Ok(ChunkOutcome::Stored { .. })));
        }
    }
    assert_eq!(transfer.state(), TransferState::Failed);
    assert_eq!(storage.used_bytes(), 0);
    assert_eq!(storage.chunk_count(TransferId(7)), 0);
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[0], data.chunks(4).next().unwrap()),
        Err(TransferError::Failed)
    );
}

#[test]
fn chunk_layout_bounds_and_lengths_are_enforced() {
    let data = b"0123456789abcdef";
    let (mut transfer, descriptors, pieces) = build(data, 8, limits());
    let mut storage = MemoryChunkStore::new(None);
    let wrong_offset = ChunkDescriptor::new(
        descriptors[0].index,
        1,
        descriptors[0].length,
        descriptors[0].digest,
    );
    assert_eq!(
        transfer.accept_chunk(&mut storage, wrong_offset, &pieces[0]),
        Err(TransferError::InvalidChunk { index: 0 })
    );
    let wrong_length = ChunkDescriptor::new(descriptors[0].index, 0, 7, descriptors[0].digest);
    assert_eq!(
        transfer.accept_chunk(&mut storage, wrong_length, &pieces[0][..7]),
        Err(TransferError::InvalidChunk { index: 0 })
    );
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[0], &pieces[0][..7]),
        Err(TransferError::ChunkLength {
            index: 0,
            expected: 8,
            actual: 7
        })
    );
    let missing = ChunkDescriptor::new(2, 16, 8, Sha256Digest::of(&pieces[0]));
    assert_eq!(
        transfer.accept_chunk(&mut storage, missing, &pieces[0]),
        Err(TransferError::InvalidChunk { index: 2 })
    );
    assert!(matches!(
        FileTransfer::new(
            TransferId(2),
            FileDescriptor::new(
                validate_destination("f").unwrap(),
                100,
                Sha256Digest::of(data)
            ),
            0,
            limits()
        ),
        Err(TransferError::InvalidChunkSize {
            chunk_size: 0,
            limit: 64
        })
    ));
}

#[test]
fn per_transfer_quota_rejects_excess_bytes() {
    let data = b"0123456789abcdef01234567";
    let limits = TransferLimits::new(1024, 8, 100, 8, 8);
    let (mut transfer, descriptors, pieces) = build(data, 8, limits);
    let mut storage = MemoryChunkStore::new(None);
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[0], &pieces[0]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[1], &pieces[1]),
        Err(TransferError::QuotaExceeded {
            index: 1,
            used: 8,
            requested: 8,
            quota: 8
        })
    );
    assert_eq!(storage.used_bytes(), 8);
    assert_eq!(transfer.received_bytes(), 8);
}

#[test]
fn reorder_window_applies_backpressure_without_storing() {
    let data = b"abcde";
    let limits = TransferLimits::new(1024, 1, 100, 1, 1024);
    let (mut transfer, descriptors, pieces) = build(data, 1, limits);
    let mut storage = MemoryChunkStore::new(None);
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[2], &pieces[2]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[3], &pieces[3]),
        Ok(ChunkOutcome::Backpressure {
            index: 3,
            buffered: 1,
            window: 1
        })
    );
    assert_eq!(storage.chunk_count(TransferId(1)), 1);
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[0], &pieces[0]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[1], &pieces[1]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert!(matches!(
        transfer.accept_chunk(&mut storage, descriptors[3], &pieces[3]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[4], &pieces[4]),
        Ok(ChunkOutcome::Complete { received_bytes: 5 })
    );
}

#[test]
fn cancellation_frees_storage_and_is_terminal() {
    let data = b"0123456789abcdef";
    let (mut transfer, descriptors, pieces) = build(data, 8, limits());
    let mut storage = MemoryChunkStore::new(None);
    transfer
        .accept_chunk(&mut storage, descriptors[0], &pieces[0])
        .unwrap();
    assert_eq!(transfer.cancel(&mut storage), Ok(8));
    assert_eq!(transfer.state(), TransferState::Cancelled);
    assert_eq!(storage.used_bytes(), 0);
    assert_eq!(storage.transfer_count(), 0);
    assert_eq!(transfer.cancel(&mut storage), Ok(0));
    assert_eq!(
        transfer.accept_chunk(&mut storage, descriptors[1], &pieces[1]),
        Err(TransferError::Cancelled)
    );
}

#[test]
fn resume_snapshot_reconstructs_and_completes() {
    let data = b"0123456789abc";
    let (mut transfer, descriptors, pieces) = build(data, 4, limits());
    let mut storage = MemoryChunkStore::new(None);
    transfer
        .accept_chunk(&mut storage, descriptors[0], &pieces[0])
        .unwrap();
    transfer
        .accept_chunk(&mut storage, descriptors[2], &pieces[2])
        .unwrap();
    let snapshot = transfer.resume_state();
    assert_eq!(snapshot.received, vec![0, 2]);
    drop(transfer);
    let mut restored = FileTransfer::restore(snapshot, limits(), &mut storage).unwrap();
    assert_eq!(restored.state(), TransferState::Active);
    assert_eq!(restored.received_count(), 2);
    assert_eq!(restored.next_missing(), Some(1));
    assert_eq!(restored.missing_chunks(), vec![1, 3]);
    assert!(matches!(
        restored.accept_chunk(&mut storage, descriptors[1], &pieces[1]),
        Ok(ChunkOutcome::Stored { .. })
    ));
    assert_eq!(
        restored.accept_chunk(&mut storage, descriptors[3], &pieces[3]),
        Ok(ChunkOutcome::Complete { received_bytes: 13 })
    );
    assert!(restored.is_complete());
}

#[test]
fn resume_rejects_corrupted_storage() {
    let data = b"01234567";
    let (transfer, descriptors, pieces) = build(data, 4, limits());
    let mut snapshot = transfer.resume_state();
    snapshot.received = vec![0];
    let mut storage = MemoryChunkStore::new(None);
    let mut corrupted = pieces[0].clone();
    corrupted[0] ^= 0xff;
    storage
        .put_chunk(TransferId(1), descriptors[0], &corrupted)
        .unwrap();
    assert!(matches!(
        FileTransfer::restore(snapshot, limits(), &mut storage),
        Err(TransferError::ChunkDigestMismatch { index: 0 })
    ));
}

#[test]
fn empty_file_is_complete_and_digest_is_checked() {
    let path = validate_destination("staging/empty.bin").unwrap();
    let transfer = FileTransfer::new(
        TransferId(9),
        FileDescriptor::new(path.clone(), 0, Sha256Digest::of(&[])),
        8,
        limits(),
    )
    .unwrap();
    assert_eq!(transfer.state(), TransferState::Complete);
    assert_eq!(transfer.chunk_count(), 0);
    assert!(transfer.missing_chunks().is_empty());
    assert!(transfer.next_missing().is_none());
    assert!(matches!(
        FileTransfer::new(
            TransferId(10),
            FileDescriptor::new(path, 0, Sha256Digest::of(b"wrong")),
            8,
            limits()
        ),
        Err(TransferError::FileDigestMismatch)
    ));
}

#[test]
fn storage_enforces_its_own_quota_and_duplicate_rule() {
    let data = b"abcdefgh";
    let descriptor = ChunkDescriptor::new(0, 0, 8, Sha256Digest::of(data));
    let mut storage = MemoryChunkStore::new(Some(4));
    assert_eq!(
        storage.put_chunk(TransferId(1), descriptor, data),
        Err(StorageFault::QuotaExceeded)
    );
    let mut storage = MemoryChunkStore::new(None);
    assert_eq!(storage.put_chunk(TransferId(1), descriptor, data), Ok(()));
    assert_eq!(storage.put_chunk(TransferId(1), descriptor, data), Ok(()));
    let other = ChunkDescriptor::new(0, 0, 8, Sha256Digest::of(b"ABCDEFGH"));
    assert_eq!(
        storage.put_chunk(TransferId(1), other, b"ABCDEFGH"),
        Err(StorageFault::AlreadyExists)
    );
    assert_eq!(storage.used_bytes(), 8);
    assert_eq!(storage.descriptors(TransferId(1)), vec![descriptor]);
    let debug = format!("{storage:?}");
    assert!(!debug.contains("abcdefgh"));
}
