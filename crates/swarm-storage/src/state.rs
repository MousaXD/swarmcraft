use crate::{
    transaction::{
        canonical_file_exists, durable_atomic_write, durable_remove, durable_write_exact_or_absent, read_canonical_file,
    },
    Storage, StorageError,
};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use swarm_protocol::{
    peer_id_from_public_key, EpochMode, EpochRecordV1, Hash32, MembershipRecordV1, RecoveryBallotV1, RecoveryVoteV1,
    SoloBranchV1, TransferPhase, WorldConfigV1, WorldId,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableRecoveryPromiseV1 {
    pub ballot: RecoveryBallotV1,
    pub vote: RecoveryVoteV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryPromiseResult {
    Accepted,
    Idempotent,
    Rejected { highest_round: u64 },
}

impl Storage {
    pub fn promise_recovery_ballot(
        &self,
        ballot: &RecoveryBallotV1,
        vote: &RecoveryVoteV1,
    ) -> Result<RecoveryPromiseResult, StorageError> {
        let _guard = self.lock_world_transaction(ballot.world_id)?;
        self.promise_recovery_ballot_locked(ballot, vote)
    }

    /// Production vote admission: compare the verified canonical base again
    /// under the same world transaction as the durable promise write.
    /// A delayed request cannot recreate a predecessor's promise after an
    /// epoch advance or persist a vote for a replaced checkpoint or roster.
    pub fn promise_recovery_ballot_at(
        &self,
        expected: &EpochRecordV1,
        ballot: &RecoveryBallotV1,
        vote: &RecoveryVoteV1,
    ) -> Result<RecoveryPromiseResult, StorageError> {
        let _guard = self.lock_world_transaction(ballot.world_id)?;
        self.promise_recovery_ballot_at_locked(expected, ballot, vote)
    }

    /// Resume only an exact existing self-vote. Visibility after a failed
    /// directory sync is not proof of durability. Never recreate a missing
    /// promise or replace a different ballot as part of restart recovery.
    pub fn confirm_recovery_promise_at(
        &self,
        expected: &EpochRecordV1,
        promise: &DurableRecoveryPromiseV1,
    ) -> Result<(), StorageError> {
        let world = promise.ballot.world_id;
        let _guard = self.lock_world_transaction(world)?;
        if self.load_recovery_promise(world)? != *promise {
            return Err(StorageError::WorldMetadataMismatch);
        }
        match self.promise_recovery_ballot_at_locked(expected, &promise.ballot, &promise.vote)? {
            RecoveryPromiseResult::Idempotent => Ok(()),
            _ => Err(StorageError::WorldMetadataMismatch),
        }
    }

    fn promise_recovery_ballot_at_locked(
        &self,
        expected: &EpochRecordV1,
        ballot: &RecoveryBallotV1,
        vote: &RecoveryVoteV1,
    ) -> Result<RecoveryPromiseResult, StorageError> {
        let world = ballot.world_id;
        self.ensure_no_device_retirement_locked(world)?;
        let membership = self.validate_recovery_base_locked(expected, ballot)?;
        let invalid = || StorageError::WorldMetadataMismatch;
        swarm_core::verify_recovery_vote_signature(vote).map_err(|_| invalid())?;
        if !membership.members.iter().any(|member| {
            !member.banned && member.peer_id == vote.voter_peer_id && member.public_key == vote.voter_public_key
        }) {
            return Err(invalid());
        }
        let pending = self.load_pending_recovery_certificate_locked(expected)?;
        match self.load_recovery_promise(world) {
            Ok(promise) => {
                swarm_core::verify_recovery_ballot_signature(&promise.ballot).map_err(|_| invalid())?;
                swarm_core::verify_recovery_vote_signature(&promise.vote).map_err(|_| invalid())?;
                if promise.vote.voter_peer_id != vote.voter_peer_id
                    || promise.vote.voter_public_key != vote.voter_public_key
                {
                    return Err(invalid());
                }
                if let Some(proof) = pending.as_ref() {
                    // Do not change the durable vote/round under a staged
                    // certificate, even when the caller offers the same value.
                    if proof.ballot == *ballot && promise.ballot == *ballot && promise.vote == *vote {
                        self.sync_exact_recovery_promise_locked(&promise)?;
                        return Ok(RecoveryPromiseResult::Idempotent);
                    }
                    return Err(invalid());
                }
            }
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                if pending.is_some() {
                    return Err(invalid());
                }
            }
            Err(error) => return Err(error),
        }
        self.promise_recovery_ballot_locked(ballot, vote)
    }

    pub(crate) fn validate_recovery_base_locked(
        &self,
        expected: &EpochRecordV1,
        ballot: &RecoveryBallotV1,
    ) -> Result<MembershipRecordV1, StorageError> {
        let world = ballot.world_id;
        let invalid = || StorageError::WorldMetadataMismatch;
        if expected.world_id != world
            || self.load_epoch_record(world)? != *expected
            || ballot.base_epoch != expected.epoch_number
            || ballot.base_fencing_token != expected.fencing_token
            || !ballot.generation_is_well_formed()
            || self.first_contact_replay_pinned_locked(world)?
            || !self.list_solo_conflicts(world)?.is_empty()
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
        swarm_core::verify_recovery_ballot_signature(ballot).map_err(|_| invalid())?;
        match self.load_membership_promise(world) {
            Ok(_) => return Err(invalid()),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match self.load_transfer_record(world) {
            Ok(transfer) => {
                swarm_core::verify_transfer_signature(&transfer).map_err(|_| invalid())?;
                let activated = expected.mode == EpochMode::Quorum
                    && expected.authority_peer_id == transfer.to_peer_id
                    && expected.epoch_number == transfer.next_epoch
                    && expected.fencing_token == transfer.next_fencing_token
                    && expected.previous_epoch_hash.is_some();
                let superseded =
                    expected.epoch_number > transfer.next_epoch && expected.fencing_token > transfer.next_fencing_token;
                if transfer.from_peer_id == transfer.to_peer_id
                    || transfer.phase != TransferPhase::Committed
                    || !(activated || superseded)
                {
                    return Err(invalid());
                }
            }
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let membership = self.load_membership_record(world)?;
        let descriptor = self.load_world_descriptor(world)?;
        swarm_core::verify_membership_signature(&membership).map_err(|_| invalid())?;
        if membership.epoch != expected.epoch_number
            || membership.record_hash()? != ballot.membership_hash
            || membership.members != descriptor.members
            || !descriptor.member(ballot.candidate_peer_id).is_some_and(|member| {
                !member.banned && member.authority_eligible && member.public_key == ballot.candidate_public_key
            })
        {
            return Err(invalid());
        }
        let head = self.load_or_initialize_canonical_head_locked(world)?.head;
        self.validate_no_orphan_manifests_locked(world, head)?;
        let head = head.ok_or_else(invalid)?;
        let snapshot = self.load_snapshot_file_unchecked(world, head.snapshot_number)?;
        swarm_core::verify_snapshot_signature(&snapshot).map_err(|_| invalid())?;
        if snapshot.manifest_hash()? != ballot.base_snapshot_hash || snapshot.state_root != ballot.base_state_hash {
            return Err(invalid());
        }
        Ok(membership)
    }

    fn promise_recovery_ballot_locked(
        &self,
        ballot: &RecoveryBallotV1,
        vote: &RecoveryVoteV1,
    ) -> Result<RecoveryPromiseResult, StorageError> {
        self.ensure_no_device_retirement_locked(ballot.world_id)?;
        ballot.validate_semantics()?;
        vote.validate_semantics()?;
        if !vote.matches_ballot(ballot)?
            || peer_id_from_public_key(&ballot.candidate_public_key) != ballot.candidate_peer_id
            || peer_id_from_public_key(&vote.voter_public_key) != vote.voter_peer_id
        {
            return Ok(RecoveryPromiseResult::Rejected {
                highest_round: self.load_recovery_promise(ballot.world_id).map_or(0, |value| value.ballot.round),
            });
        }

        // A missing promise is the only safe bootstrap case. A present but
        // corrupt/unreadable promise may contain a higher-round durable vote;
        // replacing it would discard the recovery fencing guarantee.
        let existing = match self.load_recovery_promise(ballot.world_id) {
            Ok(promise) => Some(promise),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(existing) = existing.as_ref() {
            if ballot.round < existing.ballot.round {
                return Ok(RecoveryPromiseResult::Rejected { highest_round: existing.ballot.round });
            }
            if ballot.round == existing.ballot.round {
                if *ballot == existing.ballot && *vote == existing.vote {
                    self.sync_exact_recovery_promise_locked(existing)?;
                    return Ok(RecoveryPromiseResult::Idempotent);
                }
                return Ok(RecoveryPromiseResult::Rejected { highest_round: existing.ballot.round });
            }
            if !same_recovery_base(&existing.ballot, ballot)
                || existing.vote.voter_peer_id != vote.voter_peer_id
                || existing.vote.voter_public_key != vote.voter_public_key
            {
                return Ok(RecoveryPromiseResult::Rejected { highest_round: existing.ballot.round });
            }
            // A higher round does not retract an earlier signed vote: a
            // collector may still hold it. Preserve the exact current bytes
            // before replacing the live promise. If archiving fails, leave
            // the original vote/fence intact. An interrupted archive-only
            // write is idempotent on retry.
            self.archive_recovery_promise_locked(ballot.world_id, existing)?;
        }

        let promise = DurableRecoveryPromiseV1 { ballot: ballot.clone(), vote: vote.clone() };
        let bytes = postcard::to_allocvec(&promise)?;
        durable_atomic_write(&self.control_path_v2(ballot.world_id, "recovery-promise.postcard"), &bytes)?;
        Ok(RecoveryPromiseResult::Accepted)
    }

    pub(crate) fn sync_exact_recovery_promise_locked(
        &self,
        promise: &DurableRecoveryPromiseV1,
    ) -> Result<(), StorageError> {
        let path = self.control_path_v2(promise.ballot.world_id, "recovery-promise.postcard");
        if self.load_recovery_promise(promise.ballot.world_id)? != *promise {
            return Err(StorageError::WorldMetadataMismatch);
        }
        durable_write_exact_or_absent(&path, &postcard::to_allocvec(promise)?)
    }

    pub fn load_recovery_promise(&self, world: WorldId) -> Result<DurableRecoveryPromiseV1, StorageError> {
        let path = self.control_path_v2(world, "recovery-promise.postcard");
        let bytes = read_canonical_file(&path)?;
        let promise: DurableRecoveryPromiseV1 = postcard::from_bytes(&bytes)?;
        promise.ballot.validate_semantics()?;
        promise.vote.validate_semantics()?;
        if bytes != postcard::to_allocvec(&promise)?
            || promise.ballot.world_id != world
            || promise.vote.world_id != world
            || !promise.vote.matches_ballot(&promise.ballot)?
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(promise)
    }

    /// Denial-only fence for ordinary canonical writes. A replica may have
    /// durably staged a majority certificate without having cast a vote itself
    /// (interruption between proof and epoch publication). Both durable forms
    /// must block the predecessor, not only the local promise.
    pub(crate) fn ensure_recovery_evidence_superseded_locked(&self, world: WorldId) -> Result<(), StorageError> {
        let promise = match self.load_recovery_promise(world) {
            Ok(promise) => Some(promise),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let certificates = self.load_recovery_certificates(world)?;
        if promise.is_none() && certificates.iter().all(Option::is_none) {
            return Ok(());
        }
        let epoch = self.load_epoch_record(world)?;
        if let Some(promise) = promise.as_ref() {
            self.validate_recovery_promise_supersession(&epoch, promise)?;
        }
        for proof in certificates.iter().flatten() {
            let ballot = &proof.ballot;
            // Neither component may move backwards. A certificate at the
            // accepted generation must match that accepted Recovery record.
            if ballot.target_epoch > epoch.epoch_number
                || ballot.target_fencing_token > epoch.fencing_token
                || ((ballot.target_epoch == epoch.epoch_number || ballot.target_fencing_token == epoch.fencing_token)
                    && !crate::recovery_v2::matches_recovery_epoch(proof, &epoch))
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }
        Ok(())
    }

    /// Observe current recovery fences under the canonical world lock. This is
    /// a denial check, not a live authority grant or an old-writer exit proof.
    pub fn require_recovery_transition_clear(&self, expected: &EpochRecordV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(expected.world_id)?;
        if self.load_epoch_record(expected.world_id)? != *expected {
            return Err(StorageError::WorldMetadataMismatch);
        }
        self.ensure_recovery_evidence_superseded_locked(expected.world_id)
    }

    fn validate_recovery_promise_supersession(
        &self,
        epoch: &EpochRecordV1,
        promise: &DurableRecoveryPromiseV1,
    ) -> Result<(), StorageError> {
        if epoch.world_id != promise.ballot.world_id
            || epoch.epoch_number < promise.ballot.target_epoch
            || epoch.fencing_token < promise.ballot.target_fencing_token
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        swarm_core::verify_signature(
            epoch.authority_peer_id,
            epoch.authority_public_key,
            &epoch.signing_bytes()?,
            &epoch.signature,
        )
        .map_err(|_| StorageError::WorldMetadataMismatch)?;
        swarm_core::verify_recovery_ballot_signature(&promise.ballot)
            .map_err(|_| StorageError::WorldMetadataMismatch)?;
        swarm_core::verify_recovery_vote_signature(&promise.vote).map_err(|_| StorageError::WorldMetadataMismatch)
    }

    /// Clear only after the actual accepted signed canonical epoch has
    /// advanced to or beyond both components of the promised generation.
    /// The caller's observation is a CAS, not evidence of advancement.
    /// Archive the exact signed promise bytes before removing the live fence.
    pub fn clear_recovery_promise_after_epoch_advance(
        &self,
        world: WorldId,
        accepted_epoch: u64,
    ) -> Result<bool, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        let promise = match self.load_recovery_promise(world) {
            Ok(promise) => promise,
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if accepted_epoch < promise.ballot.target_epoch {
            return Ok(false);
        }
        let epoch = self.load_epoch_record(world)?;
        if epoch.epoch_number != accepted_epoch {
            return Err(StorageError::WorldMetadataMismatch);
        }
        self.archive_and_remove_recovery_promise_locked(&epoch, &promise)?;
        Ok(true)
    }

    pub(crate) fn archive_and_remove_recovery_promise_locked(
        &self,
        epoch: &EpochRecordV1,
        promise: &DurableRecoveryPromiseV1,
    ) -> Result<(), StorageError> {
        self.validate_recovery_promise_supersession(epoch, promise)?;
        self.archive_recovery_promise_locked(epoch.world_id, promise)?;
        durable_remove(&self.control_path_v2(epoch.world_id, "recovery-promise.postcard"))?;
        Ok(())
    }

    /// Archive only the exact live promise while holding the world lock.
    /// Retained evidence is not a new vote, certificate or authority grant.
    fn archive_recovery_promise_locked(
        &self,
        world: WorldId,
        promise: &DurableRecoveryPromiseV1,
    ) -> Result<(), StorageError> {
        let path = self.control_path_v2(world, "recovery-promise.postcard");
        let bytes = read_canonical_file(&path)?;
        let exact: DurableRecoveryPromiseV1 = postcard::from_bytes(&bytes)?;
        if &exact != promise || bytes != postcard::to_allocvec(promise)? {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &bytes);
        self.archive_history_locked(world, &format!("recovery-promise-{hash}.postcard"), &bytes)
    }

    /// WorldConfig authority transition rule:
    ///
    /// * exact canonical duplicates are idempotent and never mutate history;
    /// * before the first accepted epoch, a new config must be signed by the
    ///   bootstrap membership authority;
    /// * once an epoch exists, every new config generation must be signed by
    ///   the authority peer/key of that currently accepted epoch;
    /// * sequence and previous hash must extend the accepted config exactly.
    pub fn save_world_config(&self, config: &WorldConfigV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(config.world_id)?;
        if self.first_contact_replay_pinned_locked(config.world_id)? {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let mut config = config.clone();
        config.normalize_canonical();
        config.validate_semantics()?;
        if config.world_id != self.load_world(config.world_id)?.world_id {
            return Err(StorageError::WorldMetadataMismatch);
        }

        let existing = match self.load_world_config(config.world_id) {
            Ok(config) => Some(config),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(existing) = existing.as_ref() {
            if config == *existing {
                return Ok(());
            }
            if config.sequence <= existing.sequence {
                return Err(StorageError::WorldMetadataMismatch);
            }
            let expected_sequence = next_world_config_sequence(existing.sequence)?;
            if config.sequence != expected_sequence || config.previous_config_hash != Some(existing.config_hash()?) {
                return Err(StorageError::WorldMetadataMismatch);
            }
        } else if config.sequence != 1 || config.previous_config_hash.is_some() {
            return Err(StorageError::WorldMetadataMismatch);
        }

        self.ensure_recovery_evidence_superseded_locked(config.world_id)?;
        let accepted_epoch = match self.load_epoch_record(config.world_id) {
            Ok(epoch) => Some(epoch),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(epoch) = accepted_epoch.as_ref() {
            if config.authority_peer_id != epoch.authority_peer_id
                || config.authority_public_key != epoch.authority_public_key
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        } else {
            let membership = self.load_membership_record(config.world_id)?;
            if config.authority_peer_id != membership.authority_peer_id
                || config.authority_public_key != membership.authority_public_key
            {
                return Err(StorageError::WorldMetadataMismatch);
            }
        }

        // Keep the exact signed predecessor under its chain-link hash before
        // replacing the canonical value. Historical config never changes
        // the authority used for the live config validation above.
        if let Some(previous) = existing.as_ref() {
            self.archive_history_locked(
                previous.world_id,
                &format!("config-{}.postcard", previous.config_hash()?),
                &postcard::to_allocvec(previous)?,
            )?;
        }
        let bytes = postcard::to_allocvec(&config)?;
        durable_atomic_write(&self.control_path_v2(config.world_id, "world-config.postcard"), &bytes)
    }

    pub fn load_world_config(&self, world: WorldId) -> Result<WorldConfigV1, StorageError> {
        self.ensure_stale_publication_clear(world)?;
        let path = self.control_path_v2(world, "world-config.postcard");
        let bytes = read_canonical_file(&path)?;
        let config: WorldConfigV1 = postcard::from_bytes(&bytes)?;
        if config.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        config.validate_semantics()?;
        self.ensure_stale_publication_clear(world)?;
        Ok(config)
    }

    pub fn load_world_config_by_hash(&self, world: WorldId, hash: Hash32) -> Result<WorldConfigV1, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        let name = format!("config-{hash}.postcard");
        let config: WorldConfigV1 = match self.read_history_locked(world, &name)? {
            Some(bytes) => postcard::from_bytes(&bytes)?,
            None => self.load_world_config(world)?,
        };
        config.validate_semantics()?;
        if config.world_id != world || config.config_hash()? != hash {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(config)
    }

    pub fn save_solo_branch(&self, branch: &SoloBranchV1) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(branch.world_id)?;
        branch.validate_semantics()?;
        let bytes = postcard::to_allocvec(branch)?;
        durable_atomic_write(&self.control_path_v2(branch.world_id, "solo-branch.postcard"), &bytes)
    }

    pub fn load_solo_branch(&self, world: WorldId) -> Result<SoloBranchV1, StorageError> {
        let path = self.control_path_v2(world, "solo-branch.postcard");
        let bytes = read_canonical_file(&path)?;
        let branch: SoloBranchV1 = postcard::from_bytes(&bytes)?;
        if branch.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        branch.validate_semantics()?;
        Ok(branch)
    }

    pub fn preserve_solo_conflict(&self, branch: &SoloBranchV1) -> Result<PathBuf, StorageError> {
        let _guard = self.lock_world_transaction(branch.world_id)?;
        branch.validate_semantics()?;
        let hash = branch.branch_hash()?;
        let recovery_dir = self.world_dir(branch.world_id).join("recovery");
        // A symlinked ancestor can redirect conflict history outside this world.
        checked_solo_conflict_directory_present(&recovery_dir)?;
        let conflicts_dir = recovery_dir.join("solo-conflicts");
        checked_solo_conflict_directory_present(&conflicts_dir)?;
        let path = conflicts_dir.join(format!("{}.postcard", hash.to_hex()));
        if canonical_file_exists(&path)? {
            // A present but corrupt or conflicting record must never masquerade
            // as an already-durable idempotent conflict.
            let existing: SoloBranchV1 = postcard::from_bytes(&read_canonical_file(&path)?)?;
            existing.validate_semantics()?;
            if existing != *branch {
                return Err(StorageError::WorldMetadataMismatch);
            }
        } else {
            durable_atomic_write(&path, &postcard::to_allocvec(branch)?)?;
        }
        Ok(path)
    }

    pub fn list_solo_conflicts(&self, world: WorldId) -> Result<Vec<SoloBranchV1>, StorageError> {
        let recovery_dir = self.world_dir(world).join("recovery");
        if !checked_solo_conflict_directory_present(&recovery_dir)? {
            return Ok(Vec::new());
        }
        let dir = recovery_dir.join("solo-conflicts");
        if !checked_solo_conflict_directory_present(&dir)? {
            return Ok(Vec::new());
        }
        let mut branches = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|error| io_error(&dir, error))? {
            let entry = entry.map_err(|error| io_error(&dir, error))?;
            // Do not silently skip symlink, directory, or invalid record
            // entries: any of them could conceal a mandatory retention root.
            let bytes = read_canonical_file(&entry.path())?;
            let branch: SoloBranchV1 = postcard::from_bytes(&bytes)?;
            if branch.world_id != world {
                return Err(StorageError::WorldMetadataMismatch);
            }
            branch.validate_semantics()?;
            branches.push(branch);
        }
        branches.sort_by_key(|branch| (branch.head_epoch, branch.head_sequence, branch.head_snapshot_hash));
        Ok(branches)
    }

    /// Local publication preference only. Never changes signed config,
    /// membership, storage roots, or authority. An unreadable marker denies
    /// discovery rather than silently resuming publication.
    pub fn discovery_listing_paused(&self, world: WorldId) -> Result<bool, StorageError> {
        let path = self.control_path_v2(world, "discovery-listing.paused");
        if !canonical_file_exists(&path)? {
            return Ok(false);
        }
        if read_canonical_file(&path)? != b"swarmcraft-discovery-paused-v1\n" {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(true)
    }

    pub fn set_discovery_listing_paused(&self, world: WorldId, paused: bool) -> Result<(), StorageError> {
        self.load_world(world)?;
        let _guard = self.lock_world_transaction(world)?;
        let path = self.control_path_v2(world, "discovery-listing.paused");
        if paused {
            durable_atomic_write(&path, b"swarmcraft-discovery-paused-v1\n")?;
        } else if self.discovery_listing_paused(world)? {
            durable_remove(&path)?;
        }
        Ok(())
    }

    pub fn set_background_seeding(&self, world: WorldId, enabled: bool) -> Result<(), StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        self.load_world(world)?;
        durable_atomic_write(&self.control_path_v2(world, "background-seeding"), if enabled { b"1\n" } else { b"0\n" })
    }

    pub fn background_seeding_enabled(&self, world: WorldId) -> Result<bool, StorageError> {
        let path = self.control_path_v2(world, "background-seeding");
        if !path.exists() {
            return Ok(false);
        }
        let bytes = read_canonical_file(&path)?;
        Ok(bytes == b"1\n")
    }

    fn control_path_v2(&self, world: WorldId, name: &str) -> PathBuf {
        self.world_dir(world).join("metadata").join(name)
    }
}

/// Only a genuinely absent directory is an absent conflict namespace.
/// Paths of other types could conceal recovery roots that must stop GC.
fn checked_solo_conflict_directory_present(path: &std::path::Path) -> Result<bool, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(StorageError::SymlinkUnsupported(path.to_path_buf())),
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(StorageError::WorldMetadataMismatch),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error(path, source)),
    }
}

fn next_world_config_sequence(sequence: u64) -> Result<u64, StorageError> {
    sequence.checked_add(1).ok_or(StorageError::WorldMetadataMismatch)
}

fn same_recovery_base(a: &RecoveryBallotV1, b: &RecoveryBallotV1) -> bool {
    a.world_id == b.world_id
        && a.base_epoch == b.base_epoch
        && a.base_fencing_token == b.base_fencing_token
        && a.target_epoch == b.target_epoch
        && a.target_fencing_token == b.target_fencing_token
        && a.candidate_peer_id == b.candidate_peer_id
        && a.candidate_public_key == b.candidate_public_key
        && a.base_snapshot_hash == b.base_snapshot_hash
        && a.base_state_hash == b.base_state_hash
        && a.membership_hash == b.membership_hash
}

fn io_error(path: impl Into<PathBuf>, source: std::io::Error) -> StorageError {
    StorageError::Io { path: path.into(), source }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorldMetadataV1;
    use swarm_protocol::{
        AuthorityPolicyV1, EpochMode, EpochRecordV1, Hash32, MembershipPolicyV1, MembershipRecordV1, PeerId,
        RuntimeCompatibilityManifestV1, WorldGenesisV1, WorldMemberV1, WorldPresentationV1, WorldVisibilityV1,
        PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION,
    };

    fn test_world() -> (WorldGenesisV1, WorldId) {
        let genesis = WorldGenesisV1 {
            protocol_version: PROTOCOL_VERSION,
            minecraft_version: "1.21.8".into(),
            fabric_loader_version: "0.17.2".into(),
            compatibility_fingerprint: Hash32([9; 32]),
            creation_nonce: [8; 32],
            creator_public_key: [7; 32],
            initial_membership: vec![PeerId([6; 32])],
        };
        let world = genesis.world_id().unwrap();
        (genesis, world)
    }

    fn ballot(world: WorldId, candidate: u8, round: u64) -> RecoveryBallotV1 {
        let candidate_public_key = [candidate; 32];
        RecoveryBallotV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            base_epoch: 4,
            base_fencing_token: 8,
            target_epoch: 5,
            target_fencing_token: 9,
            round,
            candidate_peer_id: peer_id_from_public_key(&candidate_public_key),
            candidate_public_key,
            base_snapshot_hash: Hash32([3; 32]),
            base_state_hash: Hash32([4; 32]),
            membership_hash: Hash32([5; 32]),
            signature: Vec::new(),
        }
    }

    fn vote(ballot: &RecoveryBallotV1, voter: u8) -> RecoveryVoteV1 {
        let voter_public_key = [voter; 32];
        RecoveryVoteV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: ballot.world_id,
            ballot_hash: ballot.ballot_hash().unwrap(),
            base_epoch: ballot.base_epoch,
            target_epoch: ballot.target_epoch,
            round: ballot.round,
            candidate_peer_id: ballot.candidate_peer_id,
            voter_peer_id: peer_id_from_public_key(&voter_public_key),
            voter_public_key,
            signature: Vec::new(),
        }
    }

    fn bootstrap_membership(world: WorldId) -> MembershipRecordV1 {
        MembershipRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 0,
            sequence: 0,
            previous_membership_hash: None,
            members: vec![WorldMemberV1 {
                peer_id: PeerId([6; 32]),
                public_key: [6; 32],
                authority_eligible: true,
                banned: false,
            }],
            authority_peer_id: PeerId([6; 32]),
            authority_public_key: [6; 32],
            signature: Vec::new(),
        }
    }

    fn world_config(world: WorldId, authority: u8, sequence: u64, previous: Option<Hash32>) -> WorldConfigV1 {
        WorldConfigV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            sequence,
            previous_config_hash: previous,
            compatibility: RuntimeCompatibilityManifestV1 {
                minecraft_version: "1.21.8".into(),
                loader_id: "fabric".into(),
                loader_version: "0.17.2".into(),
                swarmcraft_protocol_version: PROTOCOL_VERSION,
                fabric_adapter_version: "0.2.0".into(),
                required_server_mods: Vec::new(),
                required_client_mods: Vec::new(),
                datapacks: Vec::new(),
            },
            visibility: WorldVisibilityV1::Private,
            authority_policy: AuthorityPolicyV1 { allow_solo_advancement: true, preferred_replication_factor: 3 },
            membership_policy: MembershipPolicyV1::InviteOnly,
            presentation: WorldPresentationV1 {
                name: "test".into(),
                description: String::new(),
                tags: Vec::new(),
                icon_hash: None,
                approximate_region: None,
            },
            authority_peer_id: PeerId([authority; 32]),
            authority_public_key: [authority; 32],
            signature: vec![authority; 64],
        }
    }

    #[test]
    fn recovery_promise_survives_restart_and_preserves_the_accepted_value() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let bob = ballot(world, 2, 1);
        assert_eq!(store.promise_recovery_ballot(&bob, &vote(&bob, 6)).unwrap(), RecoveryPromiseResult::Accepted);
        drop(store);

        let store = Storage::open(temp.path()).unwrap();
        let charlie = ballot(world, 3, 2);
        assert_eq!(
            store.promise_recovery_ballot(&charlie, &vote(&charlie, 6)).unwrap(),
            RecoveryPromiseResult::Rejected { highest_round: 1 }
        );
        let bob_round_two = ballot(world, 2, 2);
        assert_eq!(
            store.promise_recovery_ballot(&bob_round_two, &vote(&bob_round_two, 6)).unwrap(),
            RecoveryPromiseResult::Accepted
        );
    }

    #[test]
    fn visible_recovery_promise_requires_successful_sync_before_idempotent_vote() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let candidate = swarm_core::PeerIdentity::from_secret_bytes([2; 32]);
        let voter = swarm_core::PeerIdentity::from_secret_bytes([6; 32]);
        let mut ballot = ballot(world, 2, 1);
        swarm_core::sign_recovery_ballot(&candidate, &mut ballot).unwrap();
        let mut vote = vote(&ballot, 6);
        swarm_core::sign_recovery_vote(&voter, &mut vote).unwrap();
        let path = store.control_path_v2(world, "recovery-promise.postcard");
        let directory = path.parent().unwrap();
        crate::transaction::fail_next_directory_sync_for_test(directory);
        assert!(store.promise_recovery_ballot(&ballot, &vote).is_err());
        let visible = store.load_recovery_promise(world).unwrap();
        assert_eq!(visible.ballot, ballot);
        assert_eq!(visible.vote, vote);
        let bytes = fs::read(&path).unwrap();
        crate::transaction::fail_next_directory_sync_for_test(directory);
        assert!(store.promise_recovery_ballot(&ballot, &vote).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(store.promise_recovery_ballot(&ballot, &vote).unwrap(), RecoveryPromiseResult::Idempotent);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn higher_recovery_round_archives_exact_signed_votes_and_retries_after_interruption() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let candidate = swarm_core::PeerIdentity::from_secret_bytes([2; 32]);
        let voter = swarm_core::PeerIdentity::from_secret_bytes([6; 32]);
        let mut first = ballot(world, 2, 1);
        swarm_core::sign_recovery_ballot(&candidate, &mut first).unwrap();
        let mut first_vote = vote(&first, 6);
        swarm_core::sign_recovery_vote(&voter, &mut first_vote).unwrap();
        assert_eq!(store.promise_recovery_ballot(&first, &first_vote).unwrap(), RecoveryPromiseResult::Accepted);
        let path = store.control_path_v2(world, "recovery-promise.postcard");
        let bytes = fs::read(&path).unwrap();
        let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &bytes);
        let name = format!("recovery-promise-{hash}.postcard");
        let original = store.load_recovery_promise(world).unwrap();
        let mut second = first.clone();
        second.round = 2;
        swarm_core::sign_recovery_ballot(&candidate, &mut second).unwrap();
        let mut second_vote = vote(&second, 6);
        swarm_core::sign_recovery_vote(&voter, &mut second_vote).unwrap();

        // Simulate the durable archive-only interruption boundary without
        // changing the current vote or pretending a higher round was cast.
        {
            let _guard = store.lock_world_transaction(world).unwrap();
            store.archive_recovery_promise_locked(world, &original).unwrap();
        }
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        assert_eq!(store.load_recovery_promise(world).unwrap(), original);
        assert_eq!(store.promise_recovery_ballot(&second, &second_vote).unwrap(), RecoveryPromiseResult::Accepted);
        assert_eq!(store.read_history_locked(world, &name).unwrap(), Some(bytes.clone()));
        let archived: DurableRecoveryPromiseV1 = postcard::from_bytes(&bytes).unwrap();
        swarm_core::verify_recovery_ballot_signature(&archived.ballot).unwrap();
        swarm_core::verify_recovery_vote_signature(&archived.vote).unwrap();
        assert_eq!(archived.ballot, first);
        assert_eq!(archived.vote, first_vote);
        let second_bytes = fs::read(&path).unwrap();
        let second_hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &second_bytes);
        let second_name = format!("recovery-promise-{second_hash}.postcard");
        let mut third = second.clone();
        third.round = 3;
        swarm_core::sign_recovery_ballot(&candidate, &mut third).unwrap();
        let mut third_vote = vote(&third, 6);
        swarm_core::sign_recovery_vote(&voter, &mut third_vote).unwrap();
        assert_eq!(store.promise_recovery_ballot(&third, &third_vote).unwrap(), RecoveryPromiseResult::Accepted);
        assert_eq!(store.read_history_locked(world, &name).unwrap(), Some(bytes));
        assert_eq!(store.read_history_locked(world, &second_name).unwrap(), Some(second_bytes));
        assert_eq!(store.load_recovery_promise(world).unwrap().vote, third_vote);
    }

    #[test]
    fn higher_recovery_round_refuses_conflicting_archive_and_voter_identity() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let candidate = swarm_core::PeerIdentity::from_secret_bytes([2; 32]);
        let voter = swarm_core::PeerIdentity::from_secret_bytes([6; 32]);
        let other = swarm_core::PeerIdentity::from_secret_bytes([9; 32]);
        let mut first = ballot(world, 2, 1);
        swarm_core::sign_recovery_ballot(&candidate, &mut first).unwrap();
        let mut first_vote = vote(&first, 6);
        swarm_core::sign_recovery_vote(&voter, &mut first_vote).unwrap();
        store.promise_recovery_ballot(&first, &first_vote).unwrap();
        let path = store.control_path_v2(world, "recovery-promise.postcard");
        let bytes = fs::read(&path).unwrap();
        let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &bytes);
        let name = format!("recovery-promise-{hash}.postcard");
        let mut second = first.clone();
        second.round = 2;
        swarm_core::sign_recovery_ballot(&candidate, &mut second).unwrap();
        let mut second_vote = vote(&second, 6);
        swarm_core::sign_recovery_vote(&voter, &mut second_vote).unwrap();
        let mut wrong_voter = vote(&first, 9);
        swarm_core::sign_recovery_vote(&other, &mut wrong_voter).unwrap();
        assert_eq!(
            store.promise_recovery_ballot(&first, &wrong_voter).unwrap(),
            RecoveryPromiseResult::Rejected { highest_round: 1 }
        );
        let mut wrong_voter = vote(&second, 9);
        swarm_core::sign_recovery_vote(&other, &mut wrong_voter).unwrap();
        assert_eq!(
            store.promise_recovery_ballot(&second, &wrong_voter).unwrap(),
            RecoveryPromiseResult::Rejected { highest_round: 1 }
        );
        assert!(store.read_history_locked(world, &name).unwrap().is_none());
        // Existing conflicting archive bytes must never be overwritten,
        // nor may the current promise advance around that failure.
        {
            let _guard = store.lock_world_transaction(world).unwrap();
            store.archive_history_locked(world, &name, b"conflicting history").unwrap();
        }
        assert!(store.promise_recovery_ballot(&second, &second_vote).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(store.read_history_locked(world, &name).unwrap(), Some(b"conflicting history".to_vec()));
        assert_eq!(store.promise_recovery_ballot(&first, &first_vote).unwrap(), RecoveryPromiseResult::Idempotent);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_recovery_promise_is_not_missing_state() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let path = store.control_path_v2(world, "recovery-promise.postcard");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let target = path.with_extension("nonexistent");
        symlink(&target, &path).unwrap();

        let proposed = ballot(world, 2, 1);
        assert!(matches!(
            store.promise_recovery_ballot(&proposed, &vote(&proposed, 6)),
            Err(StorageError::SymlinkUnsupported(actual)) if actual == path
        ));
        assert_eq!(fs::read_link(&path).unwrap(), target);
    }

    #[test]
    fn corrupt_recovery_promise_cannot_be_overwritten_by_a_new_ballot() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let original = ballot(world, 2, 1);
        assert_eq!(
            store.promise_recovery_ballot(&original, &vote(&original, 6)).unwrap(),
            RecoveryPromiseResult::Accepted
        );

        let promise_path = store.control_path_v2(world, "recovery-promise.postcard");
        let corrupted = b"invalid durable recovery promise";
        fs::write(&promise_path, corrupted).unwrap();

        let competing = ballot(world, 3, 2);
        assert!(store.promise_recovery_ballot(&competing, &vote(&competing, 6)).is_err());
        assert_eq!(fs::read(&promise_path).unwrap(), corrupted);
    }

    #[test]
    fn recovery_promise_is_not_cleared_until_epoch_advances() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let candidate = swarm_core::PeerIdentity::from_secret_bytes([2; 32]);
        let voter = swarm_core::PeerIdentity::from_secret_bytes([6; 32]);
        let mut bob = ballot(world, 2, 1);
        swarm_core::sign_recovery_ballot(&candidate, &mut bob).unwrap();
        let mut signed_vote = vote(&bob, 6);
        swarm_core::sign_recovery_vote(&voter, &mut signed_vote).unwrap();
        store.promise_recovery_ballot(&bob, &signed_vote).unwrap();
        let persisted = store.load_recovery_promise(world).unwrap();
        assert!(!store.clear_recovery_promise_after_epoch_advance(world, 4).unwrap());
        // A caller-supplied integer cannot replace durable epoch evidence.
        assert!(store.clear_recovery_promise_after_epoch_advance(world, 5).is_err());
        let mut epoch = EpochRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch_number: 5,
            fencing_token: 8,
            previous_epoch_hash: None,
            base_state_hash: bob.base_state_hash,
            authority_peer_id: candidate.peer_id(),
            authority_public_key: candidate.public_key(),
            mode: EpochMode::Quorum,
            reason: "cleanup fixture".into(),
            signature: Vec::new(),
        };
        epoch.signature = candidate.sign(&epoch.signing_bytes().unwrap());
        // Simulate already-persisted historical state, not an ordinary
        // publication that would bypass the live recovery fence.
        assert!(store.save_epoch_record(&epoch).is_err());
        {
            let _guard = store.lock_world_transaction(world).unwrap();
            store.save_epoch_record_locked(&epoch).unwrap();
        }
        assert!(store.clear_recovery_promise_after_epoch_advance(world, 5).is_err());
        assert_eq!(store.load_recovery_promise(world).unwrap(), persisted);

        epoch.previous_epoch_hash = Some(epoch.record_hash().unwrap());
        epoch.epoch_number = 6;
        epoch.fencing_token = 9;
        epoch.signature = candidate.sign(&epoch.signing_bytes().unwrap());
        assert!(store.save_epoch_record(&epoch).is_err());
        {
            let _guard = store.lock_world_transaction(world).unwrap();
            store.save_epoch_record_locked(&epoch).unwrap();
        }
        assert!(store.clear_recovery_promise_after_epoch_advance(world, 5).is_err());
        assert!(store.clear_recovery_promise_after_epoch_advance(world, 6).unwrap());
        assert!(store.load_recovery_promise(world).is_err());
        let bytes = postcard::to_allocvec(&persisted).unwrap();
        let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &bytes);
        assert_eq!(
            store.read_history_locked(world, &format!("recovery-promise-{hash}.postcard")).unwrap(),
            Some(bytes)
        );
    }

    #[test]
    fn world_config_sequence_exhaustion_fails_closed() {
        assert_eq!(next_world_config_sequence(u64::MAX - 1).unwrap(), u64::MAX);
        assert!(next_world_config_sequence(u64::MAX).is_err());
    }

    #[test]
    fn world_config_authority_tracks_the_current_accepted_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let (genesis, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        store
            .create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: "test".into(),
                world_id: world,
                genesis,
            })
            .unwrap();
        store.save_membership_record(&bootstrap_membership(world)).unwrap();

        let first = world_config(world, 6, 1, None);
        store.save_world_config(&first).unwrap();
        assert_eq!(store.load_world_config(world).unwrap(), first);

        store
            .save_epoch_record(&EpochRecordV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: world,
                epoch_number: 1,
                previous_epoch_hash: None,
                base_state_hash: Hash32([8; 32]),
                authority_peer_id: PeerId([7; 32]),
                authority_public_key: [7; 32],
                mode: EpochMode::Recovery,
                fencing_token: 1,
                reason: "authority transition".into(),
                signature: vec![7; 64],
            })
            .unwrap();

        // Replaying the exact accepted value is a no-op even after authority changes.
        store.save_world_config(&first).unwrap();

        let previous = first.config_hash().unwrap();
        let stale_authority = world_config(world, 6, 2, Some(previous));
        assert!(store.save_world_config(&stale_authority).is_err());
        assert_eq!(store.load_world_config(world).unwrap(), first);

        let current_authority = world_config(world, 7, 2, Some(previous));
        store.save_world_config(&current_authority).unwrap();
        assert_eq!(store.load_world_config(world).unwrap(), current_authority);
        drop(store);
        let store = Storage::open(temp.path()).unwrap();
        assert_eq!(store.load_world_config_by_hash(world, previous).unwrap(), first);
        assert_eq!(
            store.load_world_config_by_hash(world, current_authority.config_hash().unwrap()).unwrap(),
            current_authority
        );
        assert!(store.load_world_config_by_hash(world, stale_authority.config_hash().unwrap()).is_err());
    }

    #[test]
    fn corrupt_world_config_cannot_be_reinitialized_from_sequence_one() {
        let temp = tempfile::tempdir().unwrap();
        let (genesis, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        store
            .create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: "test".into(),
                world_id: world,
                genesis,
            })
            .unwrap();
        store.save_membership_record(&bootstrap_membership(world)).unwrap();
        let initial = world_config(world, 6, 1, None);
        store.save_world_config(&initial).unwrap();
        let path = store.control_path_v2(world, "world-config.postcard");
        let corrupted = b"invalid signed world configuration";
        fs::write(&path, corrupted).unwrap();

        assert!(store.save_world_config(&initial).is_err());
        assert_eq!(fs::read(&path).unwrap(), corrupted);
    }

    #[test]
    fn corrupt_epoch_cannot_fall_back_to_bootstrap_world_config_authority() {
        let temp = tempfile::tempdir().unwrap();
        let (genesis, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        store
            .create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: "test".into(),
                world_id: world,
                genesis,
            })
            .unwrap();
        store.save_membership_record(&bootstrap_membership(world)).unwrap();
        let epoch_path = store.world_dir(world).join("metadata/epoch.postcard");
        let corrupted = b"invalid accepted epoch";
        fs::write(&epoch_path, corrupted).unwrap();

        let attempted = world_config(world, 6, 1, None);
        assert!(store.save_world_config(&attempted).is_err());
        assert_eq!(fs::read(&epoch_path).unwrap(), corrupted);
        assert!(store.load_world_config(world).is_err());
    }

    #[test]
    fn world_config_and_background_seeding_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let (genesis, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        store
            .create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: "test".into(),
                world_id: world,
                genesis,
            })
            .unwrap();
        store.save_membership_record(&bootstrap_membership(world)).unwrap();
        let config = world_config(world, 6, 1, None);
        store.save_world_config(&config).unwrap();
        assert_eq!(store.load_world_config(world).unwrap(), config);
        assert!(!store.background_seeding_enabled(world).unwrap());
        store.set_background_seeding(world, true).unwrap();
        assert!(store.background_seeding_enabled(world).unwrap());
    }

    #[test]
    fn solo_conflict_persistence_rejects_corrupt_existing_evidence_and_recovers_after_repair() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path()).unwrap();
        let branch = SoloBranchV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            base_snapshot_hash: Hash32([1; 32]),
            base_epoch: 4,
            head_snapshot_hash: Hash32([2; 32]),
            head_epoch: 5,
            head_sequence: 9,
            state_hash: Hash32([3; 32]),
            authority_peer_id: PeerId([4; 32]),
            authority_public_key: [4; 32],
            signature: vec![4; 64],
        };

        let path = store.preserve_solo_conflict(&branch).unwrap();
        assert_eq!(store.preserve_solo_conflict(&branch).unwrap(), path);
        let corrupted = b"not-a-durable-solo-conflict";
        fs::write(&path, corrupted).unwrap();
        assert!(store.preserve_solo_conflict(&branch).is_err());
        assert!(store.list_solo_conflicts(world).is_err());
        assert_eq!(fs::read(&path).unwrap(), corrupted);

        fs::remove_file(&path).unwrap();
        assert_eq!(store.preserve_solo_conflict(&branch).unwrap(), path);
        assert_eq!(store.list_solo_conflicts(world).unwrap(), vec![branch]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_solo_conflict_recovery_parent_rejects_reads_and_writes() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let store = Storage::open(temp.path().join("store")).unwrap();
        let recovery = store.world_dir(world).join("recovery");
        fs::create_dir_all(recovery.parent().unwrap()).unwrap();
        let external = temp.path().join("elsewhere");
        fs::create_dir_all(&external).unwrap();
        symlink(&external, &recovery).unwrap();

        assert!(matches!(
            store.list_solo_conflicts(world),
            Err(StorageError::SymlinkUnsupported(path)) if path == recovery
        ));
        let branch = SoloBranchV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            base_snapshot_hash: Hash32([1; 32]),
            base_epoch: 4,
            head_snapshot_hash: Hash32([2; 32]),
            head_epoch: 5,
            head_sequence: 9,
            state_hash: Hash32([3; 32]),
            authority_peer_id: PeerId([4; 32]),
            authority_public_key: [4; 32],
            signature: vec![4; 64],
        };
        assert!(store.preserve_solo_conflict(&branch).is_err());
        assert!(!external.join("solo-conflicts").exists());
        assert_eq!(fs::read_link(&recovery).unwrap(), external);
    }

    #[test]
    fn restored_durable_recovery_promise_resumes_without_losing_previous_ballot() {
        let temp = tempfile::tempdir().unwrap();
        let (_, world) = test_world();
        let storage = Storage::open(temp.path()).unwrap();
        let first = ballot(world, 2, 7);
        assert_eq!(storage.promise_recovery_ballot(&first, &vote(&first, 6)).unwrap(), RecoveryPromiseResult::Accepted);
        let original = storage.load_recovery_promise(world).unwrap();
        let original_bytes = postcard::to_allocvec(&original).unwrap();
        let path = storage.control_path_v2(world, "recovery-promise.postcard");
        fs::write(&path, b"corrupt-interrupted-promise").unwrap();

        let next = ballot(world, 2, 8);
        assert!(storage.promise_recovery_ballot(&next, &vote(&next, 6)).is_err());
        assert!(storage.clear_recovery_promise_after_epoch_advance(world, 5).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"corrupt-interrupted-promise");

        // A caller must repair the original evidence, not silently bootstrap.
        fs::write(&path, original_bytes).unwrap();
        assert_eq!(storage.load_recovery_promise(world).unwrap(), original);
        assert_eq!(storage.promise_recovery_ballot(&next, &vote(&next, 6)).unwrap(), RecoveryPromiseResult::Accepted);
        assert_eq!(storage.load_recovery_promise(world).unwrap().ballot.round, 8);
    }

    #[test]
    fn simultaneous_durable_recovery_promises_cannot_both_win_one_round() {
        use std::sync::{Arc, Barrier};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("store");
        let (_, world) = test_world();
        let barrier = Arc::new(Barrier::new(2));
        let results = std::thread::scope(|scope| {
            let handles = [2_u8, 3_u8]
                .into_iter()
                .map(|candidate| {
                    let barrier = Arc::clone(&barrier);
                    let root = &root;
                    scope.spawn(move || {
                        let storage = Storage::open(root).unwrap();
                        let ballot = ballot(world, candidate, 9);
                        let vote = vote(&ballot, 6);
                        barrier.wait();
                        storage.promise_recovery_ballot(&ballot, &vote).unwrap()
                    })
                })
                .collect::<Vec<_>>();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect::<Vec<_>>()
        });

        assert_eq!(results.iter().filter(|result| **result == RecoveryPromiseResult::Accepted).count(), 1);
        assert_eq!(
            results.iter().filter(|result| matches!(**result, RecoveryPromiseResult::Rejected { .. })).count(),
            1
        );
        let reopened = Storage::open(root).unwrap();
        assert_eq!(reopened.load_recovery_promise(world).unwrap().ballot.round, 9);
    }
}
