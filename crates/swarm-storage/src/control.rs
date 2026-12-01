use crate::{
    transaction::{
        canonical_file_exists, confirm_existing_exact, durable_atomic_write, durable_remove,
        durable_write_exact_or_absent, io_error, read_canonical_file, sync_parent,
    },
    CanonicalSnapshotHeadV1, CanonicalSnapshotRefV1, Storage, StorageError,
};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::PathBuf};
use swarm_protocol::{
    AuthorityLeaseGrantV1, AuthorityTransferV1, EpochMode, EpochRecordV1, Hash32, HistoricalCheckpointV1,
    HistoricalReplayProofV1, HistoricalTransitionV1, MembershipRecordV1, SleepRecordV1, TransferPhase, WorldConfigV1,
    WorldDescriptorV1, WorldId,
};

/// Exact signed local control state and canonical data boundary. This is a
/// compare-and-swap anchor, not authority to install a successor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleReplayAnchorV1 {
    pub epoch: EpochRecordV1,
    pub membership: MembershipRecordV1,
    pub config: WorldConfigV1,
    pub descriptor: WorldDescriptorV1,
    pub head: CanonicalSnapshotRefV1,
}

impl StaleReplayAnchorV1 {
    pub fn is_extended_by(&self, proof: &HistoricalReplayProofV1) -> bool {
        let epoch_index = self.epoch.epoch_number.checked_sub(1).and_then(|value| usize::try_from(value).ok());
        let membership_index = usize::try_from(self.membership.sequence).ok();
        let config_index = self.config.sequence.checked_sub(1).and_then(|value| usize::try_from(value).ok());
        let head_index = self.head.snapshot_number.checked_sub(1).and_then(|value| usize::try_from(value).ok());
        proof.world_id == self.epoch.world_id
            && proof.epochs.last().is_some_and(|epoch| epoch.epoch_number > self.epoch.epoch_number)
            && epoch_index.and_then(|index| proof.epochs.get(index)) == Some(&self.epoch)
            && membership_index.and_then(|index| proof.membership.get(index)) == Some(&self.membership)
            && config_index.and_then(|index| proof.configs.get(index)) == Some(&self.config)
            && head_index.and_then(|index| proof.checkpoints.get(index)).is_some_and(|checkpoint| {
                checkpoint.snapshot_number == self.head.snapshot_number
                    && checkpoint.manifest_hash == self.head.manifest_hash
                    && checkpoint.epoch == self.head.epoch
                    && checkpoint.sequence == self.head.sequence
            })
    }
}

pub(crate) fn crash_retirement_history_matches(anchor: &StaleReplayAnchorV1, proof: &HistoricalReplayProofV1) -> bool {
    let Some(index) = anchor.epoch.epoch_number.checked_sub(1).and_then(|epoch| usize::try_from(epoch).ok()) else {
        return false;
    };
    anchor.is_extended_by(proof)
        && matches!(proof.transitions.get(index), Some(HistoricalTransitionV1::Recovery(certificate))
            if certificate.ballot.base_epoch == anchor.epoch.epoch_number
                && certificate.ballot.base_fencing_token == anchor.epoch.fencing_token
                && certificate.ballot.candidate_peer_id != anchor.epoch.authority_peer_id)
        && proof.epochs.last().is_some_and(|epoch| epoch.authority_peer_id != anchor.epoch.authority_peer_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StagedStaleReplayV1 {
    anchor: StaleReplayAnchorV1,
    proof: HistoricalReplayProofV1,
}

const STALE_REPLAY_PROOF: &str = "stale-replay-proof.postcard";
const CRASH_RETIREMENT_REPLAY: &str = "crash-retirement-replay.postcard";

const FIRST_CONTACT_REPLAY: &str = "first-contact-replay.postcard";
const FIRST_CONTACT_PUBLICATION: &str = "first-contact-publication.postcard";

/// A first-contact recipient retains its original signed admission and
/// descriptor while a newer certified authority supplies data. The target
/// membership is not installed by staging an envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstContactReplayV1 {
    pub admission: MembershipRecordV1,
    pub descriptor: WorldDescriptorV1,
    pub proof: HistoricalReplayProofV1,
}

impl FirstContactReplayV1 {
    fn target_descriptor(&self) -> Result<WorldDescriptorV1, StorageError> {
        let mut descriptor = self.descriptor.clone();
        descriptor.members = self.proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?.members.clone();
        descriptor.normalize();
        descriptor.validate_semantics()?;
        Ok(descriptor)
    }

    fn commitment(&self) -> Result<Hash32, StorageError> {
        Ok(Hash32(*blake3::hash(&postcard::to_allocvec(self)?).as_bytes()))
    }
}

impl Storage {
    /// Low-level canonical record writer, also used by historical/fixture
    /// setup. Even ordinary low-level writes retain the recovery evidence
    /// fence. Production transitions additionally use the checked CAS below.
    pub fn save_epoch_record(&self, record: &EpochRecordV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(record.world_id)?;
        if record.mode != EpochMode::Recovery {
            let world = record.world_id;
            let path = self.control_path(world, "epoch.postcard");
            if !canonical_file_exists(&path)? || self.load_epoch_record(world)? != *record {
                self.ensure_recovery_evidence_superseded_locked(world)?;
            }
        }
        self.save_epoch_record_locked(record)
    }

    /// Commit an ordinary (non-Recovery) epoch only if its expected accepted
    /// predecessor still matches and neither a local vote nor a staged
    /// recovery certificate fences it. The caller's transition/transfer and
    /// checkpoint authorization remains mandatory.
    pub fn publish_non_recovery_epoch_at(
        &self,
        expected: Option<&EpochRecordV1>,
        record: &EpochRecordV1,
    ) -> Result<(), StorageError> {
        let world = record.world_id;
        let _guard = self.lock_world_transaction(world)?;
        record.validate_semantics()?;
        if record.mode == EpochMode::Recovery {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let accepted = match self.load_epoch_record(world) {
            Ok(epoch) => Some(epoch),
            Err(StorageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if accepted.as_ref() != expected {
            return Err(StorageError::WorldMetadataMismatch);
        }
        swarm_core::verify_signature(
            record.authority_peer_id,
            record.authority_public_key,
            &record.signing_bytes()?,
            &record.signature,
        )
        .map_err(|_| StorageError::WorldMetadataMismatch)?;
        if let Some(previous) = expected {
            if previous == record {
                return confirm_existing_exact(
                    &self.control_path(world, "epoch.postcard"),
                    &postcard::to_allocvec(record)?,
                );
            }
            swarm_core::verify_signature(
                previous.authority_peer_id,
                previous.authority_public_key,
                &previous.signing_bytes()?,
                &previous.signature,
            )
            .map_err(|_| StorageError::WorldMetadataMismatch)?;
            if previous.world_id != world
                || Some(record.epoch_number) != previous.epoch_number.checked_add(1)
                || Some(record.fencing_token) != previous.fencing_token.checked_add(1)
                || record.previous_epoch_hash != Some(previous.record_hash()?)
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        self.ensure_recovery_evidence_superseded_locked(world)?;
        self.save_epoch_record_locked(record)
    }

    pub(crate) fn save_epoch_record_locked(&self, record: &EpochRecordV1) -> Result<(), StorageError> {
        record.validate_semantics()?;
        let path = self.control_path(record.world_id, "epoch.postcard");
        if self.first_contact_replay_pinned_locked(record.world_id)? {
            // Only the dedicated verified publication transaction can
            // install a first-contact epoch over a pinned envelope.
            return Err(StorageError::WorldMetadataMismatch);
        }
        if canonical_file_exists(&path)? {
            let existing = self.load_epoch_record(record.world_id)?;
            let existing_generation = (existing.epoch_number, existing.fencing_token);
            let requested_generation = (record.epoch_number, record.fencing_token);
            if requested_generation < existing_generation {
                return Err(StorageError::WorldMetadataMismatch);
            }
            if requested_generation == existing_generation {
                if existing == *record {
                    return confirm_existing_exact(&path, &postcard::to_allocvec(record)?);
                }
                return Err(StorageError::WorldMetadataMismatch);
            }
            self.ensure_no_device_retirement_locked(record.world_id)?;
            // Preserve only the previously accepted record, never a proposed
            // successor whose canonical publication might still fail. A crash
            // after this archive but before publication cannot advance authority.
            self.archive_recovery_epoch_proof_locked(&existing)?;
            self.archive_history_locked(
                existing.world_id,
                &format!("epoch-{}.postcard", existing.record_hash()?),
                &postcard::to_allocvec(&existing)?,
            )?;
        }
        let bytes = postcard::to_allocvec(record)?;
        durable_atomic_write(&path, &bytes)
    }

    pub fn load_epoch_record(&self, world: WorldId) -> Result<EpochRecordV1, StorageError> {
        self.ensure_stale_publication_clear(world)?;
        let path = self.control_path(world, "epoch.postcard");
        let bytes = read_canonical_file(&path)?;
        let record: EpochRecordV1 = postcard::from_bytes(&bytes)?;
        if record.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        record.validate_semantics()?;
        // Retain the existing fail-closed marker type check even for worlds
        // whose epoch has already advanced past first contact.
        canonical_file_exists(&self.control_path(world, FIRST_CONTACT_PUBLICATION))?;
        self.confirm_epoch_visibility(world, &bytes)?;
        self.ensure_stale_publication_clear(world)?;
        Ok(record)
    }

    /// An ordinary or first-contact epoch rename can make the new bytes
    /// visible before its synchronization succeeds. Confirm the exact
    /// current record before a normal read can expose it. Never reinstall a
    /// historical target to confirm an advanced world.
    /// Cache only successful barriers for exact bytes, not authority validity.
    fn confirm_epoch_visibility(&self, world: WorldId, bytes: &[u8]) -> Result<(), StorageError> {
        let digest = Hash32(*blake3::hash(bytes).as_bytes());
        if self.epoch_confirmed(world, digest) {
            return Ok(());
        }
        confirm_existing_exact(&self.control_path(world, "epoch.postcard"), bytes)?;
        self.remember_epoch_confirmation(world, digest);
        Ok(())
    }

    /// Read exact persisted history, not a live authority grant. The caller
    /// must independently verify signatures, ancestry and transition evidence.
    pub fn load_epoch_by_hash(&self, world: WorldId, hash: Hash32) -> Result<EpochRecordV1, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.load_epoch_by_hash_locked(world, hash)
    }

    pub(crate) fn load_epoch_by_hash_locked(
        &self,
        world: WorldId,
        hash: Hash32,
    ) -> Result<EpochRecordV1, StorageError> {
        let name = format!("epoch-{hash}.postcard");
        let record: EpochRecordV1 = match self.read_history_locked(world, &name)? {
            Some(bytes) => postcard::from_bytes(&bytes)?,
            None => self.load_epoch_record(world)?,
        };
        record.validate_semantics()?;
        if record.world_id != world || record.record_hash()? != hash {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(record)
    }

    pub fn reserve_recovery(&self, reservation: &AuthorityLeaseGrantV1) -> Result<bool, StorageError> {
        let _guard = self.lock_world_transaction(reservation.world_id)?;
        reservation.validate_semantics()?;
        self.reserve_recovery_locked(reservation)
    }

    pub fn save_recovery_reservation(&self, reservation: &AuthorityLeaseGrantV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(reservation.world_id)?;
        reservation.validate_semantics()?;
        if self.reserve_recovery_locked(reservation)? {
            Ok(())
        } else {
            Err(StorageError::WorldMetadataMismatch)
        }
    }

    fn reserve_recovery_locked(&self, reservation: &AuthorityLeaseGrantV1) -> Result<bool, StorageError> {
        let path = self.control_path(reservation.world_id, "recovery-reservation.postcard");
        if canonical_file_exists(&path)? {
            let existing = self.load_recovery_reservation(reservation.world_id)?;
            let existing_generation = (existing.epoch, existing.fencing_token);
            let requested_generation = (reservation.epoch, reservation.fencing_token);
            if requested_generation < existing_generation {
                return Ok(false);
            }
            if requested_generation == existing_generation {
                if existing.authority_peer_id != reservation.authority_peer_id
                    || existing.authority_public_key != reservation.authority_public_key
                {
                    return Ok(false);
                }
                // Same-authority renewal keeps the stored reservation, not
                // the new request's nonce or signature. Confirm those exact
                // retained bytes before acknowledging the reservation.
                confirm_existing_exact(&path, &postcard::to_allocvec(&existing)?)?;
                return Ok(true);
            }
        }
        self.ensure_no_device_retirement_locked(reservation.world_id)?;
        let bytes = postcard::to_allocvec(reservation)?;
        durable_atomic_write(&path, &bytes)?;
        Ok(true)
    }

    pub fn load_recovery_reservation(&self, world: WorldId) -> Result<AuthorityLeaseGrantV1, StorageError> {
        let path = self.control_path(world, "recovery-reservation.postcard");
        let bytes = read_canonical_file(&path)?;
        let reservation: AuthorityLeaseGrantV1 = postcard::from_bytes(&bytes)?;
        if reservation.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        reservation.validate_semantics()?;
        // These control records may be removed and recreated with identical
        // bytes. Do not reuse an earlier process-local durability result.
        confirm_existing_exact(&path, &bytes)?;
        Ok(reservation)
    }

    /// A lease publication must not cross a durable authority transition on
    /// this device. Hold the existing world transaction lock across the final
    /// compare-and-swap and the short external publication operation.
    ///
    /// The callback must not call any storage method that acquires the world
    /// transaction lock, wait for a remote peer, or grant authority from these
    /// checks alone. The caller still supplies fresh authenticated quorum
    /// evidence, current hosting consent and local identity. This is a local
    /// serialization boundary, not proof of remote process termination.
    pub fn with_current_lease_publication<T, E>(
        &self,
        expected: &EpochRecordV1,
        membership: &MembershipRecordV1,
        descriptor: &WorldDescriptorV1,
        publish: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<StorageError>,
    {
        let _guard = self.lock_world_transaction(expected.world_id)?;
        self.validate_lease_roster_locked(expected, membership, descriptor)?;
        if expected.mode == EpochMode::Solo
            || membership.epoch != expected.epoch_number
            || membership.authority_peer_id != expected.authority_peer_id
            || membership.authority_public_key != expected.authority_public_key
        {
            return Err(StorageError::WorldMetadataMismatch.into());
        }
        self.validate_lease_controls_locked(expected)?;
        publish()
    }

    /// Serialize a voter's acknowledgement with its durable decision state.
    /// A replica may have accepted a certified successor before its new
    /// membership record arrives. Permit that exact predecessor roster only
    /// for acknowledgement, never for publishing a local runtime permit.
    /// The callback must only enqueue the authenticated response and update
    /// the caller's monotonic lease observation; it must not reacquire a
    /// storage lock or wait for the remote peer.
    pub fn with_current_lease_acceptance<T, E>(
        &self,
        expected: &EpochRecordV1,
        membership: &MembershipRecordV1,
        descriptor: &WorldDescriptorV1,
        local: &swarm_core::PeerIdentity,
        accept: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<StorageError>,
    {
        let world = expected.world_id;
        let _guard = self.lock_world_transaction(world)?;
        let invalid = || StorageError::WorldMetadataMismatch;
        self.validate_lease_roster_locked(expected, membership, descriptor)?;
        if local.peer_id() == expected.authority_peer_id
            || !membership.members.iter().any(|member| {
                !member.banned && member.peer_id == local.peer_id() && member.public_key == local.public_key()
            })
        {
            return Err(invalid().into());
        }
        if membership.epoch == expected.epoch_number {
            if membership.authority_peer_id != expected.authority_peer_id
                || membership.authority_public_key != expected.authority_public_key
            {
                return Err(invalid().into());
            }
        } else {
            let predecessor =
                self.load_epoch_by_hash_locked(world, expected.previous_epoch_hash.ok_or_else(invalid)?)?;
            swarm_core::verify_signature(
                predecessor.authority_peer_id,
                predecessor.authority_public_key,
                &predecessor.signing_bytes().map_err(StorageError::from)?,
                &predecessor.signature,
            )
            .map_err(|_| invalid())?;
            if predecessor.epoch_number.checked_add(1) != Some(expected.epoch_number)
                || predecessor.fencing_token.checked_add(1) != Some(expected.fencing_token)
                || membership.epoch != predecessor.epoch_number
                || membership.authority_peer_id != predecessor.authority_peer_id
                || membership.authority_public_key != predecessor.authority_public_key
            {
                return Err(invalid().into());
            }
            if expected.mode == EpochMode::Recovery {
                let certificate = self.load_recovery_certificate(world)?;
                if !crate::recovery_v2::matches_recovery_epoch(&certificate, expected)
                    || certificate.ballot.base_epoch != predecessor.epoch_number
                    || certificate.ballot.base_fencing_token != predecessor.fencing_token
                {
                    return Err(invalid().into());
                }
                crate::recovery_v2::validate_certificate_voters(&certificate, membership)?;
            } else if expected.authority_peer_id != predecessor.authority_peer_id {
                let transfer = self.load_transfer_record(world)?;
                swarm_core::verify_transfer_signature(&transfer).map_err(|_| invalid())?;
                if transfer.phase != TransferPhase::Committed
                    || transfer.from_peer_id != predecessor.authority_peer_id
                    || transfer.to_peer_id != expected.authority_peer_id
                    || transfer.signer_peer_id != predecessor.authority_peer_id
                    || transfer.signer_public_key != predecessor.authority_public_key
                    || transfer.next_epoch != expected.epoch_number
                    || transfer.next_fencing_token != expected.fencing_token
                    || expected.mode != EpochMode::Quorum
                {
                    return Err(invalid().into());
                }
            } else if expected.authority_public_key != predecessor.authority_public_key {
                return Err(invalid().into());
            }
        }
        self.validate_lease_controls_locked(expected)?;
        accept()
    }

    fn validate_lease_roster_locked(
        &self,
        expected: &EpochRecordV1,
        membership: &MembershipRecordV1,
        descriptor: &WorldDescriptorV1,
    ) -> Result<(), StorageError> {
        let world = expected.world_id;
        let invalid = || StorageError::WorldMetadataMismatch;
        if self.load_epoch_record(world)? != *expected
            || self.load_membership_record(world)? != *membership
            || self.load_world_descriptor(world)? != *descriptor
            || membership.world_id != world
            || membership.members != descriptor.members
            || !membership.members.iter().any(|member| {
                member.peer_id == expected.authority_peer_id
                    && member.public_key == expected.authority_public_key
                    && member.authority_eligible
                    && !member.banned
            })
            || self.first_contact_publication_started(world)?
        {
            return Err(invalid());
        }
        swarm_core::verify_signature(
            expected.authority_peer_id,
            expected.authority_public_key,
            &expected.signing_bytes()?,
            &expected.signature,
        )
        .map_err(|_| invalid())?;
        swarm_core::verify_membership_signature(membership).map_err(|_| invalid())?;
        Ok(())
    }

    fn validate_lease_controls_locked(&self, expected: &EpochRecordV1) -> Result<(), StorageError> {
        let world = expected.world_id;
        let invalid = || StorageError::WorldMetadataMismatch;
        self.ensure_recovery_evidence_superseded_locked(world)?;
        if canonical_file_exists(&self.control_path(world, "membership-promise.postcard"))?
            || canonical_file_exists(&self.control_path(world, "sleep.postcard"))?
        {
            return Err(invalid());
        }
        match self.load_transfer_record(world) {
            Ok(record) => {
                swarm_core::verify_transfer_signature(&record).map_err(|_| invalid())?;
                // No checkpoint scan under this lock: an unfinished or
                // inconsistent transfer always denies lease publication.
                let completed = record.from_peer_id != record.to_peer_id
                    && record.phase == TransferPhase::Committed
                    && ((expected.epoch_number > record.next_epoch
                        && expected.fencing_token > record.next_fencing_token)
                        || (expected.epoch_number == record.next_epoch
                            && expected.fencing_token == record.next_fencing_token
                            && expected.authority_peer_id == record.to_peer_id
                            && expected.mode == EpochMode::Quorum
                            && expected.previous_epoch_hash.is_some()));
                if !completed {
                    return Err(invalid());
                }
            }
            Err(StorageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.lease_recovery_reservation_locked(expected)?;
        // All cooperating control writers hold this world lock. A missing
        // fence can be the visible result of an interrupted unlink, so
        // confirm the namespace before authorizing the lease callback.
        self.confirm_control_namespace_locked(world)
    }

    fn confirm_control_namespace_locked(&self, world: WorldId) -> Result<(), StorageError> {
        let directory = self.world_dir(world);
        sync_parent(&directory.join("metadata"))?;
        sync_parent(&directory)
    }

    fn lease_recovery_reservation_locked(
        &self,
        expected: &EpochRecordV1,
    ) -> Result<Option<AuthorityLeaseGrantV1>, StorageError> {
        let invalid = || StorageError::WorldMetadataMismatch;
        let reservation = match self.load_recovery_reservation(expected.world_id) {
            Ok(reservation) => reservation,
            Err(StorageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        swarm_core::verify_lease_signature(&reservation).map_err(|_| invalid())?;
        let path = self.control_path(expected.world_id, "recovery-reservation.postcard");
        if read_canonical_file(&path)? != postcard::to_allocvec(&reservation)?
            || reservation.epoch > expected.epoch_number
            || reservation.fencing_token > expected.fencing_token
            || ((reservation.epoch == expected.epoch_number || reservation.fencing_token == expected.fencing_token)
                && (reservation.epoch != expected.epoch_number
                    || reservation.fencing_token != expected.fencing_token
                    || reservation.authority_peer_id != expected.authority_peer_id
                    || reservation.authority_public_key != expected.authority_public_key))
        {
            return Err(invalid());
        }
        Ok(Some(reservation))
    }

    /// Retire only signed reservation evidence superseded by (or exactly
    /// matching) the actual accepted generation. Never erase a future
    /// reservation written after an earlier lease tick's observation.
    pub fn clear_recovery_reservation_at(&self, expected: &EpochRecordV1) -> Result<bool, StorageError> {
        let world = expected.world_id;
        let _guard = self.lock_world_transaction(world)?;
        if self.load_epoch_record(world)? != *expected {
            return Err(StorageError::WorldMetadataMismatch);
        }
        swarm_core::verify_signature(
            expected.authority_peer_id,
            expected.authority_public_key,
            &expected.signing_bytes()?,
            &expected.signature,
        )
        .map_err(|_| StorageError::WorldMetadataMismatch)?;
        self.ensure_recovery_evidence_superseded_locked(world)?;
        let Some(reservation) = self.lease_recovery_reservation_locked(expected)? else {
            self.confirm_control_namespace_locked(world)?;
            return Ok(false);
        };
        let bytes = postcard::to_allocvec(&reservation)?;
        let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-reservation/archive/v1\0", &bytes);
        self.archive_history_locked(world, &format!("recovery-reservation-{hash}.postcard"), &bytes)?;
        durable_remove(&self.control_path(world, "recovery-reservation.postcard"))?;
        self.confirm_control_namespace_locked(world)?;
        Ok(true)
    }

    pub fn clear_recovery_reservation(&self, world: WorldId) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        durable_remove(&self.control_path(world, "recovery-reservation.postcard"))?;
        self.confirm_control_namespace_locked(world)
    }

    pub fn save_transfer_record(&self, transfer: &AuthorityTransferV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(transfer.world_id)?;
        transfer.validate_semantics()?;
        let path = self.control_path(transfer.world_id, "transfer.postcard");
        // An existing canonical transfer may be at a later protocol phase.
        // Never replace it if corruption makes its phase/generation unreadable.
        if canonical_file_exists(&path)? {
            let existing = self.load_transfer_record(transfer.world_id)?;
            if existing == *transfer {
                return confirm_existing_exact(&path, &postcard::to_allocvec(transfer)?);
            }
            self.ensure_recovery_evidence_superseded_locked(transfer.world_id)?;
            self.archive_history_locked(
                existing.world_id,
                &transfer_history_name(&existing, existing.phase),
                &postcard::to_allocvec(&existing)?,
            )?;
        }
        self.ensure_recovery_evidence_superseded_locked(transfer.world_id)?;
        self.ensure_no_device_retirement_locked(transfer.world_id)?;
        let bytes = postcard::to_allocvec(transfer)?;
        durable_atomic_write(&path, &bytes)
    }

    pub fn load_transfer_record(&self, world: WorldId) -> Result<AuthorityTransferV1, StorageError> {
        let path = self.control_path(world, "transfer.postcard");
        let bytes = read_canonical_file(&path)?;
        let record: AuthorityTransferV1 = postcard::from_bytes(&bytes)?;
        if record.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        record.validate_semantics()?;
        confirm_existing_exact(&path, &bytes)?;
        Ok(record)
    }

    /// Locate a specific persisted phase of the same signed transfer, even
    /// after a later transfer replaces the live control record. Historical
    /// phases do not bypass the live source/witness/target delivery protocol.
    pub fn load_transfer_phase(
        &self,
        transcript: &AuthorityTransferV1,
        phase: TransferPhase,
    ) -> Result<AuthorityTransferV1, StorageError> {
        let world = transcript.world_id;
        let _guard = self.lock_world_transaction(world)?;
        let name = transfer_history_name(transcript, phase);
        let record: AuthorityTransferV1 = match self.read_history_locked(world, &name)? {
            Some(bytes) => postcard::from_bytes(&bytes)?,
            None => self.load_transfer_record(world)?,
        };
        record.validate_semantics()?;
        if record.world_id != world || record.phase != phase || transfer_history_name(&record, phase) != name {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(record)
    }

    pub fn save_sleep_record(&self, record: &SleepRecordV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(record.world_id)?;
        record.validate_semantics()?;
        let path = self.control_path(record.world_id, "sleep.postcard");
        if canonical_file_exists(&path)? {
            let existing = self.load_sleep_record(record.world_id)?;
            if existing == *record {
                return confirm_existing_exact(&path, &postcard::to_allocvec(record)?);
            }
            self.ensure_recovery_evidence_superseded_locked(record.world_id)?;
            self.archive_sleep_locked(&existing)?;
        }
        self.ensure_recovery_evidence_superseded_locked(record.world_id)?;
        durable_atomic_write(&path, &postcard::to_allocvec(record)?)
    }

    pub fn load_sleep_record(&self, world: WorldId) -> Result<SleepRecordV1, StorageError> {
        let path = self.control_path(world, "sleep.postcard");
        let bytes = read_canonical_file(&path)?;
        let record: SleepRecordV1 = postcard::from_bytes(&bytes)?;
        if record.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        record.validate_semantics()?;
        confirm_existing_exact(&path, &bytes)?;
        Ok(record)
    }

    pub fn clear_sleep_record(&self, world: WorldId) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.ensure_no_device_retirement_locked(world)?;
        self.ensure_recovery_evidence_superseded_locked(world)?;
        let path = self.control_path(world, "sleep.postcard");
        if canonical_file_exists(&path)? {
            self.archive_sleep_locked(&self.load_sleep_record(world)?)?;
        }
        durable_remove(&path)?;
        self.confirm_control_namespace_locked(world)
    }

    /// A recovery retry may finish consuming its predecessor's sleep boundary,
    /// but must never remove a subsequent sleep record or act on a newer epoch.
    pub fn clear_sleep_record_if_exact(
        &self,
        epoch: &EpochRecordV1,
        expected: &SleepRecordV1,
    ) -> Result<bool, StorageError> {
        let world = epoch.world_id;
        let _guard = self.lock_world_transaction(world)?;
        let path = self.control_path(world, "sleep.postcard");
        if self.load_epoch_record(world)? != *epoch {
            return Ok(false);
        }
        if !canonical_file_exists(&path)? {
            self.confirm_control_namespace_locked(world)?;
            return Ok(false);
        }
        if self.load_sleep_record(world)? != *expected {
            return Ok(false);
        }
        self.ensure_no_device_retirement_locked(world)?;
        self.archive_sleep_locked(expected)?;
        durable_remove(&path)?;
        self.confirm_control_namespace_locked(world)?;
        Ok(true)
    }

    pub(crate) fn archive_sleep_locked(&self, record: &SleepRecordV1) -> Result<(), StorageError> {
        self.archive_history_locked(
            record.world_id,
            &sleep_history_name(record.epoch, record.fencing_token, record.latest_snapshot_hash),
            &postcard::to_allocvec(record)?,
        )
    }

    pub fn load_sleep_boundary(
        &self,
        epoch: &EpochRecordV1,
        checkpoint: Hash32,
    ) -> Result<SleepRecordV1, StorageError> {
        let world = epoch.world_id;
        let _guard = self.lock_world_transaction(world)?;
        let name = sleep_history_name(epoch.epoch_number, epoch.fencing_token, checkpoint);
        let record: SleepRecordV1 = match self.read_history_locked(world, &name)? {
            Some(bytes) => postcard::from_bytes(&bytes)?,
            None => self.load_sleep_record(world)?,
        };
        record.validate_semantics()?;
        if record.world_id != world
            || record.epoch != epoch.epoch_number
            || record.fencing_token != epoch.fencing_token
            || record.authority_peer_id != epoch.authority_peer_id
            || record.authority_public_key != epoch.authority_public_key
            || record.latest_snapshot_hash != checkpoint
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(record)
    }

    /// Serialize immutable historical publication with the existing world
    /// transaction lock. Archive files are never inputs to live control reads.
    pub(crate) fn archive_history_locked(&self, world: WorldId, name: &str, bytes: &[u8]) -> Result<(), StorageError> {
        durable_write_exact_or_absent(&self.history_path(world, name)?, bytes)
    }

    pub(crate) fn read_history_locked(&self, world: WorldId, name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let path = self.history_path(world, name)?;
        if !canonical_file_exists(&path)? {
            return Ok(None);
        }
        Ok(Some(read_canonical_file(&path)?))
    }

    /// Capture a fully synchronized, already accepted local generation.
    /// Partially promoted or corrupt control state is not a replay anchor.
    pub fn stale_replay_anchor(&self, world: WorldId) -> Result<StaleReplayAnchorV1, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.stale_replay_anchor_locked(world)
    }

    pub(crate) fn stale_replay_anchor_locked(&self, world: WorldId) -> Result<StaleReplayAnchorV1, StorageError> {
        let epoch = self.load_epoch_record(world)?;
        let membership = self.load_membership_record(world)?;
        let config = self.load_world_config(world)?;
        let descriptor = self.load_world_descriptor(world)?;
        let head =
            self.load_or_initialize_canonical_head_locked(world)?.head.ok_or(StorageError::WorldMetadataMismatch)?;
        if epoch.mode == EpochMode::Solo
            || epoch.epoch_number == 0
            || head.epoch != epoch.epoch_number
            || membership.epoch != epoch.epoch_number
            || membership.authority_peer_id != epoch.authority_peer_id
            || membership.authority_public_key != epoch.authority_public_key
            || config.authority_peer_id != epoch.authority_peer_id
            || config.authority_public_key != epoch.authority_public_key
            || descriptor.members != membership.members
            || config.compatibility_fingerprint()? != descriptor.compatibility_fingerprint
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(StaleReplayAnchorV1 { epoch, membership, config, descriptor, head })
    }

    /// Pin an independently verified successor envelope for a stale replica.
    /// This file is intentionally separate from first-contact replay and
    /// never used by live admission. No canonical record is replaced here.
    /// The caller must verify signatures, transition proofs and all local
    /// retained manifests before calling this compare-and-swap operation.
    pub fn stage_stale_replay_proof(
        &self,
        anchor: &StaleReplayAnchorV1,
        proof: &HistoricalReplayProofV1,
    ) -> Result<(), StorageError> {
        let world = anchor.epoch.world_id;
        let _guard = self.lock_world_transaction(world)?;
        if self.stale_replay_anchor_locked(world)? != *anchor
            || !anchor.is_extended_by(proof)
            || proof.genesis != self.load_world(world)?.genesis
            || postcard::to_allocvec(proof)?.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let path = self.control_path(world, STALE_REPLAY_PROOF);
        if canonical_file_exists(&path)? {
            let previous: StagedStaleReplayV1 = postcard::from_bytes(&read_canonical_file(&path)?)?;
            // Even if ordinary synchronization advanced the anchor, do not
            // replace a pinned proof with an incompatible branch. A replay
            // conflict must be explicitly resolved, not silently discarded.
            if !proof.extends_replay_history(&previous.proof) {
                return Err(StorageError::WorldMetadataMismatch);
            }
            if previous.anchor == *anchor && previous.proof == *proof {
                return durable_write_exact_or_absent(&path, &postcard::to_allocvec(&previous)?);
            }
            // A moving checkpoint head alone is not a retargeting event.
            // Freeze data replay until a certified membership change makes
            // the old target obsolete; otherwise a busy host can starve it.
            if previous.anchor == *anchor
                && proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?.sequence
                    <= previous.proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?.sequence
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        let staged = StagedStaleReplayV1 { anchor: anchor.clone(), proof: proof.clone() };
        durable_atomic_write(&path, &postcard::to_allocvec(&staged)?)
    }

    pub fn crash_retirement_pending(&self, world: WorldId) -> Result<bool, StorageError> {
        canonical_file_exists(&self.control_path(world, CRASH_RETIREMENT_REPLAY))
    }

    /// Install a data-only replay fence after the application verifies the
    /// complete signed successor history and excludes any local JVM. One
    /// durable file both pins the exact envelope and denies ordinary canonical
    /// operations, including after restart. Never publish an epoch here.
    pub fn stage_verified_crash_retirement_replay(
        &self,
        anchor: &StaleReplayAnchorV1,
        proof: &HistoricalReplayProofV1,
    ) -> Result<(), StorageError> {
        let world = anchor.epoch.world_id;
        let _guard = self.lock_world_transaction_for_stale_download(world)?;
        self.ensure_no_device_retirement_locked(world)?;
        if !crash_retirement_history_matches(anchor, proof)
            || proof.genesis != self.load_world(world)?.genesis
            || postcard::to_allocvec(proof)?.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let retiring = self.crash_retirement_pending(world)?;
        if retiring {
            self.validate_frozen_stale_anchor_locked(anchor)?;
        } else if self.stale_replay_anchor_locked(world)? != *anchor {
            return Err(StorageError::WorldMetadataMismatch);
        }
        if let Some((previous_anchor, previous)) = self.read_pinned_stale_replay(world)? {
            if !proof.extends_replay_history(&previous) || (retiring && previous_anchor != *anchor) {
                return Err(StorageError::WorldMetadataMismatch);
            }
            if retiring {
                if previous == *proof {
                    return self.confirm_pinned_stale_replay_locked(anchor, proof);
                }
                if proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?.sequence
                    <= previous.membership.last().ok_or(StorageError::WorldMetadataMismatch)?.sequence
                {
                    return Err(StorageError::WorldMetadataMismatch);
                }
            }
        }
        let staged = StagedStaleReplayV1 { anchor: anchor.clone(), proof: proof.clone() };
        durable_atomic_write(&self.control_path(world, CRASH_RETIREMENT_REPLAY), &postcard::to_allocvec(&staged)?)
    }

    /// Read only the old, frozen canonical boundary. Do not invoke ordinary
    /// control APIs while the retirement marker is present or initialize a
    /// missing head to make a corrupt retirement appear valid.
    fn validate_frozen_stale_anchor_locked(&self, anchor: &StaleReplayAnchorV1) -> Result<(), StorageError> {
        let world = anchor.epoch.world_id;
        for (name, expected) in [
            ("epoch.postcard", postcard::to_allocvec(&anchor.epoch)?),
            ("membership.postcard", postcard::to_allocvec(&anchor.membership)?),
            ("world-config.postcard", postcard::to_allocvec(&anchor.config)?),
            (
                "canonical-snapshot-head.postcard",
                postcard::to_allocvec(&CanonicalSnapshotHeadV1 { world_id: world, head: Some(anchor.head) })?,
            ),
        ] {
            if read_canonical_file(&self.control_path(world, name))? != expected {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        let descriptor: WorldDescriptorV1 =
            serde_json::from_slice(&read_canonical_file(&self.control_path(world, "descriptor.json"))?)?;
        if descriptor != anchor.descriptor
            || canonical_file_exists(&self.control_path(world, "snapshot-commit.intent.postcard"))?
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(())
    }

    /// Preserve the pinned envelope under its ordinary historical name before
    /// removing the retirement fence. The separate publication intent remains
    /// present throughout, including on a crash between these two operations.
    pub(crate) fn finish_crash_retirement_replay_locked(
        &self,
        anchor: &StaleReplayAnchorV1,
        proof: &HistoricalReplayProofV1,
    ) -> Result<(), StorageError> {
        let world = anchor.epoch.world_id;
        if self.crash_retirement_pending(world)? {
            if self.read_pinned_stale_replay(world)?.as_ref() != Some(&(anchor.clone(), proof.clone()))
                || !crash_retirement_history_matches(anchor, proof)
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
            let staged = StagedStaleReplayV1 { anchor: anchor.clone(), proof: proof.clone() };
            durable_atomic_write(&self.control_path(world, STALE_REPLAY_PROOF), &postcard::to_allocvec(&staged)?)?;
            durable_remove(&self.control_path(world, CRASH_RETIREMENT_REPLAY))?;
        }
        Ok(())
    }

    pub fn load_staged_stale_replay_proof(
        &self,
        world: WorldId,
    ) -> Result<Option<(StaleReplayAnchorV1, HistoricalReplayProofV1)>, StorageError> {
        let _guard = self.lock_world_transaction_for_stale_download(world)?;
        self.load_staged_stale_replay_proof_locked(world)
    }

    pub(crate) fn load_staged_stale_replay_proof_locked(
        &self,
        world: WorldId,
    ) -> Result<Option<(StaleReplayAnchorV1, HistoricalReplayProofV1)>, StorageError> {
        let Some((anchor, proof)) = self.read_pinned_stale_replay(world)? else {
            return Ok(None);
        };
        if self.crash_retirement_pending(world)? {
            self.validate_frozen_stale_anchor_locked(&anchor)?;
            if !crash_retirement_history_matches(&anchor, &proof) {
                return Err(StorageError::WorldMetadataMismatch);
            }
        } else if self.stale_replay_anchor_locked(world)? != anchor {
            // The candidate is no longer bound to the current control
            // state. It remains historical evidence but cannot be resumed.
            return Ok(None);
        }
        Ok(Some((anchor, proof)))
    }

    /// A visible pinned envelope may be the result of a successful rename
    /// followed by a failed sync. Before publication, confirm the exact
    /// existing envelope under the same world lock, including its namespace.
    /// Never restore a missing retirement or replay record from memory.
    pub(crate) fn confirm_pinned_stale_replay_locked(
        &self,
        anchor: &StaleReplayAnchorV1,
        proof: &HistoricalReplayProofV1,
    ) -> Result<(), StorageError> {
        let world = anchor.epoch.world_id;
        if self.read_pinned_stale_replay(world)?.as_ref() != Some(&(anchor.clone(), proof.clone())) {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let name = if self.crash_retirement_pending(world)? { CRASH_RETIREMENT_REPLAY } else { STALE_REPLAY_PROOF };
        let staged = StagedStaleReplayV1 { anchor: anchor.clone(), proof: proof.clone() };
        durable_write_exact_or_absent(&self.control_path(world, name), &postcard::to_allocvec(&staged)?)
    }

    pub(crate) fn read_pinned_stale_replay(
        &self,
        world: WorldId,
    ) -> Result<Option<(StaleReplayAnchorV1, HistoricalReplayProofV1)>, StorageError> {
        let retiring = self.crash_retirement_pending(world)?;
        let path = self.control_path(world, if retiring { CRASH_RETIREMENT_REPLAY } else { STALE_REPLAY_PROOF });
        if !canonical_file_exists(&path)? {
            return Ok(None);
        }
        let bytes = read_canonical_file(&path)?;
        let staged: StagedStaleReplayV1 = postcard::from_bytes(&bytes)?;
        if bytes != postcard::to_allocvec(&staged)?
            || (retiring && !crash_retirement_history_matches(&staged.anchor, &staged.proof))
            || staged.anchor.epoch.world_id != world
            || !staged.anchor.is_extended_by(&staged.proof)
            || postcard::to_allocvec(&staged.proof)?.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(Some((staged.anchor, staged.proof)))
    }

    /// Store a verified data-only envelope anchored to the original signed
    /// admission. A later authority may extend it, but not replace a
    /// checkpoint or any signed record in the pinned prefix.
    pub fn stage_historical_replay_proof(
        &self,
        world: WorldId,
        membership_hash: Hash32,
        encoded: &[u8],
    ) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        if encoded.is_empty()
            || encoded.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
            || canonical_file_exists(&self.control_path(world, "epoch.postcard"))?
            || canonical_file_exists(&self.control_path(world, FIRST_CONTACT_PUBLICATION))?
            || self.load_membership_record(world)?.record_hash()? != membership_hash
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let admission = self.load_membership_record(world)?;
        let descriptor = self.load_world_descriptor(world)?;
        let proof: HistoricalReplayProofV1 = postcard::from_bytes(encoded)?;
        if proof.world_id != world
            || proof.genesis != self.load_world(world)?.genesis
            || usize::try_from(admission.sequence).ok().and_then(|index| proof.membership.get(index))
                != Some(&admission)
            || descriptor.members != admission.members
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let target = proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?;
        if let Some(previous) = self.read_first_contact_replay_locked(world)? {
            if previous.admission != admission || previous.descriptor != descriptor {
                return Err(StorageError::WorldMetadataMismatch);
            }
            if previous.proof == proof {
                // The validated legacy envelope may not yet have a wrapped
                // record. Migrate it without replacing the legacy evidence.
                return durable_write_exact_or_absent(
                    &self.control_path(world, FIRST_CONTACT_REPLAY),
                    &postcard::to_allocvec(&previous)?,
                );
            }
            let previous_target = previous.proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?;
            // Freeze checkpoint-only growth. A strictly later certified
            // membership may retarget the replay, preserving all prior data.
            if target.sequence <= previous_target.sequence || !proof.extends_replay_history(&previous.proof) {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        // Check the exact retained prefix while holding the world lock;
        // a concurrent completed download cannot race a conflicting pin.
        let head = self.load_or_initialize_canonical_head_locked(world)?.head;
        self.validate_no_orphan_manifests_locked(world, head)?;
        let manifests = self.raw_snapshot_manifests(world)?;
        if manifests.len()
            != usize::try_from(head.map_or(0, |head| head.snapshot_number))
                .map_err(|_| StorageError::WorldMetadataMismatch)?
            || manifests.len() > proof.checkpoints.len()
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let mut prior = None;
        for (manifest, expected) in manifests.iter().zip(&proof.checkpoints) {
            if HistoricalCheckpointV1::from_manifest(manifest)? != *expected || manifest.previous_snapshot_hash != prior
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
            prior = Some(expected.manifest_hash);
        }
        let staged = FirstContactReplayV1 { admission, descriptor, proof };
        durable_atomic_write(&self.control_path(world, FIRST_CONTACT_REPLAY), &postcard::to_allocvec(&staged)?)
    }

    pub(crate) fn first_contact_replay_pinned_locked(&self, world: WorldId) -> Result<bool, StorageError> {
        if canonical_file_exists(&self.control_path(world, "epoch.postcard"))? {
            if canonical_file_exists(&self.control_path(world, FIRST_CONTACT_PUBLICATION))? {
                self.load_epoch_record(world)?;
            }
            return Ok(false);
        }
        if canonical_file_exists(&self.control_path(world, FIRST_CONTACT_REPLAY))?
            || canonical_file_exists(&self.control_path(world, FIRST_CONTACT_PUBLICATION))?
        {
            return Ok(true);
        }
        match self.load_membership_record(world) {
            Ok(membership) => canonical_file_exists(
                &self.control_path(world, &format!("pending-replay-{}.postcard", membership.record_hash()?)),
            ),
            Err(StorageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn first_contact_publication_started(&self, world: WorldId) -> Result<bool, StorageError> {
        let epoch_exists = canonical_file_exists(&self.control_path(world, "epoch.postcard"))?;
        if !canonical_file_exists(&self.control_path(world, FIRST_CONTACT_PUBLICATION))? {
            return Ok(false);
        }
        if epoch_exists {
            self.load_epoch_record(world)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub fn first_contact_replay_pinned(&self, world: WorldId) -> Result<bool, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.first_contact_replay_pinned_locked(world)
    }

    pub fn load_first_contact_replay(&self, world: WorldId) -> Result<Option<FirstContactReplayV1>, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.read_first_contact_replay_locked(world)
    }

    fn read_first_contact_replay_locked(&self, world: WorldId) -> Result<Option<FirstContactReplayV1>, StorageError> {
        if canonical_file_exists(&self.control_path(world, "epoch.postcard"))? {
            if canonical_file_exists(&self.control_path(world, FIRST_CONTACT_PUBLICATION))? {
                self.load_epoch_record(world)?;
            }
            return Ok(None);
        }
        let current = self.load_membership_record(world)?;
        let descriptor = self.load_world_descriptor(world)?;
        let path = self.control_path(world, FIRST_CONTACT_REPLAY);
        let marker = self.control_path(world, FIRST_CONTACT_PUBLICATION);
        let publishing = canonical_file_exists(&marker)?;
        let staged: FirstContactReplayV1 = if canonical_file_exists(&path)? {
            postcard::from_bytes(&read_canonical_file(&path)?)?
        } else {
            if publishing {
                return Err(StorageError::WorldMetadataMismatch);
            }
            // Migrate a pinned envelope from versions before retargeting.
            let legacy = self.control_path(world, &format!("pending-replay-{}.postcard", current.record_hash()?));
            if !canonical_file_exists(&legacy)? {
                return Ok(None);
            }
            let bytes = read_canonical_file(&legacy)?;
            if bytes.is_empty() || bytes.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES {
                return Err(StorageError::WorldMetadataMismatch);
            }
            FirstContactReplayV1 {
                admission: current.clone(),
                descriptor: descriptor.clone(),
                proof: postcard::from_bytes(&bytes)?,
            }
        };
        let proof = &staged.proof;
        let target = proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?;
        if proof.world_id != world
            || staged.admission.world_id != world
            || proof.genesis != self.load_world(world)?.genesis
            || staged.descriptor.world_id != world
            || staged.descriptor.members != staged.admission.members
            || usize::try_from(staged.admission.sequence).ok().and_then(|index| proof.membership.get(index))
                != Some(&staged.admission)
            || postcard::to_allocvec(proof)?.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
            || current != staged.admission && (!publishing || current != *target)
            || descriptor != staged.descriptor && (!publishing || descriptor != staged.target_descriptor()?)
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        if publishing && read_canonical_file(&marker)? != postcard::to_allocvec(&staged.commitment()?)? {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(Some(staged))
    }

    pub fn load_staged_historical_replay_proof(
        &self,
        world: WorldId,
        membership_hash: Hash32,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        if self.load_membership_record(world)?.record_hash()? != membership_hash {
            return Err(StorageError::WorldMetadataMismatch);
        }
        self.read_first_contact_replay_locked(world)?
            .map(|staged| postcard::to_allocvec(&staged.proof).map_err(StorageError::from))
            .transpose()
    }

    /// Publish an already cryptographically verified replay. The caller
    /// MUST independently verify the staged envelope and all manifest
    /// signatures before invoking this transaction. Storage repeats the
    /// exact durable membership/head/blob checks under GC then world lock.
    /// All historical artifacts are written immutably and the *only* live
    /// epoch write is the final operation. Partial writes are exact replay
    /// idempotent and never authorize an earlier generation.
    pub fn publish_verified_historical_replay(&self, proof: &HistoricalReplayProofV1) -> Result<(), StorageError> {
        let world = proof.world_id;
        let _gc_guard = self.lock_blob_gc_for_snapshot_commit(world)?;
        let _guard = self.lock_world_transaction(world)?;
        let epoch = proof.epochs.last().ok_or(StorageError::WorldMetadataMismatch)?;
        let membership = proof.membership.last().ok_or(StorageError::WorldMetadataMismatch)?;
        let config = proof.configs.last().ok_or(StorageError::WorldMetadataMismatch)?;
        let target = proof.checkpoints.last().ok_or(StorageError::WorldMetadataMismatch)?;
        let epoch_path = self.control_path(world, "epoch.postcard");
        let encoded = postcard::to_allocvec(proof)?;
        if canonical_file_exists(&epoch_path)? {
            return if self.load_epoch_record(world)? == *epoch
                && self.load_membership_record(world)? == *membership
                && self.load_world_descriptor(world)?.members == membership.members
            {
                // Where a first-contact intent exists, retries must also
                // match the exact retained envelope, not just its tip.
                let marker = self.control_path(world, FIRST_CONTACT_PUBLICATION);
                if canonical_file_exists(&marker)? {
                    let staged: FirstContactReplayV1 =
                        postcard::from_bytes(&read_canonical_file(&self.control_path(world, FIRST_CONTACT_REPLAY))?)?;
                    if staged.proof != *proof
                        || read_canonical_file(&marker)? != postcard::to_allocvec(&staged.commitment()?)?
                    {
                        return Err(StorageError::WorldMetadataMismatch);
                    }
                }
                // The final rename may have been visible even though its
                // directory synchronization failed. An exact retry must
                // confirm the commit marker, not merely read it back.
                durable_write_exact_or_absent(&epoch_path, &postcard::to_allocvec(epoch)?)
            } else {
                Err(StorageError::WorldMetadataMismatch)
            };
        }
        let staged = self.read_first_contact_replay_locked(world)?.ok_or(StorageError::WorldMetadataMismatch)?;
        if encoded.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
            || staged.proof != *proof
            || self.load_world(world)?.genesis != proof.genesis
            || epoch.world_id != world
            || membership.world_id != world
            || config.world_id != world
            || epoch.epoch_number != membership.epoch
            || epoch.epoch_number != target.epoch
            || epoch.authority_peer_id != membership.authority_peer_id
            || epoch.authority_public_key != membership.authority_public_key
            || epoch.authority_peer_id != config.authority_peer_id
            || epoch.authority_public_key != config.authority_public_key
            || epoch.mode == EpochMode::Solo
            || config.compatibility_fingerprint()? != staged.descriptor.compatibility_fingerprint
            || proof.transitions.len() != proof.epochs.len() - 1
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        // Never erase or overwrite an existing fencing decision, conflict
        // ledger, or newer membership/recovery promise to finish replay.
        for name in [
            "sleep.postcard",
            "transfer.postcard",
            "recovery-promise.postcard",
            "recovery-reservation.postcard",
            "membership-promise.postcard",
            "solo-branch.postcard",
            "recovery-certificate-pending.postcard",
            "pending-join.postcard",
            "pending-leave.postcard",
        ] {
            if canonical_file_exists(&self.control_path(world, name))? {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        if !self.list_solo_conflicts(world)?.is_empty() {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let certificate_path = self.control_path(world, "membership-certificate.postcard");
        if canonical_file_exists(&certificate_path)? {
            let existing = self.load_membership_certificate(world)?;
            // The canonical certificate slot is also durable evidence.
            // Never silently replace a conflicting or newer certificate.
            if !proof.membership_certificates.contains(&existing)
                || (existing.proposal.proposed.sequence > staged.admission.sequence
                    && (!self.first_contact_publication_started(world)?
                        || proof.membership_certificates.last() != Some(&existing)))
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        let head =
            self.load_or_initialize_canonical_head_locked(world)?.head.ok_or(StorageError::WorldMetadataMismatch)?;
        if head.snapshot_number != target.snapshot_number
            || head.sequence != target.sequence
            || head.epoch != target.epoch
            || head.manifest_hash != target.manifest_hash
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let manifests = self.raw_snapshot_manifests(world)?;
        if manifests.len() != proof.checkpoints.len() {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let mut previous = None;
        for (manifest, expected) in manifests.iter().zip(&proof.checkpoints) {
            if HistoricalCheckpointV1::from_manifest(manifest)? != *expected
                || manifest.previous_snapshot_hash != previous
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
            self.verify_snapshot_streaming(manifest)?;
            previous = Some(expected.manifest_hash);
        }
        // A stable record and exact commit marker survive a crash even if
        // the final membership replaces the admission before the epoch.
        // No retargeting is allowed after this boundary.
        durable_write_exact_or_absent(
            &self.control_path(world, FIRST_CONTACT_REPLAY),
            &postcard::to_allocvec(&staged)?,
        )?;
        durable_write_exact_or_absent(
            &self.control_path(world, FIRST_CONTACT_PUBLICATION),
            &postcard::to_allocvec(&staged.commitment()?)?,
        )?;
        for historical in &proof.epochs {
            self.archive_history_locked(
                world,
                &format!("epoch-{}.postcard", historical.record_hash()?),
                &postcard::to_allocvec(historical)?,
            )?;
        }
        for historical in &proof.configs {
            self.archive_history_locked(
                world,
                &format!("config-{}.postcard", historical.config_hash()?),
                &postcard::to_allocvec(historical)?,
            )?;
        }
        for historical in &proof.membership {
            self.archive_membership_locked(historical)?;
        }
        for certificate in &proof.membership_certificates {
            self.archive_membership_certificate_locked(certificate, &postcard::to_allocvec(certificate)?)?;
        }
        let mut final_recovery = None;
        for (index, transition) in proof.transitions.iter().enumerate() {
            match transition {
                HistoricalTransitionV1::Transfer { prepared, accepted, committed } => {
                    for phase in [prepared, accepted, committed] {
                        self.archive_history_locked(
                            world,
                            &transfer_history_name(phase, phase.phase),
                            &postcard::to_allocvec(phase.as_ref())?,
                        )?;
                    }
                }
                HistoricalTransitionV1::Recovery(certificate) => {
                    let successor = &proof.epochs[index + 1];
                    let bytes = postcard::to_allocvec(certificate.as_ref())?;
                    self.archive_history_locked(
                        world,
                        &format!("recovery-{}.postcard", successor.record_hash()?),
                        &bytes,
                    )?;
                    if successor == epoch {
                        final_recovery = Some(bytes);
                    }
                }
                HistoricalTransitionV1::SoleMemberWake(record) => self.archive_sleep_locked(record)?,
            }
        }
        let recovery_path = self.control_path(world, "recovery-certificate.postcard");
        if epoch.mode == EpochMode::Recovery {
            durable_write_exact_or_absent(&recovery_path, &final_recovery.ok_or(StorageError::WorldMetadataMismatch)?)?;
        } else if canonical_file_exists(&recovery_path)? {
            return Err(StorageError::WorldMetadataMismatch);
        }
        durable_write_exact_or_absent(
            &self.control_path(world, "world-config.postcard"),
            &postcard::to_allocvec(config)?,
        )?;
        if let Some(certificate) = proof.membership_certificates.last() {
            durable_atomic_write(
                &self.control_path(world, "membership-certificate.postcard"),
                &postcard::to_allocvec(certificate)?,
            )?;
        }
        durable_atomic_write(
            &self.control_path(world, "descriptor.json"),
            &serde_json::to_vec_pretty(&staged.target_descriptor()?)?,
        )?;
        durable_atomic_write(&self.control_path(world, "membership.postcard"), &postcard::to_allocvec(membership)?)?;
        // The epoch file is the commit marker. It is deliberately last.
        durable_write_exact_or_absent(&epoch_path, &postcard::to_allocvec(epoch)?)
    }

    fn history_path(&self, world: WorldId, name: &str) -> Result<PathBuf, StorageError> {
        let directory = self.control_path(world, "authority-history");
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(StorageError::SymlinkUnsupported(directory));
            }
            Ok(metadata) if !metadata.is_dir() => return Err(StorageError::WorldMetadataMismatch),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&directory, error)),
        }
        Ok(directory.join(name))
    }

    fn control_path(&self, world: WorldId, name: &str) -> PathBuf {
        self.world_dir(world).join("metadata").join(name)
    }
}

pub(crate) fn transfer_history_name(record: &AuthorityTransferV1, phase: TransferPhase) -> String {
    let phase = match phase {
        TransferPhase::Prepared => "prepared",
        TransferPhase::Accepted => "accepted",
        TransferPhase::Committed => "committed",
    };
    // Hash the immutable transition identity, not the phase's signer.
    let key = Hash32::from_domain_bytes(
        b"swarmcraft/transfer-history-key/v1\0",
        &[
            record.from_peer_id.0.as_slice(),
            record.to_peer_id.0.as_slice(),
            record.base_snapshot_hash.0.as_slice(),
            &record.next_epoch.to_le_bytes(),
            &record.next_fencing_token.to_le_bytes(),
        ]
        .concat(),
    );
    format!("transfer-{key}-{phase}.postcard")
}

fn sleep_history_name(epoch: u64, fence: u64, checkpoint: Hash32) -> String {
    format!("sleep-{epoch:020}-{fence:020}-{checkpoint}.postcard")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use swarm_protocol::{EpochMode, Hash32, PeerId, PROTOCOL_VERSION};

    fn reservation(world: WorldId, peer: u8, epoch: u64, fencing_token: u64) -> AuthorityLeaseGrantV1 {
        AuthorityLeaseGrantV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch,
            fencing_token,
            lease_duration_ms: 5_000,
            authority_peer_id: PeerId([peer; 32]),
            authority_public_key: [peer; 32],
            nonce: [3; 32],
            signature: vec![2; 64],
        }
    }

    fn epoch_record(world: WorldId, peer: u8, epoch: u64, fencing_token: u64) -> EpochRecordV1 {
        EpochRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch_number: epoch,
            previous_epoch_hash: None,
            base_state_hash: Hash32([9; 32]),
            authority_peer_id: PeerId([peer; 32]),
            authority_public_key: [peer; 32],
            mode: EpochMode::Quorum,
            fencing_token,
            reason: "test".into(),
            signature: vec![peer; 64],
        }
    }

    // Storage-level replay fixture with signed records and exact manifest
    // bytes. The application-level verifier remains independently required;
    // these tests exercise synchronization and CAS, not admission policy.
    fn replay_retry_fixture(
    ) -> (tempfile::TempDir, Storage, StaleReplayAnchorV1, HistoricalReplayProofV1, swarm_protocol::SnapshotManifestV1)
    {
        use crate::{SnapshotContext, WorldMetadataV1};
        use swarm_core::{protocol_v2::sign_world_config, PeerIdentity};
        use swarm_protocol::{
            AuthorityPolicyV1, MembershipPolicyV1, RecoveryBallotV1, RecoveryCertificateV1, RecoveryVoteV1,
            RuntimeCompatibilityManifestV1, WorldGenesisV1, WorldMemberV1, WorldPresentationV1, WorldVisibilityV1,
            STORAGE_SCHEMA_VERSION,
        };
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path().join("data")).unwrap();
        let alice = PeerIdentity::from_secret_bytes([41; 32]);
        let bob = PeerIdentity::from_secret_bytes([42; 32]);
        let compatibility = RuntimeCompatibilityManifestV1 {
            minecraft_version: "26.1.2".into(),
            loader_id: "fabric".into(),
            loader_version: "0.19.3".into(),
            swarmcraft_protocol_version: PROTOCOL_VERSION,
            fabric_adapter_version: "test".into(),
            required_server_mods: Vec::new(),
            required_client_mods: Vec::new(),
            datapacks: Vec::new(),
        };
        let mut members: Vec<_> = [&alice, &bob]
            .into_iter()
            .map(|peer| WorldMemberV1 {
                peer_id: peer.peer_id(),
                public_key: peer.public_key(),
                authority_eligible: true,
                banned: false,
            })
            .collect();
        members.sort_by_key(|member| member.peer_id);
        let genesis = WorldGenesisV1 {
            protocol_version: PROTOCOL_VERSION,
            minecraft_version: compatibility.minecraft_version.clone(),
            fabric_loader_version: compatibility.loader_version.clone(),
            compatibility_fingerprint: compatibility.fingerprint().unwrap(),
            creation_nonce: [31; 32],
            creator_public_key: alice.public_key(),
            initial_membership: members.iter().map(|member| member.peer_id).collect(),
        };
        let world = genesis.world_id().unwrap();
        store
            .create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: "replay-retry".into(),
                world_id: world,
                genesis: genesis.clone(),
            })
            .unwrap();
        let source = temp.path().join("save");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("level.dat"), b"canonical checkpoint").unwrap();
        let mut first_manifest = store
            .snapshot_directory(
                &source,
                SnapshotContext {
                    world,
                    snapshot_number: 1,
                    epoch: 1,
                    sequence: 1,
                    previous_snapshot_hash: None,
                    authority_peer_id: alice.peer_id(),
                    authority_public_key: alice.public_key(),
                },
            )
            .unwrap();
        alice.sign_snapshot(&mut first_manifest).unwrap();
        store.commit_snapshot(&first_manifest).unwrap();
        let mut first = EpochRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch_number: 1,
            fencing_token: 1,
            previous_epoch_hash: None,
            base_state_hash: first_manifest.state_root,
            authority_peer_id: alice.peer_id(),
            authority_public_key: alice.public_key(),
            mode: EpochMode::Quorum,
            reason: "genesis".into(),
            signature: Vec::new(),
        };
        first.signature = alice.sign(&first.signing_bytes().unwrap());
        store.save_epoch_record(&first).unwrap();
        let mut membership = MembershipRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 1,
            sequence: 0,
            previous_membership_hash: None,
            members: members.clone(),
            authority_peer_id: alice.peer_id(),
            authority_public_key: alice.public_key(),
            signature: Vec::new(),
        };
        alice.sign_membership(&mut membership).unwrap();
        store.save_membership_record(&membership).unwrap();
        let mut config = WorldConfigV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            sequence: 1,
            previous_config_hash: None,
            compatibility,
            visibility: WorldVisibilityV1::Private,
            authority_policy: AuthorityPolicyV1 { allow_solo_advancement: false, preferred_replication_factor: 3 },
            membership_policy: MembershipPolicyV1::InviteOnly,
            presentation: WorldPresentationV1 {
                name: "replay-retry".into(),
                description: String::new(),
                tags: Vec::new(),
                icon_hash: None,
                approximate_region: None,
            },
            authority_peer_id: alice.peer_id(),
            authority_public_key: alice.public_key(),
            signature: Vec::new(),
        };
        sign_world_config(&alice, &mut config).unwrap();
        store.save_world_config(&config).unwrap();
        store
            .save_world_descriptor(&WorldDescriptorV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: world,
                compatibility_fingerprint: genesis.compatibility_fingerprint,
                members,
                preferred_replication_factor: 3,
            })
            .unwrap();
        let anchor = store.stale_replay_anchor(world).unwrap();
        let mut ballot = RecoveryBallotV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            base_epoch: 1,
            base_fencing_token: 1,
            target_epoch: 2,
            target_fencing_token: 2,
            round: 1,
            candidate_peer_id: bob.peer_id(),
            candidate_public_key: bob.public_key(),
            base_snapshot_hash: anchor.head.manifest_hash,
            base_state_hash: first_manifest.state_root,
            membership_hash: membership.record_hash().unwrap(),
            signature: Vec::new(),
        };
        swarm_core::sign_recovery_ballot(&bob, &mut ballot).unwrap();
        let votes = [&alice, &bob]
            .into_iter()
            .map(|peer| {
                let mut vote = RecoveryVoteV1 {
                    protocol_version: PROTOCOL_VERSION,
                    world_id: world,
                    ballot_hash: ballot.ballot_hash().unwrap(),
                    base_epoch: 1,
                    target_epoch: 2,
                    round: 1,
                    candidate_peer_id: bob.peer_id(),
                    voter_peer_id: peer.peer_id(),
                    voter_public_key: peer.public_key(),
                    signature: Vec::new(),
                };
                swarm_core::sign_recovery_vote(peer, &mut vote).unwrap();
                vote
            })
            .collect();
        let mut next = EpochRecordV1 {
            epoch_number: 2,
            fencing_token: 2,
            previous_epoch_hash: Some(first.record_hash().unwrap()),
            authority_peer_id: bob.peer_id(),
            authority_public_key: bob.public_key(),
            mode: EpochMode::Recovery,
            reason: "recovery".into(),
            signature: Vec::new(),
            ..first.clone()
        };
        next.signature = bob.sign(&next.signing_bytes().unwrap());
        let mut next_membership = MembershipRecordV1 {
            epoch: 2,
            sequence: 1,
            previous_membership_hash: Some(membership.record_hash().unwrap()),
            authority_peer_id: bob.peer_id(),
            authority_public_key: bob.public_key(),
            signature: Vec::new(),
            ..membership.clone()
        };
        bob.sign_membership(&mut next_membership).unwrap();
        let mut next_config = WorldConfigV1 {
            sequence: 2,
            previous_config_hash: Some(config.config_hash().unwrap()),
            authority_peer_id: bob.peer_id(),
            authority_public_key: bob.public_key(),
            signature: Vec::new(),
            ..config.clone()
        };
        sign_world_config(&bob, &mut next_config).unwrap();
        // Reuse the already present blobs with a new exact signed manifest.
        let mut second_manifest = first_manifest.clone();
        second_manifest.snapshot_number = 2;
        second_manifest.sequence = 2;
        second_manifest.epoch = 2;
        second_manifest.previous_snapshot_hash = Some(anchor.head.manifest_hash);
        second_manifest.authority_peer_id = bob.peer_id();
        second_manifest.authority_public_key = bob.public_key();
        second_manifest.signature = Vec::new();
        bob.sign_snapshot(&mut second_manifest).unwrap();
        let mut proof = HistoricalReplayProofV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            genesis,
            epochs: vec![first, next],
            membership: vec![membership, next_membership],
            membership_certificates: Vec::new(),
            configs: vec![config, next_config],
            checkpoints: vec![
                HistoricalCheckpointV1::from_manifest(&first_manifest).unwrap(),
                HistoricalCheckpointV1::from_manifest(&second_manifest).unwrap(),
            ],
            transitions: vec![HistoricalTransitionV1::Recovery(Box::new(RecoveryCertificateV1 { ballot, votes }))],
            signature: Vec::new(),
        };
        proof.signature = bob.sign(&proof.signing_bytes().unwrap());
        (temp, store, anchor, proof, second_manifest)
    }

    fn assert_replay_retry_sync(path: &std::path::Path, mut stage: impl FnMut() -> Result<(), StorageError>) {
        use crate::transaction::fail_next_directory_sync_for_test;
        let directory = path.parent().unwrap();
        fail_next_directory_sync_for_test(directory);
        assert!(stage().unwrap_err().to_string().contains("injected directory sync failure"));
        let bytes = fs::read(path).unwrap();
        fail_next_directory_sync_for_test(directory);
        assert!(stage().unwrap_err().to_string().contains("injected directory sync failure"));
        assert_eq!(fs::read(path).unwrap(), bytes);
        stage().unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn stale_replay_pin_retry_requires_durable_exact_bytes() {
        let (_temp, store, anchor, proof, _) = replay_retry_fixture();
        let world = proof.world_id;
        let path = store.control_path(world, STALE_REPLAY_PROOF);
        assert_replay_retry_sync(&path, || store.stage_stale_replay_proof(&anchor, &proof));
        let bytes = fs::read(path).unwrap();
        let mut conflict = proof.clone();
        conflict.epochs[1].reason = "different successor".into();
        assert!(store.stage_stale_replay_proof(&anchor, &conflict).is_err());
        assert_eq!(fs::read(store.control_path(world, STALE_REPLAY_PROOF)).unwrap(), bytes);
        assert_eq!(store.load_epoch_record(world).unwrap(), anchor.epoch);
    }

    #[test]
    fn crash_retirement_pin_retry_requires_durable_exact_bytes() {
        let (_temp, store, anchor, proof, _) = replay_retry_fixture();
        let world = proof.world_id;
        let path = store.control_path(world, CRASH_RETIREMENT_REPLAY);
        assert_replay_retry_sync(&path, || store.stage_verified_crash_retirement_replay(&anchor, &proof));
        let bytes = fs::read(&path).unwrap();
        let mut conflict = proof.clone();
        conflict.epochs[1].reason = "different successor".into();
        assert!(store.stage_verified_crash_retirement_replay(&anchor, &conflict).is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(store.crash_retirement_pending(world).unwrap());
        assert!(store.load_epoch_record(world).is_err());
    }

    #[test]
    fn first_contact_pin_retry_requires_durable_exact_bytes() {
        let (temp, store, anchor, proof, _) = replay_retry_fixture();
        let world = proof.world_id;
        let joining = Storage::open(temp.path().join("joining")).unwrap();
        joining.create_world(&store.load_world(world).unwrap()).unwrap();
        // Fixture for the already committed admission boundary, before the
        // first epoch. Full signed invitation acceptance is tested in CLI.
        durable_atomic_write(
            &joining.control_path(world, "membership.postcard"),
            &postcard::to_allocvec(&anchor.membership).unwrap(),
        )
        .unwrap();
        joining.save_world_descriptor(&anchor.descriptor).unwrap();
        let hash = anchor.membership.record_hash().unwrap();
        let encoded = postcard::to_allocvec(&proof).unwrap();
        let path = joining.control_path(world, FIRST_CONTACT_REPLAY);
        assert_replay_retry_sync(&path, || joining.stage_historical_replay_proof(world, hash, &encoded));
        let bytes = fs::read(&path).unwrap();
        let mut conflict = proof.clone();
        conflict.epochs[1].reason = "different successor".into();
        assert!(joining
            .stage_historical_replay_proof(world, hash, &postcard::to_allocvec(&conflict).unwrap())
            .is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(joining.load_epoch_record(world).is_err());
    }

    #[test]
    fn exact_legacy_first_contact_pin_migrates_without_replacing_legacy_evidence() {
        let (temp, store, anchor, proof, _) = replay_retry_fixture();
        let world = proof.world_id;
        let joining = Storage::open(temp.path().join("legacy-joining")).unwrap();
        joining.create_world(&store.load_world(world).unwrap()).unwrap();
        durable_atomic_write(
            &joining.control_path(world, "membership.postcard"),
            &postcard::to_allocvec(&anchor.membership).unwrap(),
        )
        .unwrap();
        joining.save_world_descriptor(&anchor.descriptor).unwrap();
        let hash = anchor.membership.record_hash().unwrap();
        let encoded = postcard::to_allocvec(&proof).unwrap();
        let legacy = joining.control_path(world, &format!("pending-replay-{hash}.postcard"));
        durable_atomic_write(&legacy, &encoded).unwrap();
        let path = joining.control_path(world, FIRST_CONTACT_REPLAY);
        assert!(!path.exists());
        assert_replay_retry_sync(&path, || joining.stage_historical_replay_proof(world, hash, &encoded));
        assert_eq!(fs::read(legacy).unwrap(), encoded);
        assert_eq!(joining.load_first_contact_replay(world).unwrap().unwrap().proof, proof);
        assert!(joining.load_epoch_record(world).is_err());
    }

    fn first_contact_publication_fixture() -> (tempfile::TempDir, Storage, HistoricalReplayProofV1) {
        let (temp, store, anchor, proof, second_manifest) = replay_retry_fixture();
        let world = proof.world_id;
        let joining = Storage::open(temp.path().join("publishing-joining")).unwrap();
        joining.create_world(&store.load_world(world).unwrap()).unwrap();
        durable_atomic_write(
            &joining.control_path(world, "membership.postcard"),
            &postcard::to_allocvec(&anchor.membership).unwrap(),
        )
        .unwrap();
        joining.save_world_descriptor(&anchor.descriptor).unwrap();
        joining
            .stage_historical_replay_proof(
                world,
                anchor.membership.record_hash().unwrap(),
                &postcard::to_allocvec(&proof).unwrap(),
            )
            .unwrap();
        for manifest in [store.load_snapshot(world, 1).unwrap(), second_manifest] {
            for blob in joining.missing_blobs(&manifest) {
                let (bytes, finished) = store
                    .read_encoded_blob_chunk(world, &blob, 0, usize::try_from(blob.encoded_size).unwrap())
                    .unwrap();
                assert!(finished);
                joining.receive_blob_chunk(world, &blob, 0, &bytes, true).unwrap();
            }
            joining.finalize_replica(&manifest).unwrap();
        }
        assert!(joining.load_epoch_record(world).is_err());
        (temp, joining, proof)
    }

    #[test]
    fn first_contact_publication_retry_confirms_exact_epoch_durability() {
        use crate::transaction::fail_next_directory_sync_for_test;
        let (_temp, joining, proof) = first_contact_publication_fixture();
        let world = proof.world_id;
        joining.publish_verified_historical_replay(&proof).unwrap();
        let epoch_path = joining.control_path(world, "epoch.postcard");
        let bytes = fs::read(&epoch_path).unwrap();
        // Model a prior final rename whose file is readable but whose
        // namespace sync did not complete. The exact retry must propagate
        // another sync error without replacing the accepted record.
        for directory in [epoch_path.parent().unwrap(), epoch_path.parent().unwrap().parent().unwrap()] {
            fail_next_directory_sync_for_test(directory);
            assert!(joining
                .publish_verified_historical_replay(&proof)
                .unwrap_err()
                .to_string()
                .contains("injected directory sync failure"));
            assert_eq!(fs::read(&epoch_path).unwrap(), bytes);
        }
        joining.publish_verified_historical_replay(&proof).unwrap();
        let mut conflict = proof.clone();
        conflict.epochs.last_mut().unwrap().reason = "conflicting epoch".into();
        assert!(joining.publish_verified_historical_replay(&conflict).is_err());
        // Same final epoch and membership, but not the exact pinned proof.
        let mut same_tip_conflict = proof.clone();
        same_tip_conflict.signature[0] ^= 1;
        assert!(joining.publish_verified_historical_replay(&same_tip_conflict).is_err());
        assert_eq!(fs::read(&epoch_path).unwrap(), bytes);
        assert_eq!(joining.load_epoch_record(world).unwrap(), *proof.epochs.last().unwrap());
        assert_eq!(joining.load_membership_record(world).unwrap(), *proof.membership.last().unwrap());
    }

    #[test]
    fn interrupted_first_contact_epoch_rename_is_confirmed_before_live_reads() {
        use crate::transaction::{
            fail_next_atomic_post_rename_sync_for_test, fail_next_directory_sync_for_test, sync_parent,
        };
        let (temp, joining, proof) = first_contact_publication_fixture();
        let world = proof.world_id;
        let epoch_path = joining.control_path(world, "epoch.postcard");
        fail_next_atomic_post_rename_sync_for_test(&epoch_path);
        assert!(joining
            .publish_verified_historical_replay(&proof)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        let bytes = fs::read(&epoch_path).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(proof.epochs.last().unwrap()).unwrap());
        let pin = joining.control_path(world, FIRST_CONTACT_REPLAY);
        let marker = joining.control_path(world, FIRST_CONTACT_PUBLICATION);
        let pin_bytes = fs::read(&pin).unwrap();
        let marker_bytes = fs::read(&marker).unwrap();
        drop(joining);

        let joining = Storage::open(temp.path().join("publishing-joining")).unwrap();
        let metadata = epoch_path.parent().unwrap();
        let world_directory = metadata.parent().unwrap();
        fail_next_directory_sync_for_test(metadata);
        assert!(joining.load_epoch_record(world).unwrap_err().to_string().contains("injected directory sync failure"));
        fail_next_directory_sync_for_test(world_directory);
        assert!(joining
            .first_contact_publication_started(world)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        fail_next_directory_sync_for_test(metadata);
        assert!(joining.first_contact_replay_pinned(world).is_err());
        fail_next_directory_sync_for_test(metadata);
        assert!(joining.load_first_contact_replay(world).is_err());
        // Normal live read retries the barrier without rewriting any signed
        // state, even when the explicit publisher did not report success.
        assert_eq!(joining.load_epoch_record(world).unwrap(), *proof.epochs.last().unwrap());
        assert!(!joining.first_contact_publication_started(world).unwrap());
        assert!(!joining.first_contact_replay_pinned(world).unwrap());
        assert!(joining.load_first_contact_replay(world).unwrap().is_none());
        // Cloned handles share the bounded cache of confirmed exact bytes.
        // A repeated read must not consume a directory-sync fault.
        fail_next_directory_sync_for_test(metadata);
        assert_eq!(joining.clone().load_epoch_record(world).unwrap(), *proof.epochs.last().unwrap());
        assert!(sync_parent(metadata).is_err());
        assert_eq!(fs::read(&epoch_path).unwrap(), bytes);
        assert_eq!(fs::read(pin).unwrap(), pin_bytes);
        assert_eq!(fs::read(marker).unwrap(), marker_bytes);
        // A fresh open has no remembered confirmation and rechecks the
        // exact live epoch, preserving all original historical evidence.
        drop(joining);
        let joining = Storage::open(temp.path().join("publishing-joining")).unwrap();
        fail_next_directory_sync_for_test(metadata);
        assert!(joining.load_epoch_record(world).is_err());
        assert_eq!(joining.load_epoch_record(world).unwrap(), *proof.epochs.last().unwrap());
    }

    #[test]
    fn first_contact_confirmation_does_not_reuse_an_older_epoch_or_restore_it() {
        use crate::transaction::fail_next_directory_sync_for_test;
        let (_temp, joining, proof) = first_contact_publication_fixture();
        let world = proof.world_id;
        joining.publish_verified_historical_replay(&proof).unwrap();
        let previous = joining.load_epoch_record(world).unwrap();
        let mut later = EpochRecordV1 {
            epoch_number: previous.epoch_number + 1,
            fencing_token: previous.fencing_token + 1,
            previous_epoch_hash: Some(previous.record_hash().unwrap()),
            mode: EpochMode::Quorum,
            reason: "later canonical epoch".into(),
            signature: Vec::new(),
            ..previous.clone()
        };
        let signer = swarm_core::PeerIdentity::from_secret_bytes([42; 32]);
        later.signature = signer.sign(&later.signing_bytes().unwrap());
        joining.save_epoch_record(&later).unwrap();
        let epoch_path = joining.control_path(world, "epoch.postcard");
        let bytes = fs::read(&epoch_path).unwrap();
        fail_next_directory_sync_for_test(epoch_path.parent().unwrap());
        assert!(joining.load_epoch_record(world).is_err());
        assert_eq!(joining.load_epoch_record(world).unwrap(), later);
        assert!(!joining.first_contact_publication_started(world).unwrap());
        assert!(joining.publish_verified_historical_replay(&proof).is_err());
        assert_eq!(fs::read(epoch_path).unwrap(), bytes);
        assert_eq!(joining.load_epoch_by_hash(world, previous.record_hash().unwrap()).unwrap(), previous);
    }

    #[test]
    fn stale_publication_retry_confirms_pin_and_intent_before_canonical_writes() {
        use crate::transaction::{fail_directory_sync_after_for_test, fail_next_directory_sync_for_test};
        let (_temp, store, anchor, proof, second_manifest) = replay_retry_fixture();
        let world = proof.world_id;
        store.stage_stale_replay_proof(&anchor, &proof).unwrap();
        let membership = proof.membership.last().unwrap();
        store
            .open_stale_replay_download(
                membership.authority_peer_id,
                membership.record_hash().unwrap(),
                &second_manifest,
            )
            .unwrap()
            .finalize()
            .unwrap();
        let candidate = store.stale_publication_candidate(world).unwrap().unwrap();
        let metadata = store.world_dir(world).join("metadata");
        let epoch_path = metadata.join("epoch.postcard");
        let epoch_bytes = fs::read(&epoch_path).unwrap();
        let intent_path = metadata.join("stale-replay-publish.intent.postcard");
        fail_next_directory_sync_for_test(&metadata);
        assert!(store
            .begin_verified_stale_publication(&candidate)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        assert!(!intent_path.exists());
        // Skip the successful pin sync; fail the first intent directory sync
        // after its rename. The complete intent is now visible, not confirmed.
        fail_directory_sync_after_for_test(&metadata, 1);
        assert!(store
            .begin_verified_stale_publication(&candidate)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        let intent_bytes = fs::read(&intent_path).unwrap();
        assert_eq!(fs::read(&epoch_path).unwrap(), epoch_bytes);
        assert!(store.stale_publication_pending(world).unwrap());
        fail_directory_sync_after_for_test(&metadata, 1);
        assert!(store
            .finish_verified_stale_publication(&candidate)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        assert_eq!(fs::read(&epoch_path).unwrap(), epoch_bytes);
        assert_eq!(fs::read(&intent_path).unwrap(), intent_bytes);
        assert_eq!(store.raw_snapshot_manifests(world).unwrap().len(), 1);
        store.begin_verified_stale_publication(&candidate).unwrap();
        store.finish_verified_stale_publication(&candidate).unwrap();
        assert!(!store.stale_publication_pending(world).unwrap());
        assert_eq!(store.load_epoch_record(world).unwrap(), *proof.epochs.last().unwrap());
        assert_eq!(store.latest_snapshot(world).unwrap().unwrap(), second_manifest);
    }

    #[test]
    fn ordinary_epoch_visibility_requires_durability_before_live_read() {
        use crate::transaction::{
            fail_next_atomic_post_rename_sync_for_test, fail_next_directory_sync_for_test, sync_parent,
        };
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x96; 32]);
        let identity = swarm_core::PeerIdentity::from_secret_bytes([42; 32]);
        let mut previous = epoch_record(world, 2, 1, 1);
        previous.authority_peer_id = identity.peer_id();
        previous.authority_public_key = identity.public_key();
        previous.signature = identity.sign(&previous.signing_bytes().unwrap());
        store.save_epoch_record(&previous).unwrap();
        assert_eq!(store.load_epoch_record(world).unwrap(), previous);
        let mut next = EpochRecordV1 {
            epoch_number: 2,
            fencing_token: 2,
            previous_epoch_hash: Some(previous.record_hash().unwrap()),
            signature: Vec::new(),
            ..previous.clone()
        };
        next.signature = identity.sign(&next.signing_bytes().unwrap());
        let path = store.control_path(world, "epoch.postcard");
        let metadata = path.parent().unwrap();
        assert!(!store.control_path(world, FIRST_CONTACT_PUBLICATION).exists());
        fail_next_atomic_post_rename_sync_for_test(&path);
        assert!(store
            .publish_non_recovery_epoch_at(Some(&previous), &next)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(&next).unwrap());
        // A cache entry for the previous generation cannot confirm the new one.
        fail_next_directory_sync_for_test(metadata);
        assert!(store.load_epoch_record(world).unwrap_err().to_string().contains("injected directory sync failure"));
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        fail_next_directory_sync_for_test(&store.world_dir(world));
        assert!(store.load_epoch_record(world).unwrap_err().to_string().contains("injected directory sync failure"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(store.load_epoch_record(world).unwrap(), next);
        fail_next_directory_sync_for_test(metadata);
        assert_eq!(store.clone().load_epoch_record(world).unwrap(), next);
        assert!(sync_parent(metadata).is_err());
        assert_eq!(store.load_epoch_by_hash(world, previous.record_hash().unwrap()).unwrap(), previous);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(!store.control_path(world, FIRST_CONTACT_PUBLICATION).exists());
    }

    #[test]
    fn ordinary_epoch_exact_retry_requires_durable_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x91; 32]);
        let record = epoch_record(world, 2, 1, 1);
        let path = store.control_path(world, "epoch.postcard");
        assert_replay_retry_sync(&path, || store.save_epoch_record(&record));
        assert_eq!(store.load_epoch_record(world).unwrap(), record);
    }

    #[test]
    fn checked_epoch_exact_retry_requires_durable_bytes() {
        use crate::transaction::{fail_next_atomic_post_rename_sync_for_test, fail_next_directory_sync_for_test};
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x92; 32]);
        let identity = swarm_core::PeerIdentity::from_secret_bytes([42; 32]);
        let mut record = epoch_record(world, 2, 1, 1);
        record.authority_peer_id = identity.peer_id();
        record.authority_public_key = identity.public_key();
        record.signature = identity.sign(&record.signing_bytes().unwrap());
        let path = store.control_path(world, "epoch.postcard");
        fail_next_atomic_post_rename_sync_for_test(&path);
        assert!(store
            .publish_non_recovery_epoch_at(None, &record)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        let bytes = fs::read(&path).unwrap();
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        for directory in [path.parent().unwrap().to_path_buf(), store.world_dir(world)] {
            fail_next_directory_sync_for_test(&directory);
            assert!(store
                .publish_non_recovery_epoch_at(Some(&record), &record)
                .unwrap_err()
                .to_string()
                .contains("injected directory sync failure"));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        store.publish_non_recovery_epoch_at(Some(&record), &record).unwrap();
        assert_eq!(store.load_epoch_record(world).unwrap(), record);
    }

    #[test]
    #[cfg(unix)]
    fn absent_reservation_retry_requires_durable_namespace() {
        use crate::transaction::fail_next_directory_sync_for_test;
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x9a; 32]);
        store.save_recovery_reservation(&reservation(world, 6, 8, 12)).unwrap();
        let path = store.control_path(world, "recovery-reservation.postcard");
        fail_next_directory_sync_for_test(path.parent().unwrap());
        assert!(store
            .clear_recovery_reservation(world)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        assert!(!path.exists());
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        for directory in [path.parent().unwrap().to_path_buf(), store.world_dir(world)] {
            fail_next_directory_sync_for_test(&directory);
            assert!(store
                .clear_recovery_reservation(world)
                .unwrap_err()
                .to_string()
                .contains("injected directory sync failure"));
            assert!(!path.exists());
        }
        store.clear_recovery_reservation(world).unwrap();
        assert!(!path.exists());
    }

    #[test]
    #[cfg(unix)]
    fn absent_exact_sleep_retry_requires_durable_namespace() {
        use crate::transaction::fail_next_directory_sync_for_test;
        let (temp, store, anchor, _, _) = replay_retry_fixture();
        let world = anchor.epoch.world_id;
        let signer = swarm_core::PeerIdentity::from_secret_bytes([41; 32]);
        let mut record = SleepRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            latest_snapshot_hash: anchor.head.manifest_hash,
            epoch: anchor.epoch.epoch_number,
            fencing_token: anchor.epoch.fencing_token,
            authority_peer_id: signer.peer_id(),
            authority_public_key: signer.public_key(),
            signature: Vec::new(),
        };
        record.signature = signer.sign(&record.signing_bytes().unwrap());
        store.save_sleep_record(&record).unwrap();
        let path = store.control_path(world, "sleep.postcard");
        // Model the exact unlink boundary after preserving the signed history.
        {
            let _guard = store.lock_world_transaction(world).unwrap();
            store.archive_sleep_locked(&record).unwrap();
            fail_next_directory_sync_for_test(path.parent().unwrap());
            assert!(durable_remove(&path).unwrap_err().to_string().contains("injected directory sync failure"));
        }
        assert!(!path.exists());
        drop(store);
        let store = Storage::open(temp.path().join("data")).unwrap();
        // Prime the epoch's separate confirmation cache so these faults
        // reach the absence decision rather than its predecessor validation.
        assert_eq!(store.load_epoch_record(world).unwrap(), anchor.epoch);
        fail_next_directory_sync_for_test(path.parent().unwrap());
        assert!(store
            .clear_sleep_record_if_exact(&anchor.epoch, &record)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        fail_next_directory_sync_for_test(&store.world_dir(world));
        assert!(store.clear_sleep_record(world).unwrap_err().to_string().contains("injected directory sync failure"));
        assert!(!store.clear_sleep_record_if_exact(&anchor.epoch, &record).unwrap());
        assert!(!path.exists());
        assert_eq!(store.load_sleep_boundary(&anchor.epoch, anchor.head.manifest_hash).unwrap(), record);
    }

    #[test]
    #[cfg(unix)]
    fn lease_publication_requires_durable_control_namespace_absence() {
        use crate::transaction::fail_next_directory_sync_for_test;
        let (_temp, store, anchor, _, _) = replay_retry_fixture();
        let world = anchor.epoch.world_id;
        assert_eq!(store.load_epoch_record(world).unwrap(), anchor.epoch);
        let publish =
            || -> Result<(), StorageError> { panic!("unconfirmed control namespace must not publish a lease") };
        fail_next_directory_sync_for_test(&store.world_dir(world).join("metadata"));
        assert!(store
            .with_current_lease_publication(&anchor.epoch, &anchor.membership, &anchor.descriptor, publish)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        fail_next_directory_sync_for_test(&store.world_dir(world));
        assert!(store
            .with_current_lease_publication(&anchor.epoch, &anchor.membership, &anchor.descriptor, publish)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        let published = store
            .with_current_lease_publication(
                &anchor.epoch,
                &anchor.membership,
                &anchor.descriptor,
                || -> Result<bool, StorageError> { Ok(true) },
            )
            .unwrap();
        assert!(published);
    }

    #[test]
    fn ordinary_transfer_visibility_requires_durability() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x97; 32]);
        let identity = swarm_core::PeerIdentity::from_secret_bytes([42; 32]);
        let mut record = AuthorityTransferV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            from_peer_id: identity.peer_id(),
            to_peer_id: PeerId([3; 32]),
            base_snapshot_hash: Hash32([4; 32]),
            next_epoch: 2,
            next_fencing_token: 2,
            phase: TransferPhase::Prepared,
            signer_peer_id: identity.peer_id(),
            signer_public_key: identity.public_key(),
            signature: Vec::new(),
        };
        record.signature = identity.sign(&record.signing_bytes().unwrap());
        assert_visible_control_read_sync(
            &temp,
            store,
            world,
            "transfer.postcard",
            &record,
            |store| store.save_transfer_record(&record),
            |store| store.load_transfer_record(world),
        );
    }

    #[test]
    fn ordinary_sleep_visibility_requires_durability() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x98; 32]);
        let identity = swarm_core::PeerIdentity::from_secret_bytes([42; 32]);
        let mut record = SleepRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            latest_snapshot_hash: Hash32([3; 32]),
            epoch: 1,
            fencing_token: 1,
            authority_peer_id: identity.peer_id(),
            authority_public_key: identity.public_key(),
            signature: Vec::new(),
        };
        record.signature = identity.sign(&record.signing_bytes().unwrap());
        assert_visible_control_read_sync(
            &temp,
            store,
            world,
            "sleep.postcard",
            &record,
            |store| store.save_sleep_record(&record),
            |store| store.load_sleep_record(world),
        );
    }

    #[test]
    fn ordinary_reservation_visibility_requires_durability() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x99; 32]);
        let identity = swarm_core::PeerIdentity::from_secret_bytes([42; 32]);
        let mut record = reservation(world, 6, 8, 12);
        record.authority_peer_id = identity.peer_id();
        record.authority_public_key = identity.public_key();
        record.signature = identity.sign(&record.signing_bytes().unwrap());
        assert_visible_control_read_sync(
            &temp,
            store,
            world,
            "recovery-reservation.postcard",
            &record,
            |store| store.save_recovery_reservation(&record),
            |store| store.load_recovery_reservation(world),
        );
    }

    fn assert_visible_control_read_sync<T: serde::Serialize + std::fmt::Debug + PartialEq>(
        temp: &tempfile::TempDir,
        store: Storage,
        world: WorldId,
        name: &str,
        expected: &T,
        save: impl Fn(&Storage) -> Result<(), StorageError>,
        load: impl Fn(&Storage) -> Result<T, StorageError>,
    ) {
        use crate::transaction::{fail_next_atomic_post_rename_sync_for_test, fail_next_directory_sync_for_test};
        let path = store.control_path(world, name);
        fail_next_atomic_post_rename_sync_for_test(&path);
        assert!(save(&store).unwrap_err().to_string().contains("injected directory sync failure"));
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(expected).unwrap());
        fail_next_directory_sync_for_test(path.parent().unwrap());
        assert!(load(&store).unwrap_err().to_string().contains("injected directory sync failure"));
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        fail_next_directory_sync_for_test(&store.world_dir(world));
        assert!(load(&store).unwrap_err().to_string().contains("injected directory sync failure"));
        assert_eq!(&load(&store).unwrap(), expected);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        // Even a previously confirmed identical record can be removed and
        // recreated. A warm handle must not exempt it from the next barrier.
        fail_next_directory_sync_for_test(path.parent().unwrap());
        assert!(load(&store.clone()).unwrap_err().to_string().contains("injected directory sync failure"));
        assert_eq!(&load(&store).unwrap(), expected);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn ordinary_transfer_exact_retry_requires_durable_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x93; 32]);
        let record = AuthorityTransferV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            from_peer_id: PeerId([2; 32]),
            to_peer_id: PeerId([3; 32]),
            base_snapshot_hash: Hash32([4; 32]),
            next_epoch: 2,
            next_fencing_token: 2,
            phase: TransferPhase::Prepared,
            signer_peer_id: PeerId([2; 32]),
            signer_public_key: [2; 32],
            signature: vec![2; 64],
        };
        let path = store.control_path(world, "transfer.postcard");
        assert_replay_retry_sync(&path, || store.save_transfer_record(&record));
        assert_eq!(store.load_transfer_record(world).unwrap(), record);
    }

    #[test]
    fn ordinary_sleep_exact_retry_requires_durable_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x94; 32]);
        let record = SleepRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            latest_snapshot_hash: Hash32([3; 32]),
            epoch: 1,
            fencing_token: 1,
            authority_peer_id: PeerId([2; 32]),
            authority_public_key: [2; 32],
            signature: vec![2; 64],
        };
        let path = store.control_path(world, "sleep.postcard");
        assert_replay_retry_sync(&path, || store.save_sleep_record(&record));
        assert_eq!(store.load_sleep_record(world).unwrap(), record);
    }

    #[test]
    fn ordinary_reservation_exact_retry_requires_durable_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x95; 32]);
        let record = reservation(world, 6, 8, 12);
        let path = store.control_path(world, "recovery-reservation.postcard");
        assert_replay_retry_sync(&path, || store.save_recovery_reservation(&record));
        let bytes = fs::read(&path).unwrap();
        let mut refreshed = record.clone();
        refreshed.nonce = [4; 32];
        crate::transaction::fail_next_directory_sync_for_test(&store.world_dir(world));
        assert!(store
            .reserve_recovery(&refreshed)
            .unwrap_err()
            .to_string()
            .contains("injected directory sync failure"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(store.reserve_recovery(&refreshed).unwrap());
        assert_eq!(store.load_recovery_reservation(world).unwrap(), record);
    }

    #[test]
    fn epoch_record_round_trip_preserves_fencing_generation() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([3; 32]);
        fs::create_dir_all(store.world_dir(world).join("metadata")).unwrap();
        let record = epoch_record(world, 2, 4, 11);
        store.save_epoch_record(&record).unwrap();
        let loaded = store.load_epoch_record(world).unwrap();
        assert_eq!(loaded.epoch_number, 4);
        assert_eq!(loaded.fencing_token, 11);
    }

    #[test]
    fn epoch_record_cannot_regress_or_equivocate_same_generation() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x33; 32]);
        fs::create_dir_all(store.world_dir(world).join("metadata")).unwrap();
        let accepted = epoch_record(world, 2, 8, 12);
        store.save_epoch_record(&accepted).unwrap();
        store.save_epoch_record(&accepted).unwrap();

        let stale = epoch_record(world, 3, 7, 11);
        assert!(matches!(store.save_epoch_record(&stale), Err(StorageError::WorldMetadataMismatch)));
        let conflicting = epoch_record(world, 3, 8, 12);
        assert!(matches!(store.save_epoch_record(&conflicting), Err(StorageError::WorldMetadataMismatch)));
        assert_eq!(store.load_epoch_record(world).unwrap(), accepted);
    }

    #[test]
    fn replaced_epochs_remain_exactly_addressable_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x81; 32]);
        let first = epoch_record(world, 2, 1, 1);
        let mut second = epoch_record(world, 3, 2, 2);
        second.previous_epoch_hash = Some(first.record_hash().unwrap());
        let mut third = epoch_record(world, 4, 3, 3);
        third.previous_epoch_hash = Some(second.record_hash().unwrap());
        store.save_epoch_record(&first).unwrap();
        store.save_epoch_record(&second).unwrap();
        store.save_epoch_record(&third).unwrap();
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        assert_eq!(store.load_epoch_record(world).unwrap(), third);
        for expected in [first, second, third] {
            assert_eq!(store.load_epoch_by_hash(world, expected.record_hash().unwrap()).unwrap(), expected);
        }
        assert!(store.load_epoch_by_hash(world, Hash32([0x88; 32])).is_err());
    }

    #[test]
    fn corrupt_epoch_archive_cannot_be_used_or_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x82; 32]);
        let first = epoch_record(world, 2, 1, 1);
        let next = epoch_record(world, 3, 2, 2);
        store.save_epoch_record(&first).unwrap();
        let hash = first.record_hash().unwrap();
        let path = store.history_path(world, &format!("epoch-{hash}.postcard")).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"corrupt archive").unwrap();
        assert!(store.load_epoch_by_hash(world, hash).is_err());
        assert!(store.save_epoch_record(&next).is_err());
        assert_eq!(store.load_epoch_record(world).unwrap(), first);
        assert_eq!(fs::read(path).unwrap(), b"corrupt archive");
    }

    #[test]
    fn transfer_phases_survive_a_subsequent_transfer_without_becoming_live() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x83; 32]);
        let prepared = AuthorityTransferV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            from_peer_id: PeerId([2; 32]),
            to_peer_id: PeerId([3; 32]),
            base_snapshot_hash: Hash32([4; 32]),
            next_epoch: 2,
            next_fencing_token: 2,
            phase: TransferPhase::Prepared,
            signer_peer_id: PeerId([2; 32]),
            signer_public_key: [2; 32],
            signature: vec![2; 64],
        };
        let accepted = AuthorityTransferV1 {
            phase: TransferPhase::Accepted,
            signer_peer_id: PeerId([3; 32]),
            signer_public_key: [3; 32],
            signature: vec![3; 64],
            ..prepared.clone()
        };
        let committed = AuthorityTransferV1 { phase: TransferPhase::Committed, ..prepared.clone() };
        let later = AuthorityTransferV1 { next_epoch: 3, next_fencing_token: 3, ..prepared.clone() };
        for record in [&prepared, &accepted, &committed, &later] {
            store.save_transfer_record(record).unwrap();
        }
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        assert_eq!(store.load_transfer_record(world).unwrap(), later);
        for record in [prepared, accepted, committed] {
            assert_eq!(store.load_transfer_phase(&record, record.phase).unwrap(), record);
        }
        assert!(store.load_transfer_phase(&later, TransferPhase::Committed).is_err());
    }

    #[test]
    fn cleared_sleep_boundary_is_history_only() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x84; 32]);
        let epoch = epoch_record(world, 2, 1, 1);
        store.save_epoch_record(&epoch).unwrap();
        let boundary = SleepRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            latest_snapshot_hash: Hash32([3; 32]),
            epoch: epoch.epoch_number,
            fencing_token: epoch.fencing_token,
            authority_peer_id: epoch.authority_peer_id,
            authority_public_key: epoch.authority_public_key,
            signature: vec![2; 64],
        };
        store.save_sleep_record(&boundary).unwrap();
        store.clear_sleep_record(world).unwrap();
        assert!(store.load_sleep_record(world).is_err());
        assert_eq!(store.load_sleep_boundary(&epoch, boundary.latest_snapshot_hash).unwrap(), boundary);
        assert!(store.load_sleep_boundary(&epoch, Hash32([9; 32])).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_history_namespace_refuses_publication() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path().join("store")).unwrap();
        let world = WorldId([0x85; 32]);
        let first = epoch_record(world, 2, 1, 1);
        store.save_epoch_record(&first).unwrap();
        let directory = store.control_path(world, "authority-history");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &directory).unwrap();
        assert!(matches!(
            store.save_epoch_record(&epoch_record(world, 3, 2, 2)),
            Err(StorageError::SymlinkUnsupported(path)) if path == directory
        ));
        assert_eq!(store.load_epoch_record(world).unwrap(), first);
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_epoch_record_cannot_be_reinitialized() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x35; 32]);
        let path = store.world_dir(world).join("metadata/epoch.postcard");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let missing = path.with_extension("missing");
        symlink(&missing, &path).unwrap();

        assert!(matches!(
            store.save_epoch_record(&epoch_record(world, 2, 8, 12)),
            Err(StorageError::SymlinkUnsupported(actual)) if actual == path
        ));
        assert_eq!(fs::read_link(&path).unwrap(), missing);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_recovery_reservation_cannot_be_reinitialized() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x36; 32]);
        let path = store.world_dir(world).join("metadata/recovery-reservation.postcard");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let missing = path.with_extension("missing");
        symlink(&missing, &path).unwrap();

        assert!(matches!(
            store.reserve_recovery(&reservation(world, 2, 8, 12)),
            Err(StorageError::SymlinkUnsupported(actual)) if actual == path
        ));
        assert_eq!(fs::read_link(&path).unwrap(), missing);
    }

    #[test]
    fn corrupt_epoch_record_cannot_be_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x34; 32]);
        let path = store.world_dir(world).join("metadata").join("epoch.postcard");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"corrupt").unwrap();

        let replacement = epoch_record(world, 2, 8, 12);
        assert!(store.save_epoch_record(&replacement).is_err());
        assert_eq!(fs::read(path).unwrap(), b"corrupt");
    }

    #[test]
    fn recovery_reservation_round_trip_is_durable() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([4; 32]);
        fs::create_dir_all(store.world_dir(world).join("metadata")).unwrap();
        let value = reservation(world, 6, 8, 12);
        assert!(store.reserve_recovery(&value).unwrap());
        assert_eq!(store.load_recovery_reservation(world).unwrap(), value);
        store.clear_recovery_reservation(world).unwrap();
        assert!(store.load_recovery_reservation(world).is_err());
    }

    #[test]
    fn same_generation_cannot_be_reserved_for_two_authorities() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([5; 32]);
        fs::create_dir_all(store.world_dir(world).join("metadata")).unwrap();
        let first = reservation(world, 6, 8, 12);
        let conflicting = reservation(world, 7, 8, 12);
        assert!(store.reserve_recovery(&first).unwrap());
        assert!(!store.reserve_recovery(&conflicting).unwrap());
        assert_eq!(store.load_recovery_reservation(world).unwrap().authority_peer_id, first.authority_peer_id);
        assert!(store.reserve_recovery(&first).unwrap());
    }

    #[test]
    fn direct_reservation_save_cannot_bypass_generation_checks() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x56; 32]);
        fs::create_dir_all(store.world_dir(world).join("metadata")).unwrap();
        let accepted = reservation(world, 6, 9, 13);
        let stale = reservation(world, 7, 8, 12);
        store.save_recovery_reservation(&accepted).unwrap();
        assert!(matches!(store.save_recovery_reservation(&stale), Err(StorageError::WorldMetadataMismatch)));
        assert_eq!(store.load_recovery_reservation(world).unwrap().authority_peer_id, accepted.authority_peer_id);
    }

    #[test]
    fn corrupt_recovery_reservation_cannot_be_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x57; 32]);
        let path = store.world_dir(world).join("metadata").join("recovery-reservation.postcard");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"corrupt").unwrap();

        let replacement = reservation(world, 6, 9, 13);
        assert!(store.save_recovery_reservation(&replacement).is_err());
        assert_eq!(fs::read(path).unwrap(), b"corrupt");
    }

    #[test]
    fn concurrent_same_generation_reservations_have_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let a = Storage::open(temp.path()).unwrap();
        let b = Storage::open(temp.path()).unwrap();
        let world = WorldId([0x55; 32]);
        fs::create_dir_all(a.world_dir(world).join("metadata")).unwrap();
        let left = reservation(world, 6, 8, 12);
        let right = reservation(world, 7, 8, 12);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let left_barrier = barrier.clone();
        let right_barrier = barrier.clone();
        let left_thread = std::thread::spawn(move || {
            left_barrier.wait();
            a.reserve_recovery(&left).unwrap()
        });
        let right_thread = std::thread::spawn(move || {
            right_barrier.wait();
            b.reserve_recovery(&right).unwrap()
        });
        barrier.wait();
        let results = [left_thread.join().unwrap(), right_thread.join().unwrap()];
        assert_eq!(results.into_iter().filter(|accepted| *accepted).count(), 1);
    }

    #[test]
    fn newer_generation_can_replace_old_reservation_but_older_cannot() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([6; 32]);
        fs::create_dir_all(store.world_dir(world).join("metadata")).unwrap();
        let old = reservation(world, 6, 8, 12);
        let new = reservation(world, 7, 9, 13);
        assert!(store.reserve_recovery(&old).unwrap());
        assert!(store.reserve_recovery(&new).unwrap());
        assert!(!store.reserve_recovery(&old).unwrap());
        assert_eq!(store.load_recovery_reservation(world).unwrap().authority_peer_id, new.authority_peer_id);
    }
}
