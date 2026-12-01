use crate::{
    transaction::{
        canonical_file_exists, durable_atomic_write, durable_create_once, durable_remove, read_canonical_file,
    },
    Storage, StorageError,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use swarm_protocol::{
    DiscoveryMembershipProofV1, EpochMode, EpochRecordV1, InviteV1, JoinRequestV1, MembershipCertificateV1,
    MembershipProposalV1, MembershipVoteV1, SleepRecordV1, TransferPhase, WorldId, MAX_INVITE_LIFETIME_MS,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableMembershipPromiseV1 {
    pub proposal: MembershipProposalV1,
    pub vote: MembershipVoteV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipPromiseResult {
    Accepted,
    Idempotent,
    Rejected,
}

impl Storage {
    pub fn promise_membership_proposal(
        &self,
        proposal: &MembershipProposalV1,
        vote: &MembershipVoteV1,
    ) -> Result<MembershipPromiseResult, StorageError> {
        let _guard = self.lock_world_transaction(proposal.proposed.world_id)?;
        self.promise_membership_proposal_locked(proposal, vote)
    }

    /// Exact-generation CAS for the operator's verified sleep boundary.
    /// The caller verifies signatures and history. This persists a vote,
    /// not a committed ban, and never bypasses joint consensus.
    pub fn promise_device_retirement(
        &self,
        expected_epoch: &EpochRecordV1,
        expected_sleep: &SleepRecordV1,
        proposal: &MembershipProposalV1,
        vote: &MembershipVoteV1,
    ) -> Result<MembershipPromiseResult, StorageError> {
        let world = proposal.proposed.world_id;
        let _guard = self.lock_world_transaction(world)?;
        if proposal.retired_device().is_none()
            || expected_epoch.world_id != world
            || expected_sleep.world_id != world
            || self.load_epoch_record(world)? != *expected_epoch
            || self.load_sleep_record(world)? != *expected_sleep
            || expected_sleep.epoch != expected_epoch.epoch_number
            || expected_sleep.fencing_token != expected_epoch.fencing_token
            || expected_sleep.authority_peer_id != expected_epoch.authority_peer_id
            || expected_sleep.authority_public_key != expected_epoch.authority_public_key
            || vote.voter_peer_id != expected_epoch.authority_peer_id
            || vote.voter_public_key != expected_epoch.authority_public_key
            || self
                .load_or_initialize_canonical_head_locked(world)?
                .head
                .is_none_or(|head| head.manifest_hash != expected_sleep.latest_snapshot_hash)
        {
            return Ok(MembershipPromiseResult::Rejected);
        }
        self.check_retirement_base_locked(proposal)?;
        self.promise_membership_proposal_locked(proposal, vote)
    }

    fn check_retirement_base_locked(&self, proposal: &MembershipProposalV1) -> Result<(), StorageError> {
        let world = proposal.proposed.world_id;
        let epoch = self.load_epoch_record(world)?;
        let current = self.load_membership_record(world)?;
        if current != proposal.previous
            || self.load_world_descriptor(world)?.members != current.members
            || epoch.mode == EpochMode::Solo
            || epoch.epoch_number != current.epoch
            || epoch.authority_peer_id != current.authority_peer_id
            || epoch.authority_public_key != current.authority_public_key
            || !current.members.iter().any(|m| {
                !m.banned
                    && m.authority_eligible
                    && m.peer_id == epoch.authority_peer_id
                    && m.public_key == epoch.authority_public_key
            })
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let generation = (epoch.epoch_number, epoch.fencing_token);
        match self.load_recovery_promise(world) {
            Ok(_) => return Err(StorageError::WorldMetadataMismatch),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match self.load_recovery_reservation(world) {
            Ok(_) => return Err(StorageError::WorldMetadataMismatch),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if self
            .load_recovery_certificates(world)?
            .iter()
            .flatten()
            .any(|certificate| (certificate.ballot.target_epoch, certificate.ballot.target_fencing_token) > generation)
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        match self.load_transfer_record(world) {
            Ok(transfer) => {
                let target = (transfer.next_epoch, transfer.next_fencing_token);
                if transfer.phase != TransferPhase::Committed
                    || target > generation
                    || (target == generation && transfer.to_peer_id != epoch.authority_peer_id)
                {
                    return Err(StorageError::WorldMetadataMismatch);
                }
            }
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(crate) fn pending_device_retirement_locked(
        &self,
        world: WorldId,
    ) -> Result<Option<DurableMembershipPromiseV1>, StorageError> {
        match self.load_membership_promise(world) {
            Ok(promise) => Ok(promise.proposal.retired_device().is_some().then_some(promise)),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn ensure_no_device_retirement_locked(&self, world: WorldId) -> Result<(), StorageError> {
        if self.pending_device_retirement_locked(world)?.is_some() {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(())
    }

    /// The caller verifies the invite, join request, membership, epoch and vote
    /// signatures. Serialize the fresh admission decision with issuer revocation.
    pub fn promise_join_membership_proposal(
        &self,
        proposal: &MembershipProposalV1,
        vote: &MembershipVoteV1,
        request: &JoinRequestV1,
    ) -> Result<MembershipPromiseResult, StorageError> {
        let world = proposal.proposed.world_id;
        if request.world_id != world || request.invite.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let _guard = self.lock_world_transaction(world)?;
        let current = self.validate_invite_authority_locked(&request.invite)?;
        if proposal.previous != current
            || vote.voter_peer_id != current.authority_peer_id
            || vote.voter_public_key != current.authority_public_key
            || request.joining_member.banned
            || current.members.iter().any(|member| member.peer_id == request.joining_member.peer_id)
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        let mut expected = current.members.clone();
        expected.push(request.joining_member.clone());
        expected.sort_by_key(|member| member.peer_id);
        if proposal.proposed.members != expected {
            return Err(StorageError::WorldMetadataMismatch);
        }
        if self.is_invite_revoked(&request.invite)? {
            return Err(StorageError::InviteRevoked);
        }
        let now: u64 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| StorageError::InviteExpired)?
            .as_millis()
            .try_into()
            .map_err(|_| StorageError::InviteExpired)?;
        if request.invite.expires_unix_ms <= now || request.invite.expires_unix_ms - now > MAX_INVITE_LIFETIME_MS {
            return Err(StorageError::InviteExpired);
        }
        self.promise_membership_proposal_locked(proposal, vote)
    }

    fn validate_invite_authority_locked(
        &self,
        invite: &InviteV1,
    ) -> Result<swarm_protocol::MembershipRecordV1, StorageError> {
        let current = self.load_membership_record(invite.world_id)?;
        let epoch = self.load_epoch_record(invite.world_id)?;
        if self.load_world(invite.world_id)?.genesis != invite.genesis
            || invite.genesis.world_id()? != invite.world_id
            || current.authority_peer_id != invite.inviter_peer_id
            || current.authority_public_key != invite.inviter_public_key
            || epoch.authority_peer_id != invite.inviter_peer_id
            || epoch.authority_public_key != invite.inviter_public_key
            || epoch.epoch_number != current.epoch
            || !current.members.iter().any(|member| {
                !member.banned
                    && member.peer_id == invite.inviter_peer_id
                    && member.public_key == invite.inviter_public_key
            })
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(current)
    }

    fn revoked_invite_path(&self, invite: &InviteV1) -> Result<PathBuf, StorageError> {
        // Keep markers in the already-durable metadata directory, without a
        // new directory whose creation would require another fsync boundary.
        Ok(self
            .world_dir(invite.world_id)
            .join("metadata")
            .join(format!("revoked-invite-{}.postcard", invite.record_hash()?)))
    }

    /// Any marker (including corrupt bytes) blocks admission. A symlink or
    /// unreadable marker is an error, not proof that a grant remains valid.
    pub fn is_invite_revoked(&self, invite: &InviteV1) -> Result<bool, StorageError> {
        canonical_file_exists(&self.revoked_invite_path(invite)?)
    }

    /// Only the authenticated current issuer may call this after verifying
    /// signatures. Never undo an already-promised membership transition.
    pub fn revoke_invite(&self, invite: &InviteV1) -> Result<bool, StorageError> {
        let _guard = self.lock_world_transaction(invite.world_id)?;
        self.validate_invite_authority_locked(invite)?;
        let path = self.revoked_invite_path(invite)?;
        if canonical_file_exists(&path)? {
            return Ok(false);
        }
        match self.load_membership_promise(invite.world_id) {
            Ok(_) => return Err(StorageError::InviteRevocationPrepared),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        durable_atomic_write(&path, &postcard::to_allocvec(&invite.record_hash()?)?)?;
        Ok(true)
    }

    fn promise_membership_proposal_locked(
        &self,
        proposal: &MembershipProposalV1,
        vote: &MembershipVoteV1,
    ) -> Result<MembershipPromiseResult, StorageError> {
        if self.first_contact_replay_pinned_locked(proposal.proposed.world_id)? {
            return Ok(MembershipPromiseResult::Rejected);
        }
        if !proposal.validate_shape()? || !vote.matches_proposal(proposal)? {
            return Ok(MembershipPromiseResult::Rejected);
        }
        self.ensure_recovery_evidence_superseded_locked(proposal.proposed.world_id)?;
        // A durable promise cannot be discarded simply because its on-disk
        // representation is corrupt or unreadable. Only NotFound is absence.
        let existing = match self.load_membership_promise(proposal.proposed.world_id) {
            Ok(promise) => Some(promise),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(existing) = existing.as_ref() {
            if existing.proposal.proposal_hash()? == proposal.proposal_hash()? {
                return Ok(MembershipPromiseResult::Idempotent);
            }
            return Ok(MembershipPromiseResult::Rejected);
        }
        if proposal.retired_device().is_some() {
            self.check_retirement_base_locked(proposal)?;
        }
        let promise = DurableMembershipPromiseV1 { proposal: proposal.clone(), vote: vote.clone() };
        durable_atomic_write(
            &self.world_dir(proposal.proposed.world_id).join("metadata/membership-promise.postcard"),
            &postcard::to_allocvec(&promise)?,
        )?;
        Ok(MembershipPromiseResult::Accepted)
    }

    pub fn load_membership_promise(&self, world: WorldId) -> Result<DurableMembershipPromiseV1, StorageError> {
        let path = self.world_dir(world).join("metadata/membership-promise.postcard");
        let bytes = read_canonical_file(&path)?;
        let promise: DurableMembershipPromiseV1 = postcard::from_bytes(&bytes)?;
        if promise.proposal.proposed.world_id != world || !promise.vote.matches_proposal(&promise.proposal)? {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(promise)
    }

    pub fn clear_membership_promise_after_commit(
        &self,
        world: WorldId,
        committed_hash: swarm_protocol::Hash32,
    ) -> Result<bool, StorageError> {
        let _guard = self.lock_world_transaction(world)?;
        let promise = match self.load_membership_promise(world) {
            Ok(promise) => promise,
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if promise.proposal.proposed.record_hash()? != committed_hash {
            return Ok(false);
        }
        if promise.proposal.retired_device().is_some()
            && (self.load_membership_record(world)? != promise.proposal.proposed
                || self.load_world_descriptor(world)?.members != promise.proposal.proposed.members
                || self.load_membership_certificate(world)?.proposal != promise.proposal)
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        durable_remove(&self.world_dir(world).join("metadata/membership-promise.postcard"))?;
        Ok(true)
    }

    pub fn save_membership_certificate(&self, certificate: &MembershipCertificateV1) -> Result<(), StorageError> {
        let world = certificate.proposal.proposed.world_id;
        let _guard = self.lock_world_transaction(world)?;
        if self.first_contact_replay_pinned_locked(world)? {
            return if self.load_membership_certificate(world)? == *certificate {
                Ok(())
            } else {
                Err(StorageError::WorldMetadataMismatch)
            };
        }
        if self.pending_device_retirement_locked(world)?.is_some_and(|promise| promise.proposal != certificate.proposal)
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        if certificate.proposal.retired_device().is_some()
            && self.load_membership_record(world)? != certificate.proposal.proposed
        {
            self.check_retirement_base_locked(&certificate.proposal)?;
        }
        let encoded = postcard::to_allocvec(certificate)?;
        self.archive_membership_certificate_locked(certificate, &encoded)?;
        durable_atomic_write(&self.world_dir(world).join("metadata/membership-certificate.postcard"), &encoded)
    }

    pub(crate) fn archive_membership_certificate_locked(
        &self,
        certificate: &MembershipCertificateV1,
        encoded: &[u8],
    ) -> Result<(), StorageError> {
        let world = certificate.proposal.proposed.world_id;
        let history_path = self
            .world_dir(world)
            .join("metadata/membership-certificates")
            .join(format!("{:020}.postcard", certificate.proposal.proposed.sequence));
        if !durable_create_once(&history_path, encoded)? && read_canonical_file(&history_path)? != encoded {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(())
    }

    /// Archive a fully signature/quorum-verified first-contact proof. The
    /// caller MUST verify signatures and invitation binding before invoking.
    /// Never write the canonical current membership or certificate pointer:
    /// only the independently validated joint commit may install them.
    pub fn archive_join_membership_history(&self, proof: &DiscoveryMembershipProofV1) -> Result<(), StorageError> {
        let world = proof.world_id;
        let _guard = self.lock_world_transaction(world)?;
        let pending = self.load_pending_join(world)?;
        if pending.invite.genesis != proof.genesis
            || self.load_world(world)?.genesis != proof.genesis
            || proof.initial_membership.world_id != world
            || proof.current_membership.world_id != world
            || proof.initial_membership.sequence != 0
            || proof.initial_membership.previous_membership_hash.is_some()
        {
            return Err(StorageError::WorldMetadataMismatch);
        }
        self.archive_membership_locked(&proof.initial_membership)?;
        for certificate in &proof.membership_certificates {
            if certificate.proposal.previous.world_id != world || certificate.proposal.proposed.world_id != world {
                return Err(StorageError::WorldMetadataMismatch);
            }
            self.archive_membership_locked(&certificate.proposal.previous)?;
            self.archive_membership_locked(&certificate.proposal.proposed)?;
            self.archive_membership_certificate_locked(certificate, &postcard::to_allocvec(certificate)?)?;
        }
        self.archive_membership_locked(&proof.current_membership)?;
        Ok(())
    }

    pub fn load_membership_certificate_chain(
        &self,
        world: WorldId,
    ) -> Result<Vec<MembershipCertificateV1>, StorageError> {
        self.ensure_stale_publication_clear(world)?;
        let directory = self.world_dir(world).join("metadata/membership-certificates");
        let mut paths = match fs::read_dir(&directory) {
            Ok(entries) => entries
                .map(|entry| entry.map(|value| value.path()).map_err(|error| io_error(&directory, error)))
                .collect::<Result<Vec<_>, _>>()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(io_error(&directory, error)),
        };
        paths.retain(|path| path.extension().is_some_and(|value| value == "postcard"));
        paths.sort();
        let mut certificates = Vec::with_capacity(paths.len());
        for path in paths {
            let bytes = read_canonical_file(&path)?;
            let certificate: MembershipCertificateV1 = postcard::from_bytes(&bytes)?;
            if certificate.proposal.proposed.world_id != world {
                return Err(StorageError::WorldMetadataMismatch);
            }
            certificates.push(certificate);
        }
        if certificates.is_empty() {
            if let Ok(latest) = self.load_membership_certificate(world) {
                certificates.push(latest);
            }
        }
        Ok(certificates)
    }

    pub fn load_membership_certificate(&self, world: WorldId) -> Result<MembershipCertificateV1, StorageError> {
        self.ensure_stale_publication_clear(world)?;
        let path = self.world_dir(world).join("metadata/membership-certificate.postcard");
        let bytes = read_canonical_file(&path)?;
        let certificate: MembershipCertificateV1 = postcard::from_bytes(&bytes)?;
        if certificate.proposal.proposed.world_id != world {
            return Err(StorageError::WorldMetadataMismatch);
        }
        Ok(certificate)
    }
}

fn io_error(path: impl Into<PathBuf>, source: std::io::Error) -> StorageError {
    StorageError::Io { path: path.into(), source }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarm_protocol::{Hash32, MembershipRecordV1, PeerId, WorldMemberV1, PROTOCOL_VERSION};

    fn member(id: u8) -> WorldMemberV1 {
        WorldMemberV1 { peer_id: PeerId([id; 32]), public_key: [id; 32], authority_eligible: true, banned: false }
    }

    fn proposal(world: WorldId, new_peer: u8) -> MembershipProposalV1 {
        let previous = MembershipRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 1,
            sequence: 1,
            previous_membership_hash: None,
            members: vec![member(1)],
            authority_peer_id: PeerId([1; 32]),
            authority_public_key: [1; 32],
            signature: vec![1],
        };
        let proposed = MembershipRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 1,
            sequence: 2,
            previous_membership_hash: Some(previous.record_hash().unwrap()),
            members: vec![member(1), member(new_peer)],
            authority_peer_id: PeerId([1; 32]),
            authority_public_key: [1; 32],
            signature: vec![2],
        };
        MembershipProposalV1 { previous, proposed }
    }

    fn vote(proposal: &MembershipProposalV1) -> MembershipVoteV1 {
        MembershipVoteV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: proposal.proposed.world_id,
            previous_membership_hash: proposal.previous.record_hash().unwrap(),
            proposed_membership_hash: proposal.proposed.record_hash().unwrap(),
            proposed_sequence: proposal.proposed.sequence,
            voter_peer_id: PeerId([1; 32]),
            voter_public_key: [1; 32],
            signature: vec![3],
        }
    }

    #[cfg(unix)]
    #[test]
    fn dangling_membership_promise_cannot_be_replaced() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([8; 32]);
        let path = store.world_dir(world).join("metadata/membership-promise.postcard");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let missing = path.with_extension("missing");
        symlink(&missing, &path).unwrap();

        let attempt = proposal(world, 2);
        assert!(matches!(
            store.promise_membership_proposal(&attempt, &vote(&attempt)),
            Err(StorageError::SymlinkUnsupported(actual)) if actual == path
        ));
        assert_eq!(fs::read_link(&path).unwrap(), missing);
    }

    #[test]
    fn corrupt_membership_promise_cannot_be_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([8; 32]);
        let first = proposal(world, 2);
        assert_eq!(
            store.promise_membership_proposal(&first, &vote(&first)).unwrap(),
            MembershipPromiseResult::Accepted
        );

        let path = store.world_dir(world).join("metadata/membership-promise.postcard");
        let corrupted = b"invalid durable membership promise";
        fs::write(&path, corrupted).unwrap();

        let competing = proposal(world, 3);
        assert!(store.promise_membership_proposal(&competing, &vote(&competing)).is_err());
        assert_eq!(fs::read(&path).unwrap(), corrupted);
    }

    #[test]
    fn promise_is_durable_and_cannot_switch_proposals() {
        let temp = tempfile::tempdir().unwrap();
        let store = Storage::open(temp.path()).unwrap();
        let world = WorldId([7; 32]);
        let first = proposal(world, 2);
        assert_eq!(
            store.promise_membership_proposal(&first, &vote(&first)).unwrap(),
            MembershipPromiseResult::Accepted
        );
        drop(store);

        let store = Storage::open(temp.path()).unwrap();
        assert_eq!(
            store.promise_membership_proposal(&first, &vote(&first)).unwrap(),
            MembershipPromiseResult::Idempotent
        );
        let conflicting = proposal(world, 3);
        assert_eq!(
            store.promise_membership_proposal(&conflicting, &vote(&conflicting)).unwrap(),
            MembershipPromiseResult::Rejected
        );
        assert!(!store.clear_membership_promise_after_commit(world, Hash32([0; 32])).unwrap());
        assert!(store.clear_membership_promise_after_commit(world, first.proposed.record_hash().unwrap()).unwrap());
    }
}
