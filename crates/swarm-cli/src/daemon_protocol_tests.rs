use super::*;
use swarm_core::{sign_world_config, PeerIdentity};
use swarm_protocol::{
    AuthorityPolicyV1, EpochMode, EpochRecordV1, Hash32, MembershipPolicyV1, MembershipRecordV1,
    RuntimeCompatibilityManifestV1, WorldConfigV1, WorldGenesisV1, WorldMemberV1, WorldPresentationV1,
    WorldVisibilityV1, PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION,
};
use swarm_storage::{SnapshotContext, WorldMetadataV1};

struct Fixture {
    _temp: tempfile::TempDir,
    storage: Storage,
    authority: PeerIdentity,
    member: PeerIdentity,
    world: WorldId,
    compatibility: RuntimeCompatibilityManifestV1,
}

fn member(identity: &PeerIdentity) -> WorldMemberV1 {
    WorldMemberV1 {
        peer_id: identity.peer_id(),
        public_key: identity.public_key(),
        authority_eligible: true,
        banned: false,
    }
}

fn fixture() -> Fixture {
    fixture_with_extra_member(None)
}

fn fixture_with_extra_member(extra: Option<&PeerIdentity>) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let storage = Storage::open(temp.path()).unwrap();
    let authority = PeerIdentity::from_secret_bytes([41; 32]);
    let member_identity = PeerIdentity::from_secret_bytes([42; 32]);
    let compatibility = RuntimeCompatibilityManifestV1 {
        minecraft_version: "1.21.8".into(),
        loader_id: "fabric".into(),
        loader_version: "0.17.2".into(),
        swarmcraft_protocol_version: PROTOCOL_VERSION,
        fabric_adapter_version: "0.5.0".into(),
        required_server_mods: Vec::new(),
        required_client_mods: Vec::new(),
        datapacks: Vec::new(),
    };
    let mut initial_membership = vec![authority.peer_id(), member_identity.peer_id()];
    if let Some(extra) = extra {
        initial_membership.push(extra.peer_id());
    }
    initial_membership.sort();
    let genesis = WorldGenesisV1 {
        protocol_version: PROTOCOL_VERSION,
        minecraft_version: "1.21.8".into(),
        fabric_loader_version: "0.17.2".into(),
        compatibility_fingerprint: compatibility.fingerprint().unwrap(),
        creation_nonce: [43; 32],
        creator_public_key: authority.public_key(),
        initial_membership,
    };
    let world = genesis.world_id().unwrap();
    storage
        .create_world(&WorldMetadataV1 {
            storage_schema_version: STORAGE_SCHEMA_VERSION,
            display_name: "daemon acceptance".into(),
            world_id: world,
            genesis,
        })
        .unwrap();

    let mut members = vec![member(&authority), member(&member_identity)];
    if let Some(extra) = extra {
        members.push(member(extra));
    }
    members.sort_by_key(|value| value.peer_id);
    storage
        .save_world_descriptor(&WorldDescriptorV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            compatibility_fingerprint: compatibility.fingerprint().unwrap(),
            members: members.clone(),
            preferred_replication_factor: 2,
        })
        .unwrap();
    let mut membership = MembershipRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        epoch: 0,
        sequence: 0,
        previous_membership_hash: None,
        members,
        authority_peer_id: authority.peer_id(),
        authority_public_key: authority.public_key(),
        signature: Vec::new(),
    };
    authority.sign_membership(&mut membership).unwrap();
    storage.save_membership_record(&membership).unwrap();
    let mut initial_epoch = EpochRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        epoch_number: 0,
        previous_epoch_hash: None,
        base_state_hash: Hash32([44; 32]),
        authority_peer_id: authority.peer_id(),
        authority_public_key: authority.public_key(),
        mode: EpochMode::Quorum,
        fencing_token: 0,
        reason: "fixture".into(),
        signature: Vec::new(),
    };
    initial_epoch.signature = authority.sign(&initial_epoch.signing_bytes().unwrap());
    storage.save_epoch_record(&initial_epoch).unwrap();

    Fixture { _temp: temp, storage, authority, member: member_identity, world, compatibility }
}

fn config(fixture: &Fixture, signer: &PeerIdentity) -> WorldConfigV1 {
    let mut config = WorldConfigV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        sequence: 1,
        previous_config_hash: None,
        compatibility: fixture.compatibility.clone(),
        visibility: WorldVisibilityV1::Private,
        authority_policy: AuthorityPolicyV1 { allow_solo_advancement: true, preferred_replication_factor: 2 },
        membership_policy: MembershipPolicyV1::InviteOnly,
        presentation: WorldPresentationV1 {
            name: "daemon acceptance".into(),
            description: String::new(),
            tags: Vec::new(),
            icon_hash: None,
            approximate_region: None,
        },
        authority_peer_id: signer.peer_id(),
        authority_public_key: signer.public_key(),
        signature: Vec::new(),
    };
    sign_world_config(signer, &mut config).unwrap();
    config
}

fn signed_join(
    fixture: &Fixture,
    expires_unix_ms: u64,
) -> (swarm_protocol::JoinRequestV1, MembershipProposalV1, MembershipVoteV1) {
    let joining = PeerIdentity::from_secret_bytes([69; 32]);
    let mut invite = swarm_protocol::InviteV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        display_name: "test".into(),
        genesis: fixture.storage.load_world(fixture.world).unwrap().genesis,
        inviter_peer_id: fixture.authority.peer_id(),
        inviter_public_key: fixture.authority.public_key(),
        bootstrap_addrs: Vec::new(),
        expires_unix_ms,
        nonce: [70; 32],
        signature: Vec::new(),
    };
    fixture.authority.sign_invite(&mut invite).unwrap();
    let mut request = swarm_protocol::JoinRequestV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        invite,
        joining_member: member(&joining),
        nonce: [71; 32],
        signature: Vec::new(),
    };
    joining.sign_join_request(&mut request).unwrap();
    let previous = fixture.storage.load_membership_record(fixture.world).unwrap();
    let mut proposed = previous.clone();
    proposed.sequence += 1;
    proposed.previous_membership_hash = Some(previous.record_hash().unwrap());
    proposed.members.push(request.joining_member.clone());
    proposed.members.sort_by_key(|member| member.peer_id);
    fixture.authority.sign_membership(&mut proposed).unwrap();
    let proposal = MembershipProposalV1 { previous, proposed };
    let vote = sign_membership_vote(&fixture.authority, &proposal).unwrap();
    (request, proposal, vote)
}

#[test]
fn join_denial_is_diagnostic_and_bound_to_the_exact_request() {
    let fixture = fixture();
    let (request, _, _) = signed_join(&fixture, unix_millis().unwrap() + 60_000);
    let storage = &fixture.storage;
    storage.save_pending_join(&request).unwrap();
    let hash = request.invite.record_hash().unwrap();
    let issuer = request.invite.inviter_peer_id;
    assert!(!storage
        .record_pending_join_denial(
            fixture.world,
            fixture.member.peer_id(),
            hash,
            request.nonce,
            JoinDenialReason::Revoked
        )
        .unwrap());
    assert!(!storage
        .record_pending_join_denial(fixture.world, issuer, Hash32([1; 32]), request.nonce, JoinDenialReason::Revoked)
        .unwrap());
    assert!(!storage
        .record_pending_join_denial(fixture.world, issuer, hash, [1; 32], JoinDenialReason::Revoked)
        .unwrap());
    assert_eq!(storage.pending_join_denial(&request).unwrap(), None);
    assert!(storage
        .record_pending_join_denial(fixture.world, issuer, hash, request.nonce, JoinDenialReason::Revoked)
        .unwrap());
    let reopened = Storage::open(fixture._temp.path()).unwrap();
    assert_eq!(reopened.pending_join_denial(&request).unwrap(), Some(JoinDenialReason::Revoked));
    assert_eq!(reopened.load_pending_join(fixture.world).unwrap(), request);
    let mut replacement = request.clone();
    replacement.nonce = [2; 32];
    reopened.save_pending_join(&replacement).unwrap();
    assert_eq!(reopened.pending_join_denial(&replacement).unwrap(), None);
    assert!(!reopened
        .record_pending_join_denial(fixture.world, issuer, hash, request.nonce, JoinDenialReason::Revoked)
        .unwrap());
    reopened.clear_pending_join(fixture.world).unwrap();
    assert!(!reopened
        .record_pending_join_denial(fixture.world, issuer, hash, replacement.nonce, JoinDenialReason::Revoked)
        .unwrap());
}

#[test]
fn removed_peer_cannot_be_authorized_by_a_stale_descriptor() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let world = fixture.world;
    let peer = fixture.member.peer_id();
    assert!(authorize_committed_member(storage, world, peer).is_ok());
    let previous = storage.load_membership_record(world).unwrap();
    let mut proposed = previous.clone();
    proposed.sequence += 1;
    proposed.previous_membership_hash = Some(previous.record_hash().unwrap());
    proposed.members.retain(|member| member.peer_id != peer);
    fixture.authority.sign_membership(&mut proposed).unwrap();
    let proposal = MembershipProposalV1 { previous, proposed: proposed.clone() };
    let certificate = MembershipCertificateV1 {
        votes: vec![
            sign_membership_vote(&fixture.authority, &proposal).unwrap(),
            sign_membership_vote(&fixture.member, &proposal).unwrap(),
        ],
        proposal,
    };
    validate_membership_certificate_signatures(&certificate).unwrap();
    storage.save_membership_certificate(&certificate).unwrap();
    // Simulate the durable membership write winning the race with the
    // descriptor update. Even the stale descriptor cannot grant access.
    storage.save_membership_record(&proposed).unwrap();
    assert!(storage.load_world_descriptor(world).unwrap().member(peer).is_some());
    assert!(authorize_member(storage, world, peer).is_err());
    assert!(authorize_committed_member(storage, world, peer).is_err());
    assert!(authorize_committed_member(storage, world, fixture.authority.peer_id()).is_err());
    apply_membership_certificate(storage, &certificate).unwrap();
    assert!(authorize_committed_member(storage, world, fixture.authority.peer_id()).is_ok());
    assert!(authorize_committed_member(storage, world, peer).is_err());
}

#[test]
fn revoked_invitation_denies_fresh_prepare_after_restart() {
    let fixture = fixture();
    let (request, proposal, vote) = signed_join(&fixture, unix_millis().unwrap() + 60_000);
    assert!(fixture.storage.revoke_invite(&request.invite).unwrap());
    assert!(!fixture.storage.revoke_invite(&request.invite).unwrap());
    let reopened = Storage::open(fixture._temp.path()).unwrap();
    assert!(reopened.is_invite_revoked(&request.invite).unwrap());
    assert!(matches!(
        reopened.promise_join_membership_proposal(&proposal, &vote, &request),
        Err(StorageError::InviteRevoked)
    ));
    assert!(load_optional_membership_promise(&reopened, fixture.world).unwrap().is_none());
    assert_eq!(reopened.load_membership_record(fixture.world).unwrap(), proposal.previous);
}

#[test]
fn expired_invitation_cannot_prepare_and_revocation_cannot_erase_a_promise() {
    let fixture = fixture();
    let (expired, proposal, vote) = signed_join(&fixture, unix_millis().unwrap() - 1);
    assert!(matches!(
        fixture.storage.promise_join_membership_proposal(&proposal, &vote, &expired),
        Err(StorageError::InviteExpired)
    ));
    let (valid, proposal, vote) = signed_join(&fixture, unix_millis().unwrap() + 60_000);
    assert_eq!(
        fixture.storage.promise_join_membership_proposal(&proposal, &vote, &valid).unwrap(),
        MembershipPromiseResult::Accepted
    );
    assert!(matches!(fixture.storage.revoke_invite(&valid.invite), Err(StorageError::InviteRevocationPrepared)));
    let reopened = Storage::open(fixture._temp.path()).unwrap();
    assert!(!reopened.is_invite_revoked(&valid.invite).unwrap());
    assert_eq!(reopened.load_membership_promise(fixture.world).unwrap().proposal, proposal);
}

#[test]
fn corrupt_membership_prepare_blocks_authority_and_recovery_transitions() {
    let fixture = fixture();
    assert!(ensure_no_membership_prepare(&fixture.storage, fixture.world).is_ok());

    let path = fixture.storage.world_dir(fixture.world).join("metadata/membership-promise.postcard");
    let corrupted = b"invalid membership prepare";
    std::fs::write(&path, corrupted).unwrap();

    assert!(ensure_no_membership_prepare(&fixture.storage, fixture.world).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), corrupted);
}

#[test]
fn daemon_rejects_valid_non_authority_world_config() {
    let fixture = fixture();
    let malicious = config(&fixture, &fixture.member);
    verify_world_config_signature(&malicious).unwrap();
    assert!(authorize_world_config_current_authority(&fixture.storage, fixture.member.peer_id(), &malicious).is_err());

    let legitimate = config(&fixture, &fixture.authority);
    assert!(
        authorize_world_config_current_authority(&fixture.storage, fixture.authority.peer_id(), &legitimate).is_ok()
    );
}

#[test]
fn daemon_rejects_wrong_parent_and_same_sequence_snapshot_conflicts() {
    let fixture = fixture();
    let source = fixture._temp.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"one").unwrap();
    let mut current = fixture
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world: fixture.world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut current).unwrap();
    fixture.storage.commit_snapshot(&current).unwrap();
    assert!(authorize_manifest(&fixture.storage, fixture.authority.peer_id(), &current).is_ok());

    let mut wrong_parent = current.clone();
    wrong_parent.snapshot_number = 2;
    wrong_parent.sequence = 2;
    wrong_parent.previous_snapshot_hash = Some(Hash32([99; 32]));
    wrong_parent.signature.clear();
    fixture.authority.sign_snapshot(&mut wrong_parent).unwrap();
    assert!(authorize_manifest(&fixture.storage, fixture.authority.peer_id(), &wrong_parent).is_err());

    let mut same_sequence_conflict = current.clone();
    same_sequence_conflict.snapshot_number = 2;
    same_sequence_conflict.previous_snapshot_hash = Some(current.manifest_hash().unwrap());
    same_sequence_conflict.signature.clear();
    fixture.authority.sign_snapshot(&mut same_sequence_conflict).unwrap();
    assert!(authorize_manifest(&fixture.storage, fixture.authority.peer_id(), &same_sequence_conflict).is_err());
}

#[test]
fn recovery_candidate_requires_runtime_mod_and_conflict_readiness() {
    let fixture = fixture();
    let fingerprint = fixture.compatibility.fingerprint().unwrap();
    let mut capability = HostCapabilityV1 {
        world_id: fixture.world,
        compatibility_fingerprint: fingerprint,
        runtime: HostRuntimeReadinessV1::Ready,
        server_mods: ServerModsReadinessV1::Ready,
        conflict_free: true,
        recovery_quorum_without_authority: true,
    };
    assert!(host_capability_ready(&capability, fixture.world, fingerprint));

    capability.runtime = HostRuntimeReadinessV1::Unverified;
    assert!(!host_capability_ready(&capability, fixture.world, fingerprint));
    capability.runtime = HostRuntimeReadinessV1::Ready;
    capability.server_mods = ServerModsReadinessV1::Missing;
    assert!(!host_capability_ready(&capability, fixture.world, fingerprint));
    capability.server_mods = ServerModsReadinessV1::Ready;
    capability.conflict_free = false;
    assert!(!host_capability_ready(&capability, fixture.world, fingerprint));
    capability.conflict_free = true;
    capability.compatibility_fingerprint = Hash32([91; 32]);
    assert!(!host_capability_ready(&capability, fixture.world, fingerprint));
}

#[test]
fn quorum_wake_is_bound_to_the_signed_sleep_generation_and_exact_snapshot() {
    let fixture = fixture();
    let source = fixture._temp.path().join("sleep-source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"sleep-boundary").unwrap();
    let mut latest = fixture
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world: fixture.world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut latest).unwrap();
    fixture.storage.commit_snapshot(&latest).unwrap();
    let epoch = fixture.storage.load_epoch_record(fixture.world).unwrap();
    let mut sleep = SleepRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        latest_snapshot_hash: latest.manifest_hash().unwrap(),
        epoch: epoch.epoch_number,
        fencing_token: epoch.fencing_token,
        authority_peer_id: fixture.authority.peer_id(),
        authority_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    fixture.authority.sign_sleep_record(&mut sleep).unwrap();

    assert!(validate_sleep_recovery_base(&sleep, &epoch, &latest).is_ok());

    let mut stale_generation = sleep.clone();
    stale_generation.fencing_token = stale_generation.fencing_token.saturating_add(1);
    fixture.authority.sign_sleep_record(&mut stale_generation).unwrap();
    assert!(validate_sleep_recovery_base(&stale_generation, &epoch, &latest).is_err());

    let mut wrong_snapshot = sleep;
    wrong_snapshot.latest_snapshot_hash = Hash32([92; 32]);
    fixture.authority.sign_sleep_record(&mut wrong_snapshot).unwrap();
    assert!(validate_sleep_recovery_base(&wrong_snapshot, &epoch, &latest).is_err());
}

fn signed_recovery_ballot_and_vote(fixture: &Fixture) -> (RecoveryBallotV1, RecoveryVoteV1) {
    let membership = fixture.storage.load_membership_record(fixture.world).unwrap();
    let mut ballot = RecoveryBallotV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        base_epoch: 0,
        base_fencing_token: 0,
        target_epoch: 1,
        target_fencing_token: 1,
        round: 7,
        candidate_peer_id: fixture.authority.peer_id(),
        candidate_public_key: fixture.authority.public_key(),
        base_snapshot_hash: Hash32([67; 32]),
        base_state_hash: Hash32([44; 32]),
        membership_hash: membership.record_hash().unwrap(),
        signature: Vec::new(),
    };
    sign_recovery_ballot(&fixture.authority, &mut ballot).unwrap();
    let mut vote = RecoveryVoteV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        ballot_hash: ballot.ballot_hash().unwrap(),
        base_epoch: ballot.base_epoch,
        target_epoch: ballot.target_epoch,
        round: ballot.round,
        candidate_peer_id: ballot.candidate_peer_id,
        voter_peer_id: fixture.authority.peer_id(),
        voter_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    sign_recovery_vote(&fixture.authority, &mut vote).unwrap();
    (ballot, vote)
}

#[test]
fn recovery_vote_write_rechecks_signed_canonical_base_and_local_voter() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let world = fixture.world;
    let source = fixture._temp.path().join("vote-cas");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"canonical base").unwrap();
    let mut base = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut base).unwrap();
    storage.commit_snapshot(&base).unwrap();
    let prior = storage.load_epoch_record(world).unwrap();
    let (mut ballot, mut vote) = signed_recovery_ballot_and_vote(&fixture);
    ballot.base_snapshot_hash = base.manifest_hash().unwrap();
    ballot.base_state_hash = base.state_root;
    sign_recovery_ballot(&fixture.authority, &mut ballot).unwrap();
    vote.ballot_hash = ballot.ballot_hash().unwrap();
    sign_recovery_vote(&fixture.authority, &mut vote).unwrap();

    let mut invalid_vote = vote.clone();
    invalid_vote.signature[0] ^= 1;
    assert!(storage.promise_recovery_ballot_at(&prior, &ballot, &invalid_vote).is_err());
    assert!(storage.load_recovery_promise(world).is_err());
    let (mut stale_ballot, mut stale_vote) = signed_recovery_ballot_and_vote(&fixture);
    stale_ballot.base_snapshot_hash = Hash32([87; 32]);
    sign_recovery_ballot(&fixture.authority, &mut stale_ballot).unwrap();
    stale_vote.ballot_hash = stale_ballot.ballot_hash().unwrap();
    sign_recovery_vote(&fixture.authority, &mut stale_vote).unwrap();
    assert!(storage.promise_recovery_ballot_at(&prior, &stale_ballot, &stale_vote).is_err());
    assert!(storage.load_recovery_promise(world).is_err());

    let descriptor = storage.load_world_descriptor(world).unwrap();
    let mut different_roster = descriptor.clone();
    different_roster.members.retain(|member| member.peer_id != fixture.member.peer_id());
    storage.save_world_descriptor(&different_roster).unwrap();
    assert!(storage.promise_recovery_ballot_at(&prior, &ballot, &vote).is_err());
    assert!(storage.load_recovery_promise(world).is_err());
    storage.save_world_descriptor(&descriptor).unwrap();

    assert_eq!(storage.promise_recovery_ballot_at(&prior, &ballot, &vote).unwrap(), RecoveryPromiseResult::Accepted);
    let persisted = storage.load_recovery_promise(world).unwrap();
    assert_eq!(storage.promise_recovery_ballot_at(&prior, &ballot, &vote).unwrap(), RecoveryPromiseResult::Idempotent);
    let mut other_voter = vote.clone();
    sign_recovery_vote(&fixture.member, &mut other_voter).unwrap();
    assert!(storage.promise_recovery_ballot_at(&prior, &ballot, &other_voter).is_err());

    let mut recovery = EpochRecordV1 {
        epoch_number: 1,
        fencing_token: 1,
        previous_epoch_hash: Some(prior.record_hash().unwrap()),
        base_state_hash: base.state_root,
        mode: EpochMode::Recovery,
        signature: Vec::new(),
        ..prior.clone()
    };
    recovery.signature = fixture.authority.sign(&recovery.signing_bytes().unwrap());
    let certificate = RecoveryCertificateV1 { ballot: ballot.clone(), votes: vec![vote.clone(), other_voter.clone()] };
    validate_recovery_epoch(storage, fixture.authority.peer_id(), &recovery, &certificate).unwrap();
    let mut duplicate = certificate.clone();
    duplicate.votes.push(other_voter);
    assert!(validate_recovery_epoch(storage, fixture.authority.peer_id(), &recovery, &duplicate).is_err());
    let mut wrong_parent = recovery.clone();
    wrong_parent.previous_epoch_hash = Some(Hash32([88; 32]));
    wrong_parent.signature = fixture.authority.sign(&wrong_parent.signing_bytes().unwrap());
    assert!(validate_recovery_epoch(storage, fixture.authority.peer_id(), &wrong_parent, &certificate).is_err());

    std::fs::write(source.join("level.dat"), b"new checkpoint").unwrap();
    let mut head = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 2,
                epoch: 0,
                sequence: 2,
                previous_snapshot_hash: Some(base.manifest_hash().unwrap()),
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut head).unwrap();
    // Once the vote is durable, the reverse ordering must also fail:
    // a concurrent ordinary checkpoint, membership prepare or transfer
    // cannot mutate the accepted base under the same world lock.
    assert!(storage.commit_snapshot(&head).is_err());
    assert_eq!(
        storage.latest_snapshot(world).unwrap().unwrap().manifest_hash().unwrap(),
        base.manifest_hash().unwrap()
    );
    let (join, proposal, membership_vote) = signed_join(&fixture, unix_millis().unwrap() + 60_000);
    assert!(storage.promise_join_membership_proposal(&proposal, &membership_vote, &join).is_err());
    assert!(storage.load_membership_promise(world).is_err());
    assert!(storage.save_membership_record(&proposal.proposed).is_err());
    assert!(storage.save_world_descriptor(&different_roster).is_err());
    assert_eq!(storage.load_world_descriptor(world).unwrap(), descriptor);
    let mut transfer = AuthorityTransferV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        from_peer_id: fixture.authority.peer_id(),
        to_peer_id: fixture.member.peer_id(),
        base_snapshot_hash: base.manifest_hash().unwrap(),
        next_epoch: 1,
        next_fencing_token: 1,
        phase: TransferPhase::Prepared,
        signer_peer_id: fixture.authority.peer_id(),
        signer_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    fixture.authority.sign_transfer(&mut transfer).unwrap();
    assert!(storage.save_transfer_record(&transfer).is_err());
    assert!(storage.load_transfer_record(world).is_err());
    assert!(storage.clear_recovery_promise_after_epoch_advance(world, 1).is_err());
    assert_eq!(storage.load_recovery_promise(world).unwrap(), persisted);
    assert_eq!(storage.load_epoch_record(world).unwrap(), prior);
    let mut ordinary = recovery.clone();
    ordinary.mode = EpochMode::Quorum;
    ordinary.signature = fixture.authority.sign(&ordinary.signing_bytes().unwrap());
    assert!(storage.publish_non_recovery_epoch_at(Some(&prior), &ordinary).is_err());
    assert_eq!(storage.load_epoch_record(world).unwrap(), prior);

    assert!(storage.stage_recovery_certificate_at(&prior, &duplicate, &fixture.authority, true).is_err());
    assert!(storage.publish_recovery_epoch_at(&prior, &wrong_parent, &certificate, &fixture.authority, true).is_err());
    assert!(storage.load_pending_recovery_certificate(&prior).unwrap().is_none());
    storage.stage_recovery_certificate_at(&prior, &certificate, &fixture.authority, true).unwrap();
    assert_eq!(storage.load_epoch_record(world).unwrap(), prior);
    assert_eq!(storage.load_pending_recovery_certificate(&prior).unwrap(), Some(certificate.clone()));
    assert_eq!(storage.promise_recovery_ballot_at(&prior, &ballot, &vote).unwrap(), RecoveryPromiseResult::Idempotent);
    let mut later = ballot.clone();
    later.round += 1;
    sign_recovery_ballot(&fixture.authority, &mut later).unwrap();
    let mut later_vote = vote.clone();
    later_vote.round = later.round;
    later_vote.ballot_hash = later.ballot_hash().unwrap();
    sign_recovery_vote(&fixture.authority, &mut later_vote).unwrap();
    assert!(storage.promise_recovery_ballot_at(&prior, &later, &later_vote).is_err());
    assert_eq!(storage.load_recovery_promise(world).unwrap(), persisted);
    assert_eq!(storage.load_pending_recovery_certificate(&prior).unwrap(), Some(certificate.clone()));
    assert!(pending_recovery_matches_promise(Some(&certificate), Some(&persisted)));
    assert!(pending_recovery_matches_promise(None, Some(&persisted)));
    assert!(!pending_recovery_matches_promise(Some(&certificate), None));
    let incompatible = DurableRecoveryPromiseV1 { ballot: later.clone(), vote: later_vote.clone() };
    assert!(!pending_recovery_matches_promise(Some(&certificate), Some(&incompatible)));
    let mut reordered = certificate.clone();
    reordered.votes.reverse();
    assert!(storage.stage_recovery_certificate_at(&prior, &reordered, &fixture.authority, true).is_err());
    assert!(storage.publish_recovery_epoch_at(&prior, &recovery, &reordered, &fixture.authority, false).is_err());
    storage.publish_recovery_epoch_at(&prior, &recovery, &certificate, &fixture.authority, true).unwrap();
    assert_eq!(storage.load_epoch_record(world).unwrap(), recovery);
    assert!(ensure_recovery_allows_lease(storage, &recovery).is_ok());
    assert!(storage.publish_recovery_epoch_at(&prior, &recovery, &certificate, &fixture.authority, true).is_err());
    assert!(storage.clear_recovery_promise_after_epoch_advance(world, 1).unwrap());
    assert!(storage.promise_recovery_ballot_at(&prior, &ballot, &vote).is_err());
    assert!(storage.load_recovery_promise(world).is_err());
}

#[test]
fn certified_candidate_resume_is_not_a_fresh_candidate_election() {
    let candidate = PeerIdentity::from_secret_bytes([42; 32]);
    let higher_ranked = (1u8..41)
        .map(|seed| PeerIdentity::from_secret_bytes([seed; 32]))
        .find(|peer| peer.peer_id() < candidate.peer_id())
        .expect("fixture includes a lower peer ID");
    let fixture = fixture_with_extra_member(Some(&higher_ranked));
    let storage = &fixture.storage;
    let world = fixture.world;
    let previous = storage.load_epoch_record(world).unwrap();
    let source = fixture._temp.path().join("certified-resume");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"certified resume base").unwrap();
    let mut base = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 1,
                epoch: previous.epoch_number,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut base).unwrap();
    storage.commit_snapshot(&base).unwrap();
    let observed = |peer: &PeerIdentity| AuthorityCandidate {
        peer_id: peer.peer_id(),
        accepted_epoch: previous.epoch_number,
        canonical_sequence: base.sequence,
        snapshot_complete: true,
        compatible: true,
        authority_eligible: true,
        banned: false,
    };
    let candidates = vec![observed(&candidate), observed(&higher_ranked)];
    assert_eq!(elect_authority(&candidates).unwrap(), higher_ranked.peer_id());
    assert!(select_recovery_attempt(storage, &candidate, &previous, &candidates).unwrap().is_none());

    let (mut ballot, mut vote) = signed_recovery_ballot_and_vote(&fixture);
    ballot.candidate_peer_id = candidate.peer_id();
    ballot.candidate_public_key = candidate.public_key();
    ballot.base_snapshot_hash = base.manifest_hash().unwrap();
    ballot.base_state_hash = base.state_root;
    sign_recovery_ballot(&candidate, &mut ballot).unwrap();
    vote.ballot_hash = ballot.ballot_hash().unwrap();
    vote.candidate_peer_id = candidate.peer_id();
    sign_recovery_vote(&candidate, &mut vote).unwrap();
    assert_eq!(storage.promise_recovery_ballot_at(&previous, &ballot, &vote).unwrap(), RecoveryPromiseResult::Accepted);
    let persisted = storage.load_recovery_promise(world).unwrap();
    // A lone durable self vote does not qualify for the ranking override.
    assert!(select_recovery_attempt(storage, &candidate, &previous, &candidates).unwrap().is_none());
    let mut second = vote.clone();
    sign_recovery_vote(&higher_ranked, &mut second).unwrap();
    let proof = RecoveryCertificateV1 { ballot: ballot.clone(), votes: vec![vote, second] };
    storage.stage_recovery_certificate_at(&previous, &proof, &candidate, true).unwrap();
    let selection = select_recovery_attempt(storage, &candidate, &previous, &candidates)
        .unwrap()
        .expect("already certified local value must resume despite a newly preferred candidate");
    assert_eq!(selection.required_certificate, Some(proof.clone()));
    // Current eligibility remains required. This is not a general recovery reset.
    assert!(select_recovery_attempt(storage, &candidate, &previous, &[observed(&higher_ranked)]).unwrap().is_none());
    let mut unready = observed(&candidate);
    unready.authority_eligible = false;
    assert!(select_recovery_attempt(storage, &candidate, &previous, &[unready, observed(&higher_ranked)])
        .unwrap()
        .is_none());
    assert!(select_recovery_attempt(storage, &higher_ranked, &previous, &candidates)
        .unwrap()
        .unwrap()
        .required_certificate
        .is_none());
    assert_eq!(storage.load_recovery_promise(world).unwrap(), persisted);
    assert_eq!(storage.load_pending_recovery_certificate(&previous).unwrap(), Some(proof));
    assert_eq!(storage.load_epoch_record(world).unwrap(), previous);
    // Only mutate this disposable fixture: a staged proof without its
    // exact retained local vote must not authorize the ranking override.
    let promise_path = storage.world_dir(world).join("metadata/recovery-promise.postcard");
    let original = std::fs::read(&promise_path).unwrap();
    std::fs::remove_file(&promise_path).unwrap();
    assert!(select_recovery_attempt(storage, &candidate, &previous, &candidates).unwrap().is_none());
    std::fs::write(&promise_path, b"corrupt").unwrap();
    assert!(select_recovery_attempt(storage, &candidate, &previous, &candidates).is_err());
    assert_eq!(std::fs::read(&promise_path).unwrap(), b"corrupt");
    std::fs::write(&promise_path, original).unwrap();
    assert_eq!(storage.load_recovery_promise(world).unwrap(), persisted);
}

#[test]
fn recovery_request_failure_or_refusal_is_scoped_to_one_voter_and_ballot() {
    let fixture = fixture();
    let (ballot, local_vote) = signed_recovery_ballot_and_vote(&fixture);
    let world = fixture.world;
    let peer = fixture.member.peer_id();
    let mut remote_vote = local_vote.clone();
    sign_recovery_vote(&fixture.member, &mut remote_vote).unwrap();
    let mut runtime = LeaseRuntime::default();
    runtime.recovery_ballots.insert(world, ballot.clone());
    runtime.recovery_votes.insert((world, local_vote.voter_peer_id), local_vote.clone());
    runtime.recovery_votes.insert((world, peer), remote_vote.clone());
    discard_recovery_vote_for_request(&mut runtime, world, peer, Hash32([90; 32]));
    assert_eq!(runtime.recovery_votes.get(&(world, peer)), Some(&remote_vote));
    discard_recovery_vote_for_request(&mut runtime, world, peer, ballot.ballot_hash().unwrap());
    assert!(!runtime.recovery_votes.contains_key(&(world, peer)));
    assert_eq!(runtime.recovery_votes.get(&(world, local_vote.voter_peer_id)), Some(&local_vote));
    assert_eq!(runtime.recovery_ballots.get(&world), Some(&ballot));
}

#[test]
fn canonical_higher_round_retains_signed_history_without_unfencing_predecessor() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let world = fixture.world;
    let source = fixture._temp.path().join("round-history");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"canonical base").unwrap();
    let mut base = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut base).unwrap();
    storage.commit_snapshot(&base).unwrap();
    let prior = storage.load_epoch_record(world).unwrap();
    let (mut ballot, mut vote) = signed_recovery_ballot_and_vote(&fixture);
    ballot.base_snapshot_hash = base.manifest_hash().unwrap();
    ballot.base_state_hash = base.state_root;
    sign_recovery_ballot(&fixture.authority, &mut ballot).unwrap();
    vote.ballot_hash = ballot.ballot_hash().unwrap();
    sign_recovery_vote(&fixture.authority, &mut vote).unwrap();
    let unpersisted = DurableRecoveryPromiseV1 { ballot: ballot.clone(), vote: vote.clone() };
    // Restart confirmation is a read/validate/synchronize operation,
    // not permission to create a missing vote.
    assert!(storage.confirm_recovery_promise_at(&prior, &unpersisted).is_err());
    assert!(storage.load_recovery_promise(world).is_err());
    assert_eq!(storage.promise_recovery_ballot_at(&prior, &ballot, &vote).unwrap(), RecoveryPromiseResult::Accepted);
    let original = storage.load_recovery_promise(world).unwrap();
    storage.confirm_recovery_promise_at(&prior, &original).unwrap();
    let bytes = postcard::to_allocvec(&original).unwrap();
    let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &bytes);
    let archive =
        storage.world_dir(world).join("metadata/authority-history").join(format!("recovery-promise-{hash}.postcard"));
    let mut later = ballot.clone();
    later.round += 1;
    sign_recovery_ballot(&fixture.authority, &mut later).unwrap();
    let mut later_vote = vote.clone();
    later_vote.round = later.round;
    later_vote.ballot_hash = later.ballot_hash().unwrap();
    sign_recovery_vote(&fixture.authority, &mut later_vote).unwrap();
    assert_eq!(
        storage.promise_recovery_ballot_at(&prior, &later, &later_vote).unwrap(),
        RecoveryPromiseResult::Accepted
    );
    let reopened = Storage::open(fixture._temp.path()).unwrap();
    // The fixture storage uses the same temp root; ordinary restart must
    // retain the exact newer promise and prior evidence.
    let current = reopened.load_recovery_promise(world).unwrap();
    assert_eq!(current.vote, later_vote);
    assert!(reopened.confirm_recovery_promise_at(&prior, &original).is_err());
    reopened.confirm_recovery_promise_at(&prior, &current).unwrap();
    let mut stale_base = prior.clone();
    stale_base.fencing_token += 1;
    assert!(reopened.confirm_recovery_promise_at(&stale_base, &current).is_err());
    assert_eq!(reopened.load_recovery_promise(world).unwrap(), current);
    assert_eq!(std::fs::read(archive).unwrap(), bytes);
    assert!(ensure_recovery_allows_lease(&reopened, &prior).is_err());
    assert_eq!(
        reopened.promise_recovery_ballot_at(&prior, &ballot, &vote).unwrap(),
        RecoveryPromiseResult::Rejected { highest_round: later.round }
    );
    assert_eq!(reopened.load_epoch_record(world).unwrap(), prior);
}

#[test]
fn staged_majority_without_local_vote_fences_predecessor_and_resumes_exactly() {
    let third = PeerIdentity::from_secret_bytes([48; 32]);
    let fixture = fixture_with_extra_member(Some(&third));
    let storage = &fixture.storage;
    let world = fixture.world;
    let source = fixture._temp.path().join("staged-proof-without-vote");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"canonical predecessor").unwrap();
    let mut base = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut base).unwrap();
    storage.commit_snapshot(&base).unwrap();
    let prior = storage.load_epoch_record(world).unwrap();
    let initial_config = config(&fixture, &fixture.authority);
    storage.save_world_config(&initial_config).unwrap();
    assert!(ensure_recovery_allows_lease(storage, &prior).is_ok());

    let (mut ballot, mut vote) = signed_recovery_ballot_and_vote(&fixture);
    ballot.base_snapshot_hash = base.manifest_hash().unwrap();
    ballot.base_state_hash = base.state_root;
    ballot.candidate_peer_id = fixture.member.peer_id();
    ballot.candidate_public_key = fixture.member.public_key();
    sign_recovery_ballot(&fixture.member, &mut ballot).unwrap();
    vote.ballot_hash = ballot.ballot_hash().unwrap();
    vote.candidate_peer_id = ballot.candidate_peer_id;
    sign_recovery_vote(&fixture.member, &mut vote).unwrap();
    let mut other = vote.clone();
    sign_recovery_vote(&third, &mut other).unwrap();
    let certificate = RecoveryCertificateV1 { ballot: ballot.clone(), votes: vec![vote.clone(), other] };
    assert!(!certificate.votes.iter().any(|v| v.voter_peer_id == fixture.authority.peer_id()));

    let mut ordinary = EpochRecordV1 {
        epoch_number: 1,
        fencing_token: 1,
        previous_epoch_hash: Some(prior.record_hash().unwrap()),
        base_state_hash: base.state_root,
        signature: Vec::new(),
        ..prior.clone()
    };
    ordinary.signature = fixture.authority.sign(&ordinary.signing_bytes().unwrap());
    let mut recovery = ordinary.clone();
    recovery.mode = EpochMode::Recovery;
    recovery.authority_peer_id = fixture.member.peer_id();
    recovery.authority_public_key = fixture.member.public_key();
    recovery.signature = fixture.member.sign(&recovery.signing_bytes().unwrap());

    // A receiving replica can crash after storing the proof and before
    // accepting the epoch, without ever having cast its own recovery vote.
    storage.stage_recovery_certificate_at(&prior, &certificate, &fixture.authority, false).unwrap();
    let reopened = Storage::open(fixture._temp.path()).unwrap();
    assert_eq!(reopened.load_pending_recovery_certificate(&prior).unwrap(), Some(certificate.clone()));
    assert!(reopened.load_recovery_promise(world).is_err());
    assert!(ensure_recovery_allows_lease(&reopened, &prior).is_err());
    assert!(reopened.publish_non_recovery_epoch_at(Some(&prior), &ordinary).is_err());

    let mut local_vote = vote.clone();
    sign_recovery_vote(&fixture.authority, &mut local_vote).unwrap();
    assert!(reopened.promise_recovery_ballot_at(&prior, &ballot, &local_vote).is_err());
    assert!(reopened.load_recovery_promise(world).is_err());

    let mut changed_config = initial_config.clone();
    changed_config.sequence += 1;
    changed_config.previous_config_hash = Some(initial_config.config_hash().unwrap());
    changed_config.presentation.name = "competing config".into();
    sign_world_config(&fixture.authority, &mut changed_config).unwrap();
    assert!(reopened.save_world_config(&changed_config).is_err());
    assert_eq!(reopened.load_world_config(world).unwrap(), initial_config);
    let mut changed_descriptor = reopened.load_world_descriptor(world).unwrap();
    changed_descriptor.members.retain(|m| m.peer_id != third.peer_id());
    assert!(reopened.save_world_descriptor(&changed_descriptor).is_err());
    std::fs::write(source.join("level.dat"), b"competing predecessor checkpoint").unwrap();
    let mut head = reopened
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 2,
                epoch: 0,
                sequence: 2,
                previous_snapshot_hash: Some(base.manifest_hash().unwrap()),
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut head).unwrap();
    assert!(reopened.commit_snapshot(&head).is_err());
    assert_eq!(reopened.load_epoch_record(world).unwrap(), prior);

    // Corruption must not be silently interpreted as no proof.
    let path = reopened.world_dir(world).join("metadata/recovery-certificate.postcard");
    let exact = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"unreadable staged certificate").unwrap();
    assert!(ensure_recovery_allows_lease(&reopened, &prior).is_err());
    assert!(reopened.publish_non_recovery_epoch_at(Some(&prior), &ordinary).is_err());
    assert!(reopened.publish_recovery_epoch_at(&prior, &recovery, &certificate, &fixture.authority, false).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"unreadable staged certificate");
    std::fs::write(&path, exact).unwrap();

    reopened.publish_recovery_epoch_at(&prior, &recovery, &certificate, &fixture.authority, false).unwrap();
    assert_eq!(reopened.load_epoch_record(world).unwrap(), recovery);
    assert_eq!(reopened.load_recovery_certificate(world).unwrap(), certificate);
    assert!(reopened.load_pending_recovery_certificate(&recovery).unwrap().is_none());
    assert!(ensure_recovery_allows_lease(&reopened, &prior).is_err());
    assert!(ensure_recovery_allows_lease(&reopened, &recovery).is_ok());
}

#[test]
fn certified_majority_resolves_only_exact_base_minority_dissent() {
    for dissent_round in [7, 12] {
        let third = PeerIdentity::from_secret_bytes([48; 32]);
        let fixture = fixture_with_extra_member(Some(&third));
        let storage = &fixture.storage;
        let world = fixture.world;
        let source = fixture._temp.path().join("minority-dissent-base");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("level.dat"), b"exact common base").unwrap();
        let mut base = storage
            .snapshot_directory(
                &source,
                SnapshotContext {
                    world,
                    snapshot_number: 1,
                    epoch: 0,
                    sequence: 1,
                    previous_snapshot_hash: None,
                    authority_peer_id: fixture.authority.peer_id(),
                    authority_public_key: fixture.authority.public_key(),
                },
            )
            .unwrap();
        fixture.authority.sign_snapshot(&mut base).unwrap();
        storage.commit_snapshot(&base).unwrap();
        let prior = storage.load_epoch_record(world).unwrap();
        let (mut dissent, mut dissent_vote) = signed_recovery_ballot_and_vote(&fixture);
        dissent.round = dissent_round;
        dissent.base_snapshot_hash = base.manifest_hash().unwrap();
        dissent.base_state_hash = base.state_root;
        sign_recovery_ballot(&fixture.authority, &mut dissent).unwrap();
        dissent_vote.round = dissent.round;
        dissent_vote.ballot_hash = dissent.ballot_hash().unwrap();
        sign_recovery_vote(&fixture.authority, &mut dissent_vote).unwrap();
        assert_eq!(
            storage.promise_recovery_ballot_at(&prior, &dissent, &dissent_vote).unwrap(),
            RecoveryPromiseResult::Accepted
        );
        let original = storage.load_recovery_promise(world).unwrap();
        let path = storage.world_dir(world).join("metadata/recovery-promise.postcard");
        let original_bytes = std::fs::read(&path).unwrap();

        let mut chosen = dissent.clone();
        chosen.round = 7;
        sign_recovery_ballot(&fixture.member, &mut chosen).unwrap();
        let mut winner_vote = dissent_vote.clone();
        winner_vote.round = chosen.round;
        winner_vote.candidate_peer_id = chosen.candidate_peer_id;
        winner_vote.ballot_hash = chosen.ballot_hash().unwrap();
        sign_recovery_vote(&fixture.member, &mut winner_vote).unwrap();
        let mut other_vote = winner_vote.clone();
        sign_recovery_vote(&third, &mut other_vote).unwrap();
        let certificate =
            RecoveryCertificateV1 { ballot: chosen.clone(), votes: vec![winner_vote.clone(), other_vote.clone()] };
        let mut successor = EpochRecordV1 {
            epoch_number: 1,
            fencing_token: 1,
            previous_epoch_hash: Some(prior.record_hash().unwrap()),
            base_state_hash: base.state_root,
            authority_peer_id: fixture.member.peer_id(),
            authority_public_key: fixture.member.public_key(),
            mode: EpochMode::Recovery,
            signature: Vec::new(),
            ..prior.clone()
        };
        successor.signature = fixture.member.sign(&successor.signing_bytes().unwrap());
        validate_recovery_epoch(storage, fixture.member.peer_id(), &successor, &certificate).unwrap();
        assert!(ensure_recovery_allows_lease(storage, &prior).is_err());

        // No vote change or vote manufacture is allowed before the certificate
        // is installed. Even a higher round cannot change the accepted value.
        let mut new_round = chosen.clone();
        new_round.round = dissent_round + 1;
        sign_recovery_ballot(&fixture.member, &mut new_round).unwrap();
        let mut switched = winner_vote.clone();
        switched.round = new_round.round;
        switched.ballot_hash = new_round.ballot_hash().unwrap();
        sign_recovery_vote(&fixture.authority, &mut switched).unwrap();
        assert!(matches!(
            storage.promise_recovery_ballot_at(&prior, &new_round, &switched).unwrap(),
            RecoveryPromiseResult::Rejected { .. }
        ));
        assert_eq!(storage.load_recovery_promise(world).unwrap(), original);

        let insufficient = RecoveryCertificateV1 { ballot: chosen.clone(), votes: vec![winner_vote.clone()] };
        let duplicate =
            RecoveryCertificateV1 { ballot: chosen.clone(), votes: vec![winner_vote.clone(), winner_vote.clone()] };
        let mut forged = certificate.clone();
        forged.votes[0].signature[0] ^= 1;
        let mut equivocating = certificate.clone();
        let mut conflict_vote = winner_vote.clone();
        sign_recovery_vote(&fixture.authority, &mut conflict_vote).unwrap();
        equivocating.votes.push(conflict_vote);
        for bad in [&insufficient, &duplicate, &forged, &equivocating] {
            assert!(storage.publish_recovery_epoch_at(&prior, &successor, bad, &fixture.authority, false).is_err());
            assert_eq!(storage.load_epoch_record(world).unwrap(), prior);
            assert_eq!(std::fs::read(&path).unwrap(), original_bytes);
            assert!(storage.load_pending_recovery_certificate(&prior).unwrap().is_none());
        }
        assert!(storage.stage_recovery_certificate_at(&prior, &certificate, &third, false).is_err());
        assert!(storage.stage_recovery_certificate_at(&prior, &certificate, &fixture.member, true).is_err());

        // A correctly signed but different base or a corrupted local promise
        // cannot be consumed merely because a valid certificate exists.
        let mut unrelated = original.clone();
        unrelated.ballot.base_snapshot_hash = Hash32([89; 32]);
        sign_recovery_ballot(&fixture.authority, &mut unrelated.ballot).unwrap();
        unrelated.vote.ballot_hash = unrelated.ballot.ballot_hash().unwrap();
        sign_recovery_vote(&fixture.authority, &mut unrelated.vote).unwrap();
        let bytes = postcard::to_allocvec(&unrelated).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert!(storage.stage_recovery_certificate_at(&prior, &certificate, &fixture.authority, false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let mut corrupt = original.clone();
        corrupt.vote.signature[0] ^= 1;
        std::fs::write(&path, postcard::to_allocvec(&corrupt).unwrap()).unwrap();
        assert!(storage.stage_recovery_certificate_at(&prior, &certificate, &fixture.authority, false).is_err());
        std::fs::write(&path, &original_bytes).unwrap();

        storage.stage_recovery_certificate_at(&prior, &certificate, &fixture.authority, false).unwrap();
        let reopened = Storage::open(fixture._temp.path()).unwrap();
        assert_eq!(reopened.load_recovery_promise(world).unwrap(), original);
        assert!(ensure_recovery_allows_lease(&reopened, &prior).is_err());
        assert!(reopened.clear_adopted_recovery_promise_at(&successor, &certificate, &fixture.authority).is_err());
        let mut another_proof = certificate.clone();
        another_proof.votes.reverse();
        assert!(reopened
            .publish_recovery_epoch_at(&prior, &successor, &another_proof, &fixture.authority, false)
            .is_err());
        assert_eq!(reopened.load_pending_recovery_certificate(&prior).unwrap(), Some(certificate.clone()));
        reopened.publish_recovery_epoch_at(&prior, &successor, &certificate, &fixture.authority, false).unwrap();
        // Simulate crash after durable successor but before promise cleanup.
        drop(reopened);
        let reopened = Storage::open(fixture._temp.path()).unwrap();
        assert_eq!(reopened.load_epoch_record(world).unwrap(), successor);
        assert_eq!(reopened.load_recovery_certificate(world).unwrap(), certificate);
        assert_eq!(std::fs::read(&path).unwrap(), original_bytes);
        assert!(reopened.clear_adopted_recovery_promise_at(&successor, &certificate, &third).is_err());
        assert!(reopened.clear_adopted_recovery_promise_at(&successor, &another_proof, &fixture.authority).is_err());
        assert!(reopened.clear_adopted_recovery_promise_at(&successor, &certificate, &fixture.authority).unwrap());
        assert!(!path.exists());
        assert!(!reopened.clear_adopted_recovery_promise_at(&successor, &certificate, &fixture.authority).unwrap());
        let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &original_bytes);
        let archived = reopened
            .world_dir(world)
            .join("metadata/authority-history")
            .join(format!("recovery-promise-{hash}.postcard"));
        assert_eq!(std::fs::read(archived).unwrap(), original_bytes);
        assert!(reopened.promise_recovery_ballot_at(&prior, &dissent, &dissent_vote).is_err());
        assert!(ensure_recovery_allows_lease(&reopened, &prior).is_err());
        assert!(ensure_recovery_allows_lease(&reopened, &successor).is_ok());

        // The replica already accepted the exact successor but still has
        // the signed predecessor roster. It can acknowledge that accepted
        // generation, without being able to publish a local runtime permit.
        let old_roster = reopened.load_membership_record(world).unwrap();
        let descriptor = reopened.load_world_descriptor(world).unwrap();
        assert_eq!(old_roster.epoch, prior.epoch_number);
        assert!(reopened
            .with_current_lease_acceptance(
                &successor,
                &old_roster,
                &descriptor,
                &fixture.authority,
                || -> Result<()> { Ok(()) },
            )
            .is_ok());
        assert!(reopened
            .with_current_lease_publication(&successor, &old_roster, &descriptor, || -> Result<()> { Ok(()) },)
            .is_err());

        // An old certificate replay cannot consume a subsequent generation's
        // durable promise. This low-level fixture models that later record.
        let mut future = dissent.clone();
        future.base_epoch = 1;
        future.base_fencing_token = 1;
        future.target_epoch = 2;
        future.target_fencing_token = 2;
        future.round = 1;
        sign_recovery_ballot(&fixture.authority, &mut future).unwrap();
        let mut future_vote = dissent_vote.clone();
        future_vote.base_epoch = 1;
        future_vote.target_epoch = 2;
        future_vote.round = 1;
        future_vote.ballot_hash = future.ballot_hash().unwrap();
        sign_recovery_vote(&fixture.authority, &mut future_vote).unwrap();
        reopened.promise_recovery_ballot(&future, &future_vote).unwrap();
        let future_record = reopened.load_recovery_promise(world).unwrap();
        assert!(!reopened.clear_adopted_recovery_promise_at(&successor, &certificate, &fixture.authority).unwrap());
        assert_eq!(reopened.load_recovery_promise(world).unwrap(), future_record);
        assert!(ensure_recovery_allows_lease(&reopened, &successor).is_err());
    }
}

#[test]
fn accepted_recovery_retry_consumes_only_the_certified_predecessor_sleep() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let world = fixture.world;
    let source = fixture._temp.path().join("retry-boundary");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"before recovery").unwrap();
    let mut base = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut base).unwrap();
    storage.commit_snapshot(&base).unwrap();
    let prior = storage.load_epoch_record(world).unwrap();
    let mut sleep = SleepRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        latest_snapshot_hash: base.manifest_hash().unwrap(),
        epoch: 0,
        fencing_token: 0,
        authority_peer_id: prior.authority_peer_id,
        authority_public_key: prior.authority_public_key,
        signature: Vec::new(),
    };
    fixture.authority.sign_sleep_record(&mut sleep).unwrap();
    storage.save_sleep_record(&sleep).unwrap();
    let (mut ballot, mut vote) = signed_recovery_ballot_and_vote(&fixture);
    ballot.base_snapshot_hash = base.manifest_hash().unwrap();
    ballot.base_state_hash = base.state_root;
    sign_recovery_ballot(&fixture.authority, &mut ballot).unwrap();
    vote.ballot_hash = ballot.ballot_hash().unwrap();
    sign_recovery_vote(&fixture.authority, &mut vote).unwrap();
    let mut second_vote = vote.clone();
    second_vote.voter_peer_id = fixture.member.peer_id();
    second_vote.voter_public_key = fixture.member.public_key();
    sign_recovery_vote(&fixture.member, &mut second_vote).unwrap();
    let certificate = RecoveryCertificateV1 { ballot, votes: vec![vote, second_vote] };
    let mut epoch = EpochRecordV1 {
        epoch_number: 1,
        fencing_token: 1,
        previous_epoch_hash: Some(epoch_record_hash(&prior).unwrap()),
        mode: EpochMode::Recovery,
        base_state_hash: base.state_root,
        reason: "certified retry".into(),
        signature: Vec::new(),
        ..prior
    };
    epoch.signature = fixture.authority.sign(&epoch.signing_bytes().unwrap());
    storage.save_recovery_certificate(&certificate).unwrap();
    storage.save_epoch_record(&epoch).unwrap();
    let mut membership = storage.load_membership_record(world).unwrap();
    membership.previous_membership_hash = Some(membership.record_hash().unwrap());
    membership.epoch = 1;
    membership.sequence += 1;
    fixture.authority.sign_membership(&mut membership).unwrap();
    storage.save_membership_record(&membership).unwrap();
    std::fs::write(source.join("level.dat"), b"after recovery").unwrap();
    let mut head = storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 2,
                epoch: 1,
                sequence: 2,
                previous_snapshot_hash: Some(base.manifest_hash().unwrap()),
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut head).unwrap();
    storage.commit_snapshot(&head).unwrap();

    validate_accepted_recovery_replay(storage, fixture.authority.peer_id(), &epoch, &certificate).unwrap();
    assert!(validate_accepted_recovery_replay(storage, fixture.member.peer_id(), &epoch, &certificate).is_err());
    let mut wrong = certificate.clone();
    wrong.votes.pop();
    assert!(validate_accepted_recovery_replay(storage, fixture.authority.peer_id(), &epoch, &wrong).is_err());
    assert!(finish_recovery_retry_sleep_cleanup(storage, &epoch, &certificate).unwrap());
    assert!(launch_guard::load_sleep_record_fail_closed(storage, world).unwrap().is_none());
    sleep.epoch = 1;
    sleep.fencing_token = 1;
    sleep.latest_snapshot_hash = head.manifest_hash().unwrap();
    fixture.authority.sign_sleep_record(&mut sleep).unwrap();
    storage.save_sleep_record(&sleep).unwrap();
    assert!(!finish_recovery_retry_sleep_cleanup(storage, &epoch, &certificate).unwrap());
    assert_eq!(storage.load_sleep_record(world).unwrap(), sleep);
}

#[test]
fn cached_recovery_ballot_must_match_readable_durable_promise_before_certification() {
    let fixture = fixture();
    let (ballot, vote) = signed_recovery_ballot_and_vote(&fixture);
    assert!(matches!(
        fixture.storage.promise_recovery_ballot(&ballot, &vote).unwrap(),
        RecoveryPromiseResult::Accepted
    ));
    assert!(ensure_active_recovery_promise(&fixture.storage, &ballot).is_ok());

    let mut conflicting = ballot.clone();
    conflicting.base_snapshot_hash = Hash32([92; 32]);
    conflicting.signature.clear();
    sign_recovery_ballot(&fixture.authority, &mut conflicting).unwrap();
    assert!(ensure_active_recovery_promise(&fixture.storage, &conflicting).is_err());

    let promise_path = fixture.storage.world_dir(fixture.world).join("metadata/recovery-promise.postcard");
    let corrupt = b"invalid durable recovery vote after quorum was in memory";
    std::fs::write(&promise_path, corrupt).unwrap();
    assert!(load_optional_recovery_promise(&fixture.storage, fixture.world).is_err());
    assert!(ensure_active_recovery_promise(&fixture.storage, &ballot).is_err());
    assert_eq!(std::fs::read(&promise_path).unwrap(), corrupt);
    assert!(fixture.storage.load_recovery_certificate(fixture.world).is_err());
    assert_eq!(fixture.storage.load_epoch_record(fixture.world).unwrap().epoch_number, 0);
}

#[test]
fn durable_recovery_vote_fences_lease_renewal_across_restart() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let epoch = storage.load_epoch_record(fixture.world).unwrap();
    assert!(ensure_recovery_allows_lease(storage, &epoch).is_ok());

    let (ballot, vote) = signed_recovery_ballot_and_vote(&fixture);
    assert_eq!(storage.promise_recovery_ballot(&ballot, &vote).unwrap(), RecoveryPromiseResult::Accepted);
    let original = storage.load_recovery_promise(fixture.world).unwrap();
    let reopened = Storage::open(fixture._temp.path()).unwrap();
    assert!(ensure_recovery_allows_lease(&reopened, &epoch).is_err());
    assert_eq!(reopened.load_recovery_promise(fixture.world).unwrap(), original);

    let path = storage.world_dir(fixture.world).join("metadata/recovery-promise.postcard");
    let mut tampered = original.clone();
    tampered.vote.signature[0] ^= 0x55;
    std::fs::write(&path, postcard::to_allocvec(&tampered).unwrap()).unwrap();
    assert!(ensure_recovery_allows_lease(&reopened, &epoch).is_err());
    std::fs::write(&path, b"unreadable promise").unwrap();
    assert!(ensure_recovery_allows_lease(&reopened, &epoch).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"unreadable promise");
    std::fs::write(&path, postcard::to_allocvec(&original).unwrap()).unwrap();

    // An accepted successor generation is not fenced by a predecessor's
    // promise. The caller must independently authorize the accepted epoch.
    let mut successor = epoch.clone();
    successor.epoch_number = ballot.target_epoch;
    successor.fencing_token = ballot.target_fencing_token;
    assert!(ensure_recovery_allows_lease(&reopened, &successor).is_err(), "unaccepted observation is not a successor");
    successor.previous_epoch_hash = Some(epoch.record_hash().unwrap());
    successor.signature = fixture.authority.sign(&successor.signing_bytes().unwrap());
    assert!(reopened.save_epoch_record(&successor).is_err());
    assert!(ensure_recovery_allows_lease(&reopened, &epoch).is_err());
    assert_eq!(reopened.load_recovery_promise(fixture.world).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn dangling_durable_recovery_promise_rejects_cached_ballot_and_read() {
    use std::os::unix::fs::symlink;

    let fixture = fixture();
    let (ballot, vote) = signed_recovery_ballot_and_vote(&fixture);
    fixture.storage.promise_recovery_ballot(&ballot, &vote).unwrap();
    let promise_path = fixture.storage.world_dir(fixture.world).join("metadata/recovery-promise.postcard");
    std::fs::remove_file(&promise_path).unwrap();
    symlink(fixture._temp.path().join("missing-vote"), &promise_path).unwrap();

    assert!(ensure_active_recovery_promise(&fixture.storage, &ballot).is_err());
    assert!(load_optional_recovery_promise(&fixture.storage, fixture.world).is_err());
    assert!(std::fs::symlink_metadata(&promise_path).unwrap().file_type().is_symlink());
    assert_eq!(fixture.storage.load_epoch_record(fixture.world).unwrap().epoch_number, 0);
}

#[test]
fn corrupt_accepted_epoch_cannot_be_treated_as_missing_before_recovery_control_writes() {
    let fixture = fixture();
    assert_eq!(load_optional_epoch_record(&fixture.storage, fixture.world).unwrap().unwrap().epoch_number, 0);

    let epoch_path = fixture.storage.world_dir(fixture.world).join("metadata/epoch.postcard");
    let corrupt = b"invalid accepted epoch";
    std::fs::write(&epoch_path, corrupt).unwrap();
    assert!(load_optional_epoch_record(&fixture.storage, fixture.world).is_err());
    assert_eq!(std::fs::read(&epoch_path).unwrap(), corrupt);
    assert!(fixture.storage.load_recovery_certificate(fixture.world).is_err());

    std::fs::remove_file(&epoch_path).unwrap();
    assert!(load_optional_epoch_record(&fixture.storage, fixture.world).unwrap().is_none());
}

#[test]
fn corrupt_epoch_blocks_config_snapshot_and_transfer_preflight() {
    let fixture = fixture();
    let source = fixture._temp.path().join("epoch-corruption-snapshots");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"accepted-state").unwrap();
    let mut first = fixture
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world: fixture.world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut first).unwrap();
    fixture.storage.commit_snapshot(&first).unwrap();

    let mut transfer = swarm_protocol::AuthorityTransferV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        from_peer_id: fixture.authority.peer_id(),
        to_peer_id: fixture.member.peer_id(),
        base_snapshot_hash: first.manifest_hash().unwrap(),
        next_epoch: 1,
        next_fencing_token: 1,
        phase: TransferPhase::Prepared,
        signer_peer_id: fixture.authority.peer_id(),
        signer_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    fixture.authority.sign_transfer(&mut transfer).unwrap();

    std::fs::write(source.join("level.dat"), b"next-replicated-state").unwrap();
    let mut second = fixture
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world: fixture.world,
                snapshot_number: 2,
                epoch: 0,
                sequence: 2,
                previous_snapshot_hash: Some(first.manifest_hash().unwrap()),
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut second).unwrap();

    let legitimate = config(&fixture, &fixture.authority);
    assert!(
        authorize_world_config_current_authority(&fixture.storage, fixture.authority.peer_id(), &legitimate).is_ok()
    );
    assert!(authorize_manifest(&fixture.storage, fixture.authority.peer_id(), &second).is_ok());
    assert!(validate_transfer(&fixture.storage, &transfer).is_ok());
    let descriptor = fixture.storage.load_world_descriptor(fixture.world).unwrap();
    assert!(validate_persisted_transfer(&fixture.storage, &descriptor, &transfer).unwrap());

    let epoch_path = fixture.storage.world_dir(fixture.world).join("metadata/epoch.postcard");
    let valid_epoch = fixture.storage.load_epoch_record(fixture.world).unwrap();
    let corrupt = b"corrupt accepted authority epoch";
    std::fs::write(&epoch_path, corrupt).unwrap();

    assert!(
        authorize_world_config_current_authority(&fixture.storage, fixture.authority.peer_id(), &legitimate).is_err()
    );
    assert!(authorize_manifest(&fixture.storage, fixture.authority.peer_id(), &second).is_err());
    assert!(validate_transfer(&fixture.storage, &transfer).is_err());
    assert_eq!(std::fs::read(&epoch_path).unwrap(), corrupt);
    assert!(fixture.storage.load_transfer_record(fixture.world).is_err());

    // Well-formed but unsigned/altered records are just as unsafe as
    // unreadable bytes. Never infer a valid authority from storage semantics.
    let mut unsigned_epoch = valid_epoch;
    unsigned_epoch.signature[0] ^= 1;
    std::fs::write(&epoch_path, postcard::to_allocvec(&unsigned_epoch).unwrap()).unwrap();
    assert!(fixture.storage.load_epoch_record(fixture.world).is_ok());
    assert!(validate_transfer(&fixture.storage, &transfer).is_err());
    assert!(validate_persisted_transfer(&fixture.storage, &descriptor, &transfer).is_err());

    // Missing is not an implicit signed bootstrap authority for handoff.
    std::fs::remove_file(&epoch_path).unwrap();
    assert!(validate_transfer(&fixture.storage, &transfer).is_err());
    assert!(validate_persisted_transfer(&fixture.storage, &descriptor, &transfer).is_err());
}

#[test]
fn corrupt_previous_transfer_cannot_be_replaced_by_new_prepared_transfer() {
    let fixture = fixture();
    let source = fixture._temp.path().join("transfer-corruption-source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"transfer-canonical-base").unwrap();
    let mut first = fixture
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world: fixture.world,
                snapshot_number: 1,
                epoch: 0,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut first).unwrap();
    fixture.storage.commit_snapshot(&first).unwrap();

    let mut transfer = swarm_protocol::AuthorityTransferV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        from_peer_id: fixture.authority.peer_id(),
        to_peer_id: fixture.member.peer_id(),
        base_snapshot_hash: first.manifest_hash().unwrap(),
        next_epoch: 1,
        next_fencing_token: 1,
        phase: TransferPhase::Prepared,
        signer_peer_id: fixture.authority.peer_id(),
        signer_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    fixture.authority.sign_transfer(&mut transfer).unwrap();
    fixture.storage.save_transfer_record(&transfer).unwrap();

    let transfer_path = fixture.storage.world_dir(fixture.world).join("metadata/transfer.postcard");
    let corrupt = b"corrupt previously prepared authority transfer";
    std::fs::write(&transfer_path, corrupt).unwrap();
    assert!(validate_transfer(&fixture.storage, &transfer).is_err());
    assert_eq!(std::fs::read(&transfer_path).unwrap(), corrupt);
}

#[test]
fn inbound_recovery_lease_and_sleep_are_fenced_by_durable_signed_transfer() {
    let fixture = fixture();
    let mut current = fixture.storage.load_epoch_record(fixture.world).unwrap();
    let original_hash = epoch_record_hash(&current).unwrap();
    current.epoch_number = 1;
    current.fencing_token = 1;
    current.previous_epoch_hash = Some(original_hash);
    current.signature = fixture.authority.sign(&current.signing_bytes().unwrap());
    fixture.storage.save_epoch_record(&current).unwrap();

    let source = fixture._temp.path().join("inbound-transfer-fence-source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("level.dat"), b"accepted-transfer-snapshot").unwrap();
    let mut latest = fixture
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world: fixture.world,
                snapshot_number: 1,
                epoch: current.epoch_number,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: fixture.authority.peer_id(),
                authority_public_key: fixture.authority.public_key(),
            },
        )
        .unwrap();
    fixture.authority.sign_snapshot(&mut latest).unwrap();
    fixture.storage.commit_snapshot(&latest).unwrap();
    let checkpoint_hash = latest.manifest_hash().unwrap();

    assert!(ensure_no_competing_authority_during_transfer(&fixture.storage, fixture.world, None).is_ok());

    let mut transfer = AuthorityTransferV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        from_peer_id: fixture.authority.peer_id(),
        to_peer_id: fixture.member.peer_id(),
        base_snapshot_hash: checkpoint_hash,
        next_epoch: current.epoch_number + 1,
        next_fencing_token: current.fencing_token + 1,
        phase: TransferPhase::Prepared,
        signer_peer_id: fixture.authority.peer_id(),
        signer_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    fixture.authority.sign_transfer(&mut transfer).unwrap();
    fixture.storage.save_transfer_record(&transfer).unwrap();
    let mut successor = EpochRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        epoch_number: transfer.next_epoch,
        previous_epoch_hash: Some(epoch_record_hash(&current).unwrap()),
        base_state_hash: latest.state_root,
        authority_peer_id: fixture.member.peer_id(),
        authority_public_key: fixture.member.public_key(),
        mode: EpochMode::Quorum,
        fencing_token: transfer.next_fencing_token,
        reason: "signed transfer acceptance".into(),
        signature: Vec::new(),
    };
    successor.signature = fixture.member.sign(&successor.signing_bytes().unwrap());
    for phase in [TransferPhase::Prepared, TransferPhase::Accepted, TransferPhase::Committed] {
        transfer.phase = phase;
        let signer = if phase == TransferPhase::Accepted { &fixture.member } else { &fixture.authority };
        transfer.signer_peer_id = signer.peer_id();
        transfer.signer_public_key = signer.public_key();
        signer.sign_transfer(&mut transfer).unwrap();
        fixture.storage.save_transfer_record(&transfer).unwrap();
        assert!(ensure_no_competing_authority_during_transfer(&fixture.storage, fixture.world, None).is_err());
        let inbound_epoch =
            ensure_no_competing_authority_during_transfer(&fixture.storage, fixture.world, Some(&successor));
        assert_eq!(inbound_epoch.is_ok(), phase == TransferPhase::Committed);
        let mut competing = successor.clone();
        competing.authority_peer_id = fixture.authority.peer_id();
        competing.authority_public_key = fixture.authority.public_key();
        assert!(
            ensure_no_competing_authority_during_transfer(&fixture.storage, fixture.world, Some(&competing),).is_err()
        );
    }
    fixture.storage.save_epoch_record(&successor).unwrap();
    // Signed successor epoch now releases the transfer fence.
    assert!(ensure_no_competing_authority_during_transfer(&fixture.storage, fixture.world, None).is_ok());
}

#[test]
fn tampered_durable_recovery_signatures_block_cached_authority() {
    let fixture = fixture();
    let (ballot, vote) = signed_recovery_ballot_and_vote(&fixture);
    fixture.storage.promise_recovery_ballot(&ballot, &vote).unwrap();
    let original = fixture.storage.load_recovery_promise(fixture.world).unwrap();
    let path = fixture.storage.world_dir(fixture.world).join("metadata/recovery-promise.postcard");

    let mut broken_vote = original.clone();
    broken_vote.vote.signature[0] ^= 0x55;
    std::fs::write(&path, postcard::to_allocvec(&broken_vote).unwrap()).unwrap();
    assert!(ensure_active_recovery_promise(&fixture.storage, &ballot).is_err());

    let mut broken_ballot = original;
    broken_ballot.ballot.signature[0] ^= 0x55;
    std::fs::write(&path, postcard::to_allocvec(&broken_ballot).unwrap()).unwrap();
    assert!(ensure_active_recovery_promise(&fixture.storage, &ballot).is_err());
    assert_eq!(fixture.storage.load_epoch_record(fixture.world).unwrap().epoch_number, 0);
    assert!(fixture.storage.load_recovery_certificate(fixture.world).is_err());
}

#[test]
fn delayed_lease_ack_cannot_restart_its_freshness_window() {
    let sent = Instant::now();
    let generation = AuthorityGeneration { epoch: 4, fencing_token: 7 };
    let membership_hash = Hash32([88; 32]);
    let ack = LeaseAck { generation, membership_hash, sent_at: sent };
    let duration = Duration::from_millis(AUTHORITY_LEASE_DURATION_MS);
    assert!(ack.fresh_for(generation, membership_hash, sent));
    assert!(!ack.fresh_for(generation, Hash32([89; 32]), sent));
    assert!(ack.fresh_for(generation, membership_hash, sent + duration - Duration::from_millis(1)));
    assert!(!ack.fresh_for(generation, membership_hash, sent + duration));
    assert!(!ack.fresh_for(generation, membership_hash, sent + duration + Duration::from_secs(20)));
    assert!(!ack.fresh_for(generation.checked_next().unwrap(), membership_hash, sent));
    assert!(!ack.fresh_for(generation, membership_hash, sent - Duration::from_millis(1)));
}

#[test]
fn lease_publication_compares_exact_roster_and_holds_world_lock() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let world = fixture.world;
    let epoch = storage.load_epoch_record(world).unwrap();
    let membership = storage.load_membership_record(world).unwrap();
    let descriptor = storage.load_world_descriptor(world).unwrap();
    let calls = std::cell::Cell::new(0);
    let publish = || -> Result<()> {
        let lock_path = storage.world_dir(world).join("metadata/.storage-control.lock");
        let contender = std::fs::OpenOptions::new().read(true).write(true).open(lock_path)?;
        assert!(
            fs2::FileExt::try_lock_exclusive(&contender).is_err(),
            "publication must hold the same kernel lock as durable writers"
        );
        calls.set(calls.get() + 1);
        Ok(())
    };
    storage.with_current_lease_publication(&epoch, &membership, &descriptor, publish).unwrap();
    assert_eq!(calls.get(), 1);
    storage.with_current_lease_acceptance(&epoch, &membership, &descriptor, &fixture.member, publish).unwrap();
    assert_eq!(calls.get(), 2);
    assert!(storage
        .with_current_lease_acceptance(&epoch, &membership, &descriptor, &fixture.authority, publish)
        .is_err());
    let outsider = PeerIdentity::from_secret_bytes([96; 32]);
    assert!(storage.with_current_lease_acceptance(&epoch, &membership, &descriptor, &outsider, publish).is_err());
    assert_eq!(calls.get(), 2);

    let mut next = membership.clone();
    next.sequence += 1;
    next.previous_membership_hash = Some(membership.record_hash().unwrap());
    fixture.authority.sign_membership(&mut next).unwrap();
    storage.save_membership_record(&next).unwrap();
    assert!(storage.with_current_lease_publication(&epoch, &membership, &descriptor, publish).is_err());
    assert!(storage.with_current_lease_acceptance(&epoch, &membership, &descriptor, &fixture.member, publish).is_err());
    assert_eq!(calls.get(), 2);
    storage.with_current_lease_publication(&epoch, &next, &descriptor, publish).unwrap();
    storage.with_current_lease_acceptance(&epoch, &next, &descriptor, &fixture.member, publish).unwrap();
    assert_eq!(calls.get(), 4);

    let (ballot, vote) = signed_recovery_ballot_and_vote(&fixture);
    assert_eq!(storage.promise_recovery_ballot(&ballot, &vote).unwrap(), RecoveryPromiseResult::Accepted);
    let original = storage.load_recovery_promise(world).unwrap();
    assert!(storage.with_current_lease_publication(&epoch, &next, &descriptor, publish).is_err());
    assert!(storage.with_current_lease_acceptance(&epoch, &next, &descriptor, &fixture.member, publish).is_err());
    assert_eq!(calls.get(), 4);
    assert_eq!(storage.load_recovery_promise(world).unwrap(), original);
}

#[test]
fn lease_publication_and_cleanup_preserve_future_reservation_and_sleep() {
    let fixture = fixture();
    let storage = &fixture.storage;
    let world = fixture.world;
    let epoch = storage.load_epoch_record(world).unwrap();
    let membership = storage.load_membership_record(world).unwrap();
    let descriptor = storage.load_world_descriptor(world).unwrap();
    let mut reservation = signed_lease(
        &fixture.authority,
        world,
        AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token },
    )
    .unwrap();
    let calls = std::cell::Cell::new(0);
    let publish = || -> Result<()> {
        calls.set(calls.get() + 1);
        Ok(())
    };
    storage.save_recovery_reservation(&reservation).unwrap();
    storage.with_current_lease_publication(&epoch, &membership, &descriptor, publish).unwrap();
    assert_eq!(calls.get(), 1);
    assert!(storage.clear_recovery_reservation_at(&epoch).unwrap());
    assert!(!storage.clear_recovery_reservation_at(&epoch).unwrap());
    let bytes = postcard::to_allocvec(&reservation).unwrap();
    let hash = Hash32::from_domain_bytes(b"swarmcraft/recovery-reservation/archive/v1\0", &bytes);
    let archive = storage
        .world_dir(world)
        .join("metadata/authority-history")
        .join(format!("recovery-reservation-{hash}.postcard"));
    assert_eq!(std::fs::read(archive).unwrap(), bytes);

    reservation.epoch += 1;
    reservation.fencing_token += 1;
    fixture.member.sign_lease(&mut reservation).unwrap();
    storage.save_recovery_reservation(&reservation).unwrap();
    assert!(storage.with_current_lease_publication(&epoch, &membership, &descriptor, publish).is_err());
    assert!(storage.clear_recovery_reservation_at(&epoch).is_err());
    assert_eq!(storage.load_recovery_reservation(world).unwrap(), reservation);
    assert_eq!(calls.get(), 1);
    // Simulate a separate, clean fixture for the sleep boundary below.
    let fixture = fixture_with_extra_member(None);
    let storage = &fixture.storage;
    let epoch = storage.load_epoch_record(fixture.world).unwrap();
    let membership = storage.load_membership_record(fixture.world).unwrap();
    let descriptor = storage.load_world_descriptor(fixture.world).unwrap();
    let mut sleep = swarm_protocol::SleepRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: fixture.world,
        latest_snapshot_hash: Hash32([72; 32]),
        epoch: epoch.epoch_number,
        fencing_token: epoch.fencing_token,
        authority_peer_id: fixture.authority.peer_id(),
        authority_public_key: fixture.authority.public_key(),
        signature: Vec::new(),
    };
    fixture.authority.sign_sleep_record(&mut sleep).unwrap();
    storage.save_sleep_record(&sleep).unwrap();
    assert!(storage.with_current_lease_publication(&epoch, &membership, &descriptor, publish).is_err());
    assert_eq!(calls.get(), 1);
    assert_eq!(storage.load_sleep_record(fixture.world).unwrap(), sleep);
}

#[test]
fn retired_connection_drops_pending_lease_without_touching_other_peer() {
    let fixture = fixture();
    let peer = fixture.member.peer_id();
    let other = fixture.authority.peer_id();
    let transport = swarm_network::generate_transport_key().public().to_peer_id();
    let generation = AuthorityGeneration { epoch: 2, fencing_token: 3 };
    let membership_hash = Hash32([77; 32]);
    let mut outbound = HashMap::new();
    for (id, request_peer) in [("retired", peer), ("other", other)] {
        outbound.insert(
            id.to_owned(),
            OutboundContext::Lease {
                world: fixture.world,
                peer: request_peer,
                generation,
                membership_hash,
                sent_at: Instant::now(),
            },
        );
    }
    assert!(lease_request_pending(&outbound, fixture.world, peer, generation, membership_hash));
    discard_peer_outbound_contexts(&mut outbound, transport, peer);
    assert!(!lease_request_pending(&outbound, fixture.world, peer, generation, membership_hash));
    assert!(lease_request_pending(&outbound, fixture.world, other, generation, membership_hash));
}
