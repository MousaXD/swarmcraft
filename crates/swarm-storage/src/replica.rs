use crate::{transaction::sync_parent, Storage, StorageError};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use swarm_protocol::{BlobDescriptor, BlobEncoding, Hash32, SnapshotManifestV1, WorldId, BLOB_HASH_DOMAIN};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ReplicationError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Protocol(#[from] swarm_protocol::ProtocolError),
    #[error("blob offset mismatch: receiver has {expected} bytes but sender used offset {received}")]
    OffsetMismatch { expected: u64, received: u64 },
    #[error("blob encoded size mismatch: expected {expected} bytes, got {received}")]
    SizeMismatch { expected: u64, received: u64 },
    #[error("snapshot #{0} is not fully replicated")]
    Incomplete(u64),
    #[error("snapshot #{snapshot_number} does not directly extend the accepted canonical history")]
    HistoryConflict { snapshot_number: u64 },
}

impl Storage {
    pub fn missing_blobs(&self, manifest: &SnapshotManifestV1) -> Vec<BlobDescriptor> {
        let mut seen = BTreeSet::new();
        manifest
            .entries
            .iter()
            .filter(|entry| seen.insert(entry.blob.hash) && !self.has_complete_blob(manifest.world_id, &entry.blob))
            .map(|entry| entry.blob.clone())
            .collect()
    }

    /// Protocol-facing history gate for replicated manifests. Agent 2 calls
    /// this before blob negotiation; finalization repeats the same check. Agent
    /// 3 owns the later atomic durable-head/fencing recheck at commit time.
    pub fn validate_replica_history(&self, manifest: &SnapshotManifestV1) -> Result<(), ReplicationError> {
        manifest.validate_semantics()?;
        let current = self.latest_snapshot(manifest.world_id)?;
        validate_replica_direct_extension(current.as_ref(), manifest)
    }

    pub fn has_complete_blob(&self, world: WorldId, descriptor: &BlobDescriptor) -> bool {
        let path = blob_path(self, world, descriptor);
        path.is_file() && verify_encoded_blob(&path, descriptor).is_ok()
    }

    pub fn partial_blob_offset(&self, world: WorldId, descriptor: &BlobDescriptor) -> Result<u64, ReplicationError> {
        let path = partial_blob_path(self, world, descriptor);
        if !path.exists() {
            return Ok(0);
        }
        fs::metadata(&path).map(|metadata| metadata.len()).map_err(|source| StorageError::Io { path, source }.into())
    }

    /// A process may exit after syncing the last partial bytes but before
    /// renaming them into the complete blob namespace. Verify and promote
    /// that exact partial instead of reporting an unfinishable EOF offset.
    pub fn resume_historical_blob(
        &self,
        world: WorldId,
        descriptor: &BlobDescriptor,
    ) -> Result<Option<u64>, ReplicationError> {
        if self.has_complete_blob(world, descriptor) {
            return Ok(None);
        }
        let offset = self.partial_blob_offset(world, descriptor)?;
        if offset > descriptor.encoded_size {
            return Err(ReplicationError::SizeMismatch { expected: descriptor.encoded_size, received: offset });
        }
        if offset == descriptor.encoded_size {
            self.receive_blob_chunk(world, descriptor, offset, &[], true)?;
            return Ok(None);
        }
        Ok(Some(offset))
    }

    pub fn read_encoded_blob_chunk(
        &self,
        world: WorldId,
        descriptor: &BlobDescriptor,
        offset: u64,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, bool), ReplicationError> {
        if offset > descriptor.encoded_size {
            return Err(ReplicationError::OffsetMismatch { expected: descriptor.encoded_size, received: offset });
        }
        let path = blob_path(self, world, descriptor);
        let metadata = fs::metadata(&path).map_err(|source| StorageError::Io { path: path.clone(), source })?;
        if metadata.len() != descriptor.encoded_size {
            return Err(StorageError::BlobCorrupt(descriptor.hash).into());
        }
        let mut file = File::open(&path).map_err(|source| StorageError::Io { path: path.clone(), source })?;
        file.seek(SeekFrom::Start(offset)).map_err(|source| StorageError::Io { path: path.clone(), source })?;
        let requested = (descriptor.encoded_size - offset).min(max_bytes as u64) as usize;
        let mut data = vec![0u8; requested];
        file.read_exact(&mut data).map_err(|source| StorageError::Io { path, source })?;
        Ok((data, offset + requested as u64 == descriptor.encoded_size))
    }

    pub fn receive_blob_chunk(
        &self,
        world: WorldId,
        descriptor: &BlobDescriptor,
        offset: u64,
        data: &[u8],
        finished: bool,
    ) -> Result<u64, ReplicationError> {
        // Partial names are not canonical or collected. Serialize only
        // complete promotion with publication/GC, before the world lock.
        let _gc = if finished { Some(self.try_lock_blob_gc_for_payload_publish(world)?) } else { None };
        let _guard = self.lock_world_transaction(world)?;
        let budget = self.try_begin_blob_write(world)?;
        let dir = self.world_dir(world).join("blobs");
        fs::create_dir_all(&dir).map_err(|source| StorageError::Io { path: dir.clone(), source })?;
        let partial = partial_blob_path(self, world, descriptor);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&partial)
            .map_err(|source| StorageError::Io { path: partial.clone(), source })?;
        let current = file.metadata().map_err(|source| StorageError::Io { path: partial.clone(), source })?.len();
        if current != offset {
            return Err(ReplicationError::OffsetMismatch { expected: current, received: offset });
        }
        let next = current
            .checked_add(data.len() as u64)
            .ok_or(ReplicationError::SizeMismatch { expected: descriptor.encoded_size, received: u64::MAX })?;
        if next > descriptor.encoded_size {
            return Err(ReplicationError::SizeMismatch { expected: descriptor.encoded_size, received: next });
        }
        budget.require(data.len() as u64)?;
        file.write_all(data).map_err(|source| StorageError::Io { path: partial.clone(), source })?;
        file.sync_data().map_err(|source| StorageError::Io { path: partial.clone(), source })?;
        drop(file);
        if finished {
            if next != descriptor.encoded_size {
                return Err(ReplicationError::SizeMismatch { expected: descriptor.encoded_size, received: next });
            }
            if let Err(error) = verify_encoded_blob(&partial, descriptor) {
                match fs::remove_file(&partial) {
                    Ok(()) => sync_parent(&dir)?,
                    Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => return Err(StorageError::Io { path: partial, source }.into()),
                }
                return Err(error);
            }
            let final_path = blob_path(self, world, descriptor);
            if final_path.exists() && verify_encoded_blob(&final_path, descriptor).is_ok() {
                // Never unlink a verified existing recovery blob just to
                // promote an identical download; a failed rename must not
                // destroy the only committed copy.
                fs::remove_file(&partial).map_err(|source| StorageError::Io { path: partial, source })?;
                sync_parent(&dir)?;
                return Ok(next);
            }
            fs::rename(&partial, &final_path)
                .map_err(|source| StorageError::Io { path: final_path.clone(), source })?;
            sync_parent(&dir)?;
        }
        Ok(next)
    }

    pub fn finalize_replica(&self, manifest: &SnapshotManifestV1) -> Result<(), ReplicationError> {
        self.validate_replica_history(manifest)?;
        if !self.missing_blobs(manifest).is_empty() {
            return Err(ReplicationError::Incomplete(manifest.snapshot_number));
        }
        // Exact duplicates also need the shared commit durability barrier.
        self.commit_snapshot_streaming(manifest)?;
        Ok(())
    }
}

fn validate_replica_direct_extension(
    previous: Option<&SnapshotManifestV1>,
    manifest: &SnapshotManifestV1,
) -> Result<(), ReplicationError> {
    match previous {
        None => {
            if manifest.snapshot_number != 1 || manifest.previous_snapshot_hash.is_some() {
                return Err(ReplicationError::HistoryConflict { snapshot_number: manifest.snapshot_number });
            }
        }
        Some(previous) => {
            if manifest == previous {
                return Ok(());
            }
            let expected_number =
                previous.snapshot_number.checked_add(1).ok_or(StorageError::CounterExhausted("snapshot number"))?;
            let expected_sequence =
                previous.sequence.checked_add(1).ok_or(StorageError::CounterExhausted("snapshot sequence"))?;
            let expected_parent = previous.manifest_hash()?;
            if manifest.snapshot_number != expected_number
                || manifest.sequence != expected_sequence
                || manifest.previous_snapshot_hash != Some(expected_parent)
            {
                return Err(ReplicationError::HistoryConflict { snapshot_number: manifest.snapshot_number });
            }
        }
    }
    Ok(())
}

fn blob_path(storage: &Storage, world: WorldId, descriptor: &BlobDescriptor) -> PathBuf {
    let suffix = match descriptor.encoding {
        BlobEncoding::Raw => "raw",
        BlobEncoding::Zstd => "zst",
    };
    storage.world_dir(world).join("blobs").join(format!("{}.{}", descriptor.hash.to_hex(), suffix))
}

fn partial_blob_path(storage: &Storage, world: WorldId, descriptor: &BlobDescriptor) -> PathBuf {
    let mut path = blob_path(storage, world, descriptor);
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or("blob");
    path.set_extension(format!("{extension}.part"));
    path
}

fn verify_encoded_blob(path: &Path, descriptor: &BlobDescriptor) -> Result<(), ReplicationError> {
    if fs::metadata(path).map_err(|source| StorageError::Io { path: path.to_path_buf(), source })?.len()
        != descriptor.encoded_size
    {
        return Err(StorageError::BlobCorrupt(descriptor.hash).into());
    }
    let file = File::open(path).map_err(|source| StorageError::Io { path: path.to_path_buf(), source })?;
    let mut reader: Box<dyn Read> = match descriptor.encoding {
        BlobEncoding::Raw => Box::new(file),
        BlobEncoding::Zstd => {
            Box::new(zstd::stream::read::Decoder::new(file).map_err(|_| StorageError::BlobCorrupt(descriptor.hash))?)
        }
    };
    verify_decoded_blob(&mut reader, path, descriptor)
}

fn verify_decoded_blob(
    reader: &mut dyn Read,
    path: &Path,
    descriptor: &BlobDescriptor,
) -> Result<(), ReplicationError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(BLOB_HASH_DOMAIN);
    let mut total = 0u64;
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let remaining = descriptor.uncompressed_size.saturating_sub(total);
        let read_limit = remaining.saturating_add(1).min(buffer.len() as u64) as usize;
        let read = reader
            .read(&mut buffer[..read_limit])
            .map_err(|source| StorageError::Io { path: path.to_path_buf(), source })?;
        if read == 0 {
            break;
        }
        if read as u64 > remaining {
            return Err(StorageError::BlobCorrupt(descriptor.hash).into());
        }
        total += read as u64;
        hasher.update(&buffer[..read]);
    }
    if total != descriptor.uncompressed_size || Hash32(*hasher.finalize().as_bytes()) != descriptor.hash {
        return Err(StorageError::BlobCorrupt(descriptor.hash).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarm_protocol::{snapshot_state_root, PeerId, SnapshotEntry, PROTOCOL_VERSION};

    fn manifest(number: u64, sequence: u64, previous: Option<Hash32>, marker: u8) -> SnapshotManifestV1 {
        let entries = vec![SnapshotEntry {
            path: "level.dat".into(),
            blob: BlobDescriptor {
                hash: Hash32([marker; 32]),
                uncompressed_size: 1,
                encoded_size: 1,
                encoding: BlobEncoding::Raw,
            },
        }];
        SnapshotManifestV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: WorldId([1; 32]),
            snapshot_number: number,
            epoch: 1,
            sequence,
            previous_snapshot_hash: previous,
            state_root: snapshot_state_root(&entries).unwrap(),
            entries,
            authority_peer_id: PeerId([2; 32]),
            authority_public_key: [2; 32],
            signature: vec![marker; 64],
        }
    }

    struct ExpansionProbe {
        reads: usize,
        largest_request: usize,
    }

    impl Read for ExpansionProbe {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            self.largest_request = self.largest_request.max(buffer.len());
            buffer.fill(0);
            Ok(buffer.len())
        }
    }

    #[test]
    fn replicated_snapshot_history_requires_exact_direct_parent() {
        let first = manifest(1, 7, None, 1);
        assert!(validate_replica_direct_extension(None, &first).is_ok());
        assert!(validate_replica_direct_extension(Some(&first), &first).is_ok());

        let parent = first.manifest_hash().unwrap();
        let next = manifest(2, 8, Some(parent), 2);
        assert!(validate_replica_direct_extension(Some(&first), &next).is_ok());

        let skipped_number = manifest(3, 8, Some(parent), 3);
        assert!(matches!(
            validate_replica_direct_extension(Some(&first), &skipped_number),
            Err(ReplicationError::HistoryConflict { .. })
        ));

        let skipped_sequence = manifest(2, 9, Some(parent), 4);
        assert!(matches!(
            validate_replica_direct_extension(Some(&first), &skipped_sequence),
            Err(ReplicationError::HistoryConflict { .. })
        ));

        let wrong_parent = manifest(2, 8, Some(Hash32([9; 32])), 5);
        assert!(matches!(
            validate_replica_direct_extension(Some(&first), &wrong_parent),
            Err(ReplicationError::HistoryConflict { .. })
        ));

        let same_sequence_conflict = manifest(2, 7, Some(parent), 6);
        assert!(matches!(
            validate_replica_direct_extension(Some(&first), &same_sequence_conflict),
            Err(ReplicationError::HistoryConflict { .. })
        ));
    }

    #[test]
    fn final_replica_chunk_retries_without_mutating_payload_while_gc_namespace_is_owned() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::open(temp.path().join("store")).unwrap();
        let world = WorldId([0xb2; 32]);
        let bytes = b"completed only after the namespace lock is released";
        let descriptor = BlobDescriptor {
            hash: BlobDescriptor::hash_uncompressed(bytes),
            uncompressed_size: bytes.len() as u64,
            encoded_size: bytes.len() as u64,
            encoding: BlobEncoding::Raw,
        };
        let prefix = 10;
        storage.receive_blob_chunk(world, &descriptor, 0, &bytes[..prefix], false).unwrap();
        let guard = storage.lock_blob_gc_for_snapshot_commit(world).unwrap();
        // A complete publisher must not wait behind the GC owner or consume
        // the final chunk. The offset remains available for an exact retry.
        assert!(matches!(
            storage.receive_blob_chunk(world, &descriptor, prefix as u64, &bytes[prefix..], true),
            Err(ReplicationError::Storage(StorageError::StoragePressure { .. }))
        ));
        assert_eq!(storage.partial_blob_offset(world, &descriptor).unwrap(), prefix as u64);
        assert!(!storage.has_complete_blob(world, &descriptor));
        drop(guard);
        assert_eq!(
            storage.receive_blob_chunk(world, &descriptor, prefix as u64, &bytes[prefix..], true).unwrap(),
            bytes.len() as u64
        );
        assert!(storage.has_complete_blob(world, &descriptor));
    }

    #[test]
    fn visible_replica_blob_after_failed_rename_sync_cannot_publish_checkpoint() {
        use crate::transaction::fail_next_directory_sync_for_test;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("level.dat"), b"exact replicated checkpoint").unwrap();
        let sender = Storage::open(temp.path().join("sender")).unwrap();
        let world = WorldId([0xb1; 32]);
        let mut snapshot = sender
            .snapshot_directory_streaming(
                &source,
                crate::SnapshotContext {
                    world,
                    snapshot_number: 1,
                    epoch: 1,
                    sequence: 1,
                    previous_snapshot_hash: None,
                    authority_peer_id: PeerId([2; 32]),
                    authority_public_key: [2; 32],
                },
            )
            .unwrap();
        snapshot.signature = vec![1; 64];
        let manifest = snapshot.manifest();
        let descriptor = &manifest.entries[0].blob;
        let (bytes, finished) = sender
            .read_encoded_blob_chunk(world, descriptor, 0, usize::try_from(descriptor.encoded_size).unwrap())
            .unwrap();
        assert!(finished);
        let receiver_root = temp.path().join("receiver");
        let receiver = Storage::open(&receiver_root).unwrap();
        assert!(receiver.canonical_snapshot_head(world).unwrap().head.is_none());
        let path = blob_path(&receiver, world, descriptor);
        let blob_dir = path.parent().unwrap();
        let world_dir = receiver.world_dir(world);

        // The last chunk is synced and renamed, but its containing
        // directory fails to sync. Its bytes remain readable after reopen.
        fail_next_directory_sync_for_test(blob_dir);
        assert!(receiver
            .receive_blob_chunk(world, descriptor, 0, &bytes, true)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(receiver);
        let receiver = Storage::open(&receiver_root).unwrap();
        assert!(receiver.missing_blobs(manifest).is_empty());
        let manifest_path = world_dir.join("snapshots").join("00000000000000000001.postcard");
        let intent_path = world_dir.join("metadata").join("snapshot-commit.intent.postcard");
        for directory in [blob_dir, world_dir.as_path()] {
            fail_next_directory_sync_for_test(directory);
            assert!(receiver
                .finalize_replica(manifest)
                .unwrap_err()
                .to_string()
                .contains("injected directory sync failure"));
            assert!(receiver.canonical_snapshot_head(world).unwrap().head.is_none());
            assert!(!manifest_path.exists());
            assert!(!intent_path.exists());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        receiver.finalize_replica(manifest).unwrap();
        assert_eq!(receiver.latest_snapshot(world).unwrap().as_ref(), Some(manifest));
        // An exact finalization retry must not bypass the same prerequisite.
        fail_next_directory_sync_for_test(blob_dir);
        assert!(receiver
            .finalize_replica(manifest)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        receiver.finalize_replica(manifest).unwrap();
        assert_eq!(receiver.latest_snapshot(world).unwrap().as_ref(), Some(manifest));
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn decoded_verifier_reads_only_one_byte_beyond_declared_size_before_rejection() {
        let descriptor = BlobDescriptor {
            hash: Hash32([0; 32]),
            uncompressed_size: 1,
            encoded_size: 0,
            encoding: BlobEncoding::Zstd,
        };
        let mut probe = ExpansionProbe { reads: 0, largest_request: 0 };
        let error = verify_decoded_blob(&mut probe, Path::new("amplification.zst"), &descriptor).unwrap_err();

        assert!(matches!(
            error,
            ReplicationError::Storage(StorageError::BlobCorrupt(hash)) if hash == descriptor.hash
        ));
        assert_eq!(probe.reads, 1);
        assert_eq!(probe.largest_request, 2);
    }

    #[test]
    fn zstd_replica_verifier_rejects_expansion_past_declared_size() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("amplification.zst");
        let expanded = vec![0u8; 8 * 1024 * 1024];
        let encoded = zstd::stream::encode_all(expanded.as_slice(), 3).unwrap();
        fs::write(&path, &encoded).unwrap();
        let mut hasher = blake3::Hasher::new();
        hasher.update(BLOB_HASH_DOMAIN);
        hasher.update(&[0]);
        let descriptor = BlobDescriptor {
            hash: Hash32(*hasher.finalize().as_bytes()),
            uncompressed_size: 1,
            encoded_size: encoded.len() as u64,
            encoding: BlobEncoding::Zstd,
        };

        assert!(matches!(
            verify_encoded_blob(&path, &descriptor),
            Err(ReplicationError::Storage(StorageError::BlobCorrupt(hash))) if hash == descriptor.hash
        ));
    }
}
