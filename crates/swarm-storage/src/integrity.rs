use crate::{
    transaction::{
        confirm_existing_exact, durable_atomic_write, durable_create_once, durable_remove,
        durable_write_exact_or_absent, WorldTransactionGuard,
    },
    Storage, StorageError,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use swarm_protocol::{Hash32, SnapshotManifestV1, WorldId};

const HEAD_FILE: &str = "canonical-snapshot-head.postcard";
const HEAD_REQUIRED_FILE: &str = "canonical-snapshot-head.required";
const COMMIT_INTENT_FILE: &str = "snapshot-commit.intent.postcard";
const HEAD_REQUIRED_BYTES: &[u8] = b"swarmcraft-canonical-head-v1\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalSnapshotRefV1 {
    pub snapshot_number: u64,
    pub manifest_hash: Hash32,
    pub epoch: u64,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalSnapshotHeadV1 {
    pub world_id: WorldId,
    pub head: Option<CanonicalSnapshotRefV1>,
}

/// Optional caller-provided generation fence for a canonical snapshot commit.
///
/// Ordinary commits are still serialized with epoch/head mutation and verify the
/// currently durable epoch/authority. Callers that own an authority lease can
/// additionally bind the exact fencing token and exact previously observed head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotCommitFence {
    pub expected_epoch: u64,
    pub expected_fencing_token: u64,
    pub expected_head: Option<CanonicalSnapshotRefV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SnapshotCommitIntentV1 {
    world_id: WorldId,
    previous_head: Option<CanonicalSnapshotRefV1>,
    next_head: CanonicalSnapshotRefV1,
}

#[derive(Debug)]
pub(crate) struct SnapshotCommitTransaction {
    _guard: WorldTransactionGuard,
    world: WorldId,
    next_head: CanonicalSnapshotRefV1,
    intent_path: PathBuf,
}

impl Storage {
    pub fn canonical_snapshot_head(&self, world: WorldId) -> Result<CanonicalSnapshotHeadV1, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.load_or_initialize_canonical_head_locked(world)
    }

    pub(crate) fn begin_snapshot_commit_transaction(
        &self,
        guard: WorldTransactionGuard,
        manifest: &SnapshotManifestV1,
        fence: Option<SnapshotCommitFence>,
        replica_membership: Option<(Hash32, Hash32, swarm_protocol::PeerId)>,
    ) -> Result<SnapshotCommitTransaction, StorageError> {
        self.ensure_recovery_evidence_superseded_locked(manifest.world_id)?;
        let current = self.load_or_initialize_canonical_head_locked(manifest.world_id)?;
        let previous = current.head;
        validate_direct_extension(previous, manifest)?;

        let epoch_path = self.world_dir(manifest.world_id).join("metadata").join("epoch.postcard");
        let current_epoch =
            if path_exists_checked(&epoch_path)? { Some(self.load_epoch_record(manifest.world_id)?) } else { None };
        if let Some(epoch) = current_epoch.as_ref() {
            if epoch.epoch_number != manifest.epoch
                || epoch.authority_peer_id != manifest.authority_peer_id
                || epoch.authority_public_key != manifest.authority_public_key
            {
                return Err(StorageError::SnapshotFenceMismatch {
                    world: manifest.world_id,
                    expected_epoch: epoch.epoch_number,
                    expected_fencing_token: epoch.fencing_token,
                });
            }
        }

        if let Some(fence) = fence {
            let epoch = current_epoch.ok_or(StorageError::SnapshotFenceMismatch {
                world: manifest.world_id,
                expected_epoch: fence.expected_epoch,
                expected_fencing_token: fence.expected_fencing_token,
            })?;
            if epoch.epoch_number != fence.expected_epoch
                || epoch.fencing_token != fence.expected_fencing_token
                || previous != fence.expected_head
            {
                return Err(StorageError::SnapshotFenceMismatch {
                    world: manifest.world_id,
                    expected_epoch: fence.expected_epoch,
                    expected_fencing_token: fence.expected_fencing_token,
                });
            }
        }

        if let Some((expected_epoch_hash, expected_membership, recipient)) = replica_membership {
            let membership = self.load_membership_record(manifest.world_id)?;
            let descriptor = self.load_world_descriptor(manifest.world_id)?;
            if self.load_epoch_record(manifest.world_id)?.record_hash()? != expected_epoch_hash
                || !self.list_solo_conflicts(manifest.world_id)?.is_empty()
                || membership.record_hash()? != expected_membership
                || descriptor.members != membership.members
                || membership.epoch != manifest.epoch
                || membership.authority_peer_id != manifest.authority_peer_id
                || membership.authority_public_key != manifest.authority_public_key
                || !membership.members.iter().any(|member| !member.banned && member.peer_id == recipient)
                || self.first_contact_replay_pinned_locked(manifest.world_id)?
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }

        let next_head = canonical_ref(manifest)?;
        let intent = SnapshotCommitIntentV1 { world_id: manifest.world_id, previous_head: previous, next_head };
        let intent_path = self.commit_intent_path(manifest.world_id);
        durable_atomic_write(&intent_path, &postcard::to_allocvec(&intent)?)?;

        Ok(SnapshotCommitTransaction { _guard: guard, world: manifest.world_id, next_head, intent_path })
    }

    pub(crate) fn finish_snapshot_commit_transaction(
        &self,
        transaction: SnapshotCommitTransaction,
    ) -> Result<(), StorageError> {
        let head = CanonicalSnapshotHeadV1 { world_id: transaction.world, head: Some(transaction.next_head) };
        durable_atomic_write(&self.canonical_head_path(transaction.world), &postcard::to_allocvec(&head)?)?;
        durable_write_exact_or_absent(&self.head_required_path(transaction.world), HEAD_REQUIRED_BYTES)?;
        durable_remove(&transaction.intent_path)?;
        Ok(())
    }

    pub(crate) fn cancel_snapshot_commit_before_manifest(
        &self,
        transaction: SnapshotCommitTransaction,
    ) -> Result<(), StorageError> {
        durable_remove(&transaction.intent_path)?;
        Ok(())
    }

    pub(crate) fn validate_canonical_snapshot_namespace_locked(&self, world: WorldId) -> Result<(), StorageError> {
        let head = self.load_or_initialize_canonical_head_locked(world)?;
        self.validate_no_orphan_manifests_locked(world, head.head)
    }

    pub(crate) fn load_or_initialize_canonical_head_locked(
        &self,
        world: WorldId,
    ) -> Result<CanonicalSnapshotHeadV1, StorageError> {
        let head_path = self.canonical_head_path(world);
        let required_path = self.head_required_path(world);
        let intent_path = self.commit_intent_path(world);

        if path_exists_checked(&intent_path)? {
            let bytes =
                fs::read(&intent_path).map_err(|source| StorageError::Io { path: intent_path.clone(), source })?;
            let intent: SnapshotCommitIntentV1 = postcard::from_bytes(&bytes)?;
            if intent.world_id != world {
                return Err(StorageError::WorldMetadataMismatch);
            }
            if path_exists_checked(&head_path)? {
                let head = self.read_head_file(world, &head_path)?;
                if head.head == Some(intent.next_head) {
                    self.validate_head_target_locked(world, head.head)?;
                    // A previous atomic rename can leave the intended head
                    // visible even when its namespace sync failed. Retain the
                    // intent until the exact head and required marker have
                    // both passed their durability barriers.
                    confirm_existing_exact(&head_path, &postcard::to_allocvec(&head)?)?;
                    durable_write_exact_or_absent(&required_path, HEAD_REQUIRED_BYTES)?;
                    durable_remove(&intent_path)?;
                    return Ok(head);
                }
            }
            return Err(StorageError::SnapshotCommitIncomplete {
                world,
                snapshot_number: intent.next_head.snapshot_number,
            });
        }

        if path_exists_checked(&head_path)? {
            let head = self.read_head_file(world, &head_path)?;
            self.validate_head_target_locked(world, head.head)?;
            durable_create_once(&required_path, HEAD_REQUIRED_BYTES)?;
            return Ok(head);
        }

        if path_exists_checked(&required_path)? {
            return Err(StorageError::MissingCanonicalHead(world));
        }

        // One-time legacy migration. Before this campaign no durable head file
        // existed, so the highest internally consistent surviving manifest is
        // adopted exactly once. The required marker is then made durable; any
        // later head loss is distinguishable and fails closed.
        let legacy = self.highest_legacy_manifest_locked(world)?;
        let head = CanonicalSnapshotHeadV1 { world_id: world, head: legacy.as_ref().map(canonical_ref).transpose()? };
        durable_atomic_write(&head_path, &postcard::to_allocvec(&head)?)?;
        durable_create_once(&required_path, HEAD_REQUIRED_BYTES)?;
        self.validate_head_target_locked(world, head.head)?;
        Ok(head)
    }

    fn read_head_file(&self, world: WorldId, path: &PathBuf) -> Result<CanonicalSnapshotHeadV1, StorageError> {
        let bytes = fs::read(path).map_err(|source| StorageError::Io { path: path.clone(), source })?;
        let head: CanonicalSnapshotHeadV1 = postcard::from_bytes(&bytes)?;
        if head.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(head)
    }

    fn validate_head_target_locked(
        &self,
        world: WorldId,
        head: Option<CanonicalSnapshotRefV1>,
    ) -> Result<(), StorageError> {
        let Some(head) = head else {
            return Ok(());
        };
        let manifest = self.load_snapshot_file_unchecked(world, head.snapshot_number).map_err(|error| match error {
            StorageError::SnapshotNotFound(_) => StorageError::MissingCanonicalHeadTarget {
                world,
                snapshot_number: head.snapshot_number,
                manifest_hash: head.manifest_hash,
            },
            other => other,
        })?;
        let actual = canonical_ref(&manifest)?;
        if actual != head {
            return Err(StorageError::CanonicalHeadMismatch { world, snapshot_number: head.snapshot_number });
        }
        Ok(())
    }

    pub(crate) fn validate_no_orphan_manifests_locked(
        &self,
        world: WorldId,
        head: Option<CanonicalSnapshotRefV1>,
    ) -> Result<(), StorageError> {
        let manifests = self.raw_snapshot_manifests(world)?;
        let highest_allowed = head.map(|value| value.snapshot_number).unwrap_or(0);
        if let Some(orphan) = manifests.iter().find(|manifest| manifest.snapshot_number > highest_allowed) {
            return Err(StorageError::UncommittedSnapshotOrphan { world, snapshot_number: orphan.snapshot_number });
        }
        Ok(())
    }

    fn highest_legacy_manifest_locked(&self, world: WorldId) -> Result<Option<SnapshotManifestV1>, StorageError> {
        let mut manifests = self.raw_snapshot_manifests(world)?;
        manifests.sort_by_key(|manifest| manifest.snapshot_number);
        Ok(manifests.pop())
    }

    pub(crate) fn raw_snapshot_manifests(&self, world: WorldId) -> Result<Vec<SnapshotManifestV1>, StorageError> {
        let dir = self.world_dir(world).join("snapshots");
        if !path_exists_checked(&dir)? {
            return Ok(Vec::new());
        }
        let mut manifests = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|source| StorageError::Io { path: dir.clone(), source })? {
            let entry = entry.map_err(|source| StorageError::Io { path: dir.clone(), source })?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("postcard") {
                continue;
            }
            let stem = path.file_stem().and_then(|value| value.to_str()).ok_or(StorageError::WorldMetadataMismatch)?;
            let number = stem.parse::<u64>().map_err(|_| StorageError::WorldMetadataMismatch)?;
            let manifest = self.load_snapshot_file_unchecked(world, number)?;
            if manifest.world_id != world || manifest.snapshot_number != number {
                return Err(StorageError::WorldMetadataMismatch);
            }
            manifests.push(manifest);
        }
        manifests.sort_by_key(|manifest| manifest.snapshot_number);
        Ok(manifests)
    }

    pub(crate) fn load_snapshot_file_unchecked(
        &self,
        world: WorldId,
        number: u64,
    ) -> Result<SnapshotManifestV1, StorageError> {
        let path = self.world_dir(world).join("snapshots").join(format!("{number:020}.postcard"));
        if !path_exists_checked(&path)? {
            return Err(StorageError::SnapshotNotFound(number));
        }
        let bytes = fs::read(&path).map_err(|source| StorageError::Io { path: path.clone(), source })?;
        let manifest: SnapshotManifestV1 = postcard::from_bytes(&bytes)?;
        if manifest.world_id != world || manifest.snapshot_number != number {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(manifest)
    }

    fn canonical_head_path(&self, world: WorldId) -> PathBuf {
        self.world_dir(world).join("metadata").join(HEAD_FILE)
    }

    fn head_required_path(&self, world: WorldId) -> PathBuf {
        self.world_dir(world).join("metadata").join(HEAD_REQUIRED_FILE)
    }

    fn commit_intent_path(&self, world: WorldId) -> PathBuf {
        self.world_dir(world).join("metadata").join(COMMIT_INTENT_FILE)
    }
}

/// Presence of a canonical file is a security decision: unreadable files
/// and symlinks are never equivalent to a missing record.
fn path_exists_checked(path: &Path) -> Result<bool, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(StorageError::SymlinkUnsupported(path.to_path_buf())),
        Ok(_) => Ok(true),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(StorageError::Io { path: path.to_path_buf(), source }),
    }
}

fn canonical_ref(manifest: &SnapshotManifestV1) -> Result<CanonicalSnapshotRefV1, StorageError> {
    Ok(CanonicalSnapshotRefV1 {
        snapshot_number: manifest.snapshot_number,
        manifest_hash: manifest.manifest_hash()?,
        epoch: manifest.epoch,
        sequence: manifest.sequence,
    })
}

fn validate_direct_extension(
    previous: Option<CanonicalSnapshotRefV1>,
    manifest: &SnapshotManifestV1,
) -> Result<(), StorageError> {
    match previous {
        None => {
            if manifest.snapshot_number != 1 || manifest.previous_snapshot_hash.is_some() {
                return Err(StorageError::SnapshotHistoryConflict { snapshot_number: manifest.snapshot_number });
            }
        }
        Some(previous) => {
            let expected_number =
                previous.snapshot_number.checked_add(1).ok_or(StorageError::SnapshotNumberExhausted)?;
            let expected_sequence = previous.sequence.checked_add(1).ok_or(StorageError::SnapshotNumberExhausted)?;
            if manifest.snapshot_number != expected_number
                || manifest.sequence != expected_sequence
                || manifest.previous_snapshot_hash != Some(previous.manifest_hash)
            {
                return Err(StorageError::SnapshotHistoryConflict { snapshot_number: manifest.snapshot_number });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod commit_recovery_tests {
    use super::*;
    use crate::{
        transaction::{fail_next_atomic_post_rename_sync_for_test, fail_next_directory_sync_for_test},
        SnapshotContext,
    };
    use swarm_protocol::PeerId;

    #[test]
    fn visible_head_after_failed_rename_sync_retains_intent_until_durable() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("level.dat"), b"canonical head durability").unwrap();
        let root = temp.path().join("store");
        let storage = Storage::open(&root).unwrap();
        let world = WorldId([0x74; 32]);
        let mut snapshot = storage
            .snapshot_directory_streaming(
                &source,
                SnapshotContext {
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
        assert!(storage.canonical_snapshot_head(world).unwrap().head.is_none());
        let head_path = storage.canonical_head_path(world);
        let intent_path = storage.commit_intent_path(world);
        let required_path = storage.head_required_path(world);
        fail_next_atomic_post_rename_sync_for_test(&head_path);
        assert!(storage
            .commit_snapshot_streaming(&snapshot)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        let head_bytes = fs::read(&head_path).unwrap();
        let intent_bytes = fs::read(&intent_path).unwrap();
        let marker_bytes = fs::read(&required_path).unwrap();
        drop(storage);
        let reopened = Storage::open(&root).unwrap();
        for directory in [reopened.world_dir(world), head_path.parent().unwrap().to_path_buf()] {
            fail_next_directory_sync_for_test(&directory);
            assert!(reopened
                .canonical_snapshot_head(world)
                .unwrap_err()
                .to_string()
                .contains("injected directory sync failure"));
            assert_eq!(fs::read(&intent_path).unwrap(), intent_bytes);
            assert_eq!(fs::read(&head_path).unwrap(), head_bytes);
            assert_eq!(fs::read(&required_path).unwrap(), marker_bytes);
        }
        // A malformed existing required marker must never be silently
        // treated as proof that the canonical head is permanently required.
        fs::write(&required_path, b"conflicting marker").unwrap();
        assert!(reopened.canonical_snapshot_head(world).is_err());
        assert_eq!(fs::read(&intent_path).unwrap(), intent_bytes);
        assert_eq!(fs::read(&required_path).unwrap(), b"conflicting marker");
        fs::write(&required_path, &marker_bytes).unwrap();
        let head = reopened.canonical_snapshot_head(world).unwrap();
        assert_eq!(head.head, Some(canonical_ref(snapshot.manifest()).unwrap()));
        assert!(!intent_path.exists());
        assert_eq!(fs::read(&head_path).unwrap(), head_bytes);
        assert_eq!(reopened.latest_snapshot(world).unwrap().as_ref(), Some(snapshot.manifest()));
    }
}

#[cfg(all(test, unix))]
mod filesystem_presence_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn dangling_canonical_head_marker_cannot_be_treated_as_missing() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x72; 32]);
        let metadata = storage.world_dir(world).join("metadata");
        fs::create_dir_all(&metadata).unwrap();
        let required_path = metadata.join(HEAD_REQUIRED_FILE);
        symlink(metadata.join("nonexistent-marker"), &required_path).unwrap();

        assert!(matches!(
            storage.canonical_snapshot_head(world),
            Err(StorageError::SymlinkUnsupported(path)) if path == required_path
        ));
        assert!(!metadata.join(HEAD_FILE).exists());
    }

    #[test]
    fn dangling_snapshot_directory_is_not_empty_legacy_history() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x73; 32]);
        let snapshots = storage.world_dir(world).join("snapshots");
        fs::create_dir_all(snapshots.parent().unwrap()).unwrap();
        symlink(storage.world_dir(world).join("missing-snapshots"), &snapshots).unwrap();

        assert!(matches!(
            storage.canonical_snapshot_head(world),
            Err(StorageError::SymlinkUnsupported(path)) if path == snapshots
        ));
    }
}
