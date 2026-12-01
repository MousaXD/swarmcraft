#![cfg(unix)]

use std::{
    fs,
    net::UdpSocket,
    os::unix::fs::PermissionsExt,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use swarm_cli::{
    authority_permit::permit_path,
    host_readiness,
    migration::{save_runtime_config, RuntimeLaunchConfig},
};
use swarm_consensus::membership_vote_for;
use swarm_core::{
    create_world_genesis_with_fingerprint, random_nonce, sign_recovery_ballot, sign_recovery_vote, sign_world_config,
    DataPaths, PeerIdentity,
};
use swarm_network::load_or_create_transport_key;
use swarm_protocol::{
    AuthorityPolicyV1, EpochMode, EpochRecordV1, InviteV1, JoinRequestV1, MembershipPolicyV1, MembershipProposalV1,
    MembershipRecordV1, RecoveryBallotV1, RecoveryVoteV1, RuntimeCompatibilityManifestV1, SnapshotManifestV1,
    WorldConfigV1, WorldDescriptorV1, WorldId, WorldMemberV1, WorldPresentationV1, WorldVisibilityV1, PROTOCOL_VERSION,
    STORAGE_SCHEMA_VERSION,
};
use swarm_storage::{MembershipPromiseResult, RecoveryPromiseResult, SnapshotContext, Storage, WorldMetadataV1};
use tempfile::TempDir;

const WAIT_STEP: Duration = Duration::from_millis(200);

struct PeerFixture {
    _temp: TempDir,
    paths: DataPaths,
    storage: Storage,
    identity: PeerIdentity,
    port: u16,
    transport_peer: String,
}

struct Seed<'a> {
    metadata: &'a WorldMetadataV1,
    config: &'a WorldConfigV1,
    descriptor: &'a WorldDescriptorV1,
    membership: &'a MembershipRecordV1,
    epoch: &'a EpochRecordV1,
    manifest: &'a SnapshotManifestV1,
    source: &'a std::path::Path,
    authority: &'a PeerFixture,
}

struct ManagedChild(Child);

impl ManagedChild {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    fn alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.stop();
    }
}

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn peer_fixture() -> PeerFixture {
    let temp = tempfile::tempdir().unwrap();
    let paths = DataPaths::from_root(temp.path().join("data"));
    let storage = Storage::open(paths.root.clone()).unwrap();
    let identity = PeerIdentity::load_or_create(&paths).unwrap();
    let transport_key = load_or_create_transport_key(&paths.transport_key()).unwrap();
    let transport_peer = transport_key.public().to_peer_id().to_string();
    PeerFixture { _temp: temp, paths, storage, identity, port: free_udp_port(), transport_peer }
}

fn address(peer: &PeerFixture) -> String {
    format!("/ip4/127.0.0.1/udp/{}/quic-v1/p2p/{}", peer.port, peer.transport_peer)
}

fn daemon_command(peer: &PeerFixture, application_peers: &[String]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_swarmcraft"));
    command
        .arg("--data-dir")
        .arg(&peer.paths.root)
        .arg("daemon")
        .arg("--test-consensus-only")
        .arg("--listen")
        .arg(format!("/ip4/127.0.0.1/udp/{}/quic-v1", peer.port))
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // A direct application connection must complete signed PeerHello before
    // it can vote. Bootstrap infrastructure cannot satisfy partition quorum.
    for address in application_peers {
        command.arg("--peer").arg(address);
    }
    command
}

fn spawn_daemon(peer: &PeerFixture, application_peers: &[String]) -> ManagedChild {
    ManagedChild(daemon_command(peer, application_peers).spawn().unwrap())
}

fn poll_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(WAIT_STEP);
    }
    false
}

fn wait_until(label: &str, timeout: Duration, predicate: impl FnMut() -> bool) {
    assert!(poll_until(timeout, predicate), "timed out waiting for {label}");
}

fn member(peer: &PeerFixture) -> WorldMemberV1 {
    WorldMemberV1 {
        peer_id: peer.identity.peer_id(),
        public_key: peer.identity.public_key(),
        authority_eligible: true,
        banned: false,
    }
}

/// These live-daemon recovery assertions require a host that can actually
/// contribute 512 MiB. The protected low-memory behavior is *deny*, not a
/// fabricated recovery success on an under-provisioned CI runner.
fn adequate_host_memory_for_recovery() -> bool {
    match swarm_cli::hosting_budget::memory_snapshot()
        .and_then(|memory| swarm_cli::hosting_budget::check_budget(512, memory))
    {
        Ok(()) => true,
        Err(error) => {
            assert!(
                error.to_string().contains("insufficient hosting memory")
                    || error.to_string().contains("cannot safely establish"),
                "unexpected host memory admission failure: {error}"
            );
            eprintln!("Skipping positive quorum-recovery process scenario because safe hosting capacity is unavailable: {error}");
            false
        }
    }
}

fn genesis_membership(metadata: &WorldMetadataV1, authority: &PeerIdentity) -> MembershipRecordV1 {
    let mut membership = MembershipRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: metadata.world_id,
        epoch: 1,
        sequence: 0,
        previous_membership_hash: None,
        members: vec![WorldMemberV1 {
            peer_id: authority.peer_id(),
            public_key: authority.public_key(),
            authority_eligible: true,
            banned: false,
        }],
        authority_peer_id: authority.peer_id(),
        authority_public_key: authority.public_key(),
        signature: Vec::new(),
    };
    authority.sign_membership(&mut membership).unwrap();
    membership
}

fn permit(peer: &PeerFixture, world: WorldId) -> Option<(u64, u64, u64)> {
    let value = fs::read_to_string(permit_path(&peer.paths, world)).ok()?;
    let mut fields = value.split_whitespace();
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

fn recovery_failure_evidence(peer: &PeerFixture, world: WorldId) -> serde_json::Value {
    use serde_json::json;
    // Preserve public signed records, not private keys or complete data
    // directories. A missing promise and an unreadable promise are different
    // observations. None of this evidence participates in authorization.
    let promise = match peer.storage.load_recovery_promise(world) {
        Ok(promise) => json!({
            "state": "present",
            "ballot_hash": promise.ballot.ballot_hash().map(|hash| hash.to_string()).ok(),
            "signatures_valid": swarm_core::verify_recovery_ballot_signature(&promise.ballot).is_ok()
                && swarm_core::verify_recovery_vote_signature(&promise.vote).is_ok(),
            "voter_matches_fixture": promise.vote.voter_peer_id == peer.identity.peer_id()
                && promise.vote.voter_public_key == peer.identity.public_key(),
            "record": promise
        }),
        Err(swarm_storage::StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            json!({"state": "missing"})
        }
        Err(error) => json!({"state": "unreadable", "error": error.to_string()}),
    };
    let epoch = match peer.storage.load_epoch_record(world) {
        Ok(record) => json!({"state": "present", "record": record}),
        Err(error) => json!({"state": "unavailable", "error": error.to_string()}),
    };
    let membership = match peer.storage.load_membership_record(world) {
        Ok(record) => json!({
            "state": "present",
            "hash": record.record_hash().map(|hash| hash.to_string()).ok(),
            "epoch": record.epoch,
            "sequence": record.sequence
        }),
        Err(error) => json!({"state": "unavailable", "error": error.to_string()}),
    };
    let certificate = match peer.storage.load_recovery_certificate(world) {
        Ok(record) => json!({"state": "present", "record": record}),
        Err(swarm_storage::StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            json!({"state": "missing"})
        }
        Err(error) => json!({"state": "unreadable", "error": error.to_string()}),
    };
    let consent = match swarm_cli::hosting_budget::load_consent(&peer.paths, world) {
        Ok(record) => json!({"state": "readable", "record": record}),
        Err(error) => json!({"state": "unreadable", "error": error.to_string()}),
    };
    json!({
        "peer": peer.identity.peer_id().to_string(),
        "world": world.to_string(),
        "promise": promise,
        "epoch": epoch,
        "membership": membership,
        "certificate": certificate,
        "consent": consent
    })
}

fn configure_host_capability(peer: &PeerFixture, world: WorldId) {
    let directory = peer.paths.root.join("partition-runtime-fixture");
    fs::create_dir_all(&directory).unwrap();
    let java = directory.join("mock-java");
    let server = directory.join("server.jar");
    let fabric = directory.join("swarmcraft-fabric.jar");
    fs::write(
        &java,
        r##"#!/usr/bin/env python3
import os
import pathlib
import socket
import sys

if "-version" in sys.argv:
    print('openjdk version "25.0.1"', file=sys.stderr)
    raise SystemExit(0)

host = os.environ["SWARMCRAFT_IPC_HOST"]
port = int(os.environ["SWARMCRAFT_IPC_PORT"])
token = os.environ["SWARMCRAFT_IPC_TOKEN"]
world = os.environ["SWARMCRAFT_WORLD_DIR"]
fingerprint = os.environ["SWARMCRAFT_COMPAT_FINGERPRINT"]

def encoded(value):
    return value.encode("utf-8").hex()

# The partition fixture may not claim Fabric readiness without an actual
# private listener; still require signed quorum and fencing independently.
properties = dict(line.split("=", 1) for line in pathlib.Path("server.properties").read_text(encoding="utf-8").splitlines() if "=" in line and not line.startswith("#"))
assert properties["server-ip"] == "127.0.0.1"
assert properties["online-mode"] == "true"
assert properties["enable-rcon"] == "false"
assert properties["enable-query"] == "false"
game_listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
game_listener.bind(("127.0.0.1", int(properties["server-port"])))
game_listener.listen(4)

with socket.create_connection((host, port), timeout=5) as connection:
    writer = connection.makefile("w", encoding="utf-8", newline="\n")
    writer.write("AUTH\t" + token + "\n")
    writer.write("WORLD_INFO\t" + encoded("26.1.2") + "\t" + encoded("0.19.3") + "\t" + encoded(world) + "\t" + fingerprint + "\t25\n")
    writer.flush()
    reader = connection.makefile("r", encoding="utf-8")
    while reader.readline():
        pass
"##,
    )
    .unwrap();
    let mut permissions = fs::metadata(&java).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&java, permissions).unwrap();
    fs::write(&server, b"mock").unwrap();
    fs::write(&fabric, b"mock").unwrap();
    let config =
        RuntimeLaunchConfig { java, server_jar: server, mod_jar: fabric, accept_eula: true, game_endpoint: None };
    // A signed authority-eligible membership record does not grant the
    // local device hosting permission. This fixture explicitly opts in.
    swarm_cli::hosting_budget::set_contribution(&peer.paths, world, 512).unwrap();
    save_runtime_config(&peer.paths, world, &config).unwrap();
    let fingerprint = peer.storage.load_world_descriptor(world).unwrap().compatibility_fingerprint;
    host_readiness::record_runtime_verified(&peer.paths, world, &config, fingerprint).unwrap();
}

fn build_seed<'a>(
    authority: &'a PeerFixture,
    members: &[&PeerFixture],
    label: &str,
    source_temp: &'a TempDir,
) -> (WorldMetadataV1, WorldConfigV1, WorldDescriptorV1, MembershipRecordV1, EpochRecordV1, SnapshotManifestV1) {
    let compatibility = RuntimeCompatibilityManifestV1 {
        minecraft_version: "26.1.2".into(),
        loader_id: "fabric".into(),
        loader_version: "0.19.3".into(),
        swarmcraft_protocol_version: PROTOCOL_VERSION,
        fabric_adapter_version: env!("CARGO_PKG_VERSION").into(),
        required_server_mods: Vec::new(),
        required_client_mods: Vec::new(),
        datapacks: Vec::new(),
    };
    let fingerprint = compatibility.fingerprint().unwrap();
    let (world, genesis) = create_world_genesis_with_fingerprint(
        &authority.identity,
        compatibility.minecraft_version.clone(),
        compatibility.loader_version.clone(),
        fingerprint,
    )
    .unwrap();
    let metadata = WorldMetadataV1 {
        storage_schema_version: STORAGE_SCHEMA_VERSION,
        display_name: label.into(),
        world_id: world,
        genesis,
    };
    authority.storage.create_world(&metadata).unwrap();
    let genesis_membership = genesis_membership(&metadata, &authority.identity);
    let mut config = WorldConfigV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        sequence: 1,
        previous_config_hash: None,
        compatibility,
        visibility: WorldVisibilityV1::Private,
        authority_policy: AuthorityPolicyV1 {
            allow_solo_advancement: true,
            preferred_replication_factor: members.len() as u16,
        },
        membership_policy: MembershipPolicyV1::InviteOnly,
        presentation: WorldPresentationV1 {
            name: label.into(),
            description: String::new(),
            tags: Vec::new(),
            icon_hash: None,
            approximate_region: None,
        },
        authority_peer_id: authority.identity.peer_id(),
        authority_public_key: authority.identity.public_key(),
        signature: Vec::new(),
    };
    sign_world_config(&authority.identity, &mut config).unwrap();
    let mut descriptor = WorldDescriptorV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        compatibility_fingerprint: metadata.genesis.compatibility_fingerprint,
        members: members.iter().map(|peer| member(peer)).collect(),
        preferred_replication_factor: members.len() as u16,
    };
    descriptor.normalize();
    authority.storage.save_world_descriptor(&descriptor).unwrap();

    let source = source_temp.path().join("world");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("level.dat"), format!("{label}\n")).unwrap();
    let mut manifest = authority
        .storage
        .snapshot_directory(
            &source,
            SnapshotContext {
                world,
                snapshot_number: 1,
                epoch: 1,
                sequence: 1,
                previous_snapshot_hash: None,
                authority_peer_id: authority.identity.peer_id(),
                authority_public_key: authority.identity.public_key(),
            },
        )
        .unwrap();
    authority.identity.sign_snapshot(&mut manifest).unwrap();
    let mut epoch = EpochRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        epoch_number: 1,
        previous_epoch_hash: None,
        base_state_hash: manifest.manifest().state_root,
        authority_peer_id: authority.identity.peer_id(),
        authority_public_key: authority.identity.public_key(),
        mode: EpochMode::Quorum,
        fencing_token: 1,
        reason: "partition safety seed".into(),
        signature: Vec::new(),
    };
    epoch.signature = authority.identity.sign(&epoch.signing_bytes().unwrap());
    authority.storage.save_epoch_record(&epoch).unwrap();
    authority.storage.save_membership_record(&genesis_membership).unwrap();
    authority.storage.save_world_config(&config).unwrap();

    let mut membership = MembershipRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        epoch: 1,
        sequence: 1,
        previous_membership_hash: Some(genesis_membership.record_hash().unwrap()),
        members: descriptor.members.clone(),
        authority_peer_id: authority.identity.peer_id(),
        authority_public_key: authority.identity.public_key(),
        signature: Vec::new(),
    };
    authority.identity.sign_membership(&mut membership).unwrap();
    // A first-contact peer now requires a real genesis-anchored certificate
    // chain. Seed the *historically committed* voter set with joint old/new
    // votes from its actual test identities, not an unsigned membership jump.
    let proposal = MembershipProposalV1 { previous: genesis_membership, proposed: membership.clone() };
    let votes = members
        .iter()
        .map(|peer| {
            let mut vote = membership_vote_for(&proposal, peer.identity.peer_id(), peer.identity.public_key()).unwrap();
            vote.signature = peer.identity.sign(&vote.signing_bytes().unwrap());
            vote
        })
        .collect();
    let certificate = swarm_protocol::MembershipCertificateV1 { proposal, votes };
    swarm_consensus::validate_membership_certificate_shape(&certificate).unwrap();
    authority.storage.save_membership_certificate(&certificate).unwrap();
    authority.storage.save_membership_record(&membership).unwrap();
    authority.storage.commit_snapshot(&manifest).unwrap();
    configure_host_capability(authority, world);
    let manifest = manifest.manifest().clone();
    (metadata, config, descriptor, membership, epoch, manifest)
}

fn install_seed(peer: &PeerFixture, seed: &Seed<'_>) {
    if peer.storage.load_world(seed.metadata.world_id).is_err() {
        peer.storage.create_world(seed.metadata).unwrap();
    }
    peer.storage.save_world_descriptor(seed.descriptor).unwrap();
    peer.storage.save_epoch_record(seed.epoch).unwrap();
    peer.storage.save_world_config(seed.config).unwrap();
    if peer.storage.load_membership_record(seed.metadata.world_id).is_err() {
        let genesis = seed.authority.storage.load_genesis_membership(seed.metadata.world_id).unwrap();
        peer.storage.save_membership_record(&genesis).unwrap();
    }
    for certificate in seed.authority.storage.load_membership_certificate_chain(seed.metadata.world_id).unwrap() {
        peer.storage.save_membership_certificate(&certificate).unwrap();
    }
    peer.storage.save_membership_record(seed.membership).unwrap();
    if peer.storage.latest_snapshot(seed.metadata.world_id).unwrap().is_none() {
        let mut manifest = peer
            .storage
            .snapshot_directory(
                seed.source,
                SnapshotContext {
                    world: seed.metadata.world_id,
                    snapshot_number: seed.manifest.snapshot_number,
                    epoch: seed.manifest.epoch,
                    sequence: seed.manifest.sequence,
                    previous_snapshot_hash: seed.manifest.previous_snapshot_hash,
                    authority_peer_id: seed.authority.identity.peer_id(),
                    authority_public_key: seed.authority.identity.public_key(),
                },
            )
            .unwrap();
        seed.authority.identity.sign_snapshot(&mut manifest).unwrap();
        assert_eq!(manifest.manifest_hash().unwrap(), seed.manifest.manifest_hash().unwrap());
        peer.storage.commit_snapshot(&manifest).unwrap();
    }
    configure_host_capability(peer, seed.metadata.world_id);
}

fn pending_join(new_peer: &PeerFixture, authority: &PeerFixture, metadata: &WorldMetadataV1) {
    if new_peer.storage.load_world(metadata.world_id).is_err() {
        new_peer.storage.create_world(metadata).unwrap();
    }
    let mut invite = InviteV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: metadata.world_id,
        display_name: metadata.display_name.clone(),
        genesis: metadata.genesis.clone(),
        inviter_peer_id: authority.identity.peer_id(),
        inviter_public_key: authority.identity.public_key(),
        // The partition topology is explicitly connected through --peer.
        // Do not encode a forbidden loopback address into a shareable invite.
        bootstrap_addrs: Vec::new(),
        expires_unix_ms: u64::try_from(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
        )
        .unwrap()
            + 3_600_000,
        nonce: random_nonce(),
        signature: Vec::new(),
    };
    authority.identity.sign_invite(&mut invite).unwrap();
    let mut join = JoinRequestV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: metadata.world_id,
        invite,
        joining_member: member(new_peer),
        nonce: random_nonce(),
        signature: Vec::new(),
    };
    new_peer.identity.sign_join_request(&mut join).unwrap();
    new_peer.storage.save_pending_join(&join).unwrap();
}

fn prepare_proposal(authority: &PeerFixture, current: &MembershipRecordV1, proposed_members: Vec<WorldMemberV1>) {
    let mut proposed = MembershipRecordV1 {
        protocol_version: current.protocol_version,
        world_id: current.world_id,
        epoch: current.epoch,
        sequence: current.sequence + 1,
        previous_membership_hash: Some(current.record_hash().unwrap()),
        members: proposed_members,
        authority_peer_id: authority.identity.peer_id(),
        authority_public_key: authority.identity.public_key(),
        signature: Vec::new(),
    };
    proposed.members.sort_by_key(|entry| entry.peer_id);
    authority.identity.sign_membership(&mut proposed).unwrap();
    let proposal = MembershipProposalV1 { previous: current.clone(), proposed };
    let mut vote =
        membership_vote_for(&proposal, authority.identity.peer_id(), authority.identity.public_key()).unwrap();
    vote.signature = authority.identity.sign(&vote.signing_bytes().unwrap());
    assert_eq!(
        authority.storage.promise_membership_proposal(&proposal, &vote).unwrap(),
        MembershipPromiseResult::Accepted
    );
}

#[test]
fn five_peer_membership_churn_partition_cannot_activate_new_voter_universe() {
    if !adequate_host_memory_for_recovery() {
        return;
    }
    let a = peer_fixture();
    let b = peer_fixture();
    let c = peer_fixture();
    let d = peer_fixture();
    let e = peer_fixture();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(&a, &[&a, &b, &c], "membership-3-to-5-partition", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: &a,
    };
    install_seed(&b, &seed);
    install_seed(&c, &seed);
    pending_join(&d, &a, &metadata);
    pending_join(&e, &a, &metadata);
    let mut proposed = descriptor.members.clone();
    proposed.push(member(&d));
    proposed.push(member(&e));
    prepare_proposal(&a, &membership, proposed);

    let mut daemon_a = spawn_daemon(&a, &[]);
    thread::sleep(Duration::from_millis(500));
    let mut daemon_d = spawn_daemon(&d, &[address(&a)]);
    let mut daemon_e = spawn_daemon(&e, &[address(&a)]);
    wait_until("future-member durable prepares", Duration::from_secs(20), || {
        d.storage.load_membership_promise(metadata.world_id).is_ok()
            && e.storage.load_membership_promise(metadata.world_id).is_ok()
    });
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        a.storage.load_membership_certificate(metadata.world_id).unwrap().proposal.proposed,
        membership,
        "the existing certificate must remain the committed configuration"
    );
    assert_eq!(a.storage.load_membership_certificate_chain(metadata.world_id).unwrap().len(), 1);
    assert_eq!(a.storage.load_membership_record(metadata.world_id).unwrap(), membership);
    assert!(permit(&a, metadata.world_id).is_none());
    assert!(daemon_a.alive() && daemon_d.alive() && daemon_e.alive());
    daemon_a.stop();
    daemon_d.stop();
    daemon_e.stop();

    let bootstrap_b = vec![address(&b)];
    let mut daemon_b = spawn_daemon(&b, &[]);
    thread::sleep(Duration::from_millis(500));
    let mut daemon_c = spawn_daemon(&c, &bootstrap_b);
    wait_until("old committed 2-of-3 recovery quorum", Duration::from_secs(35), || {
        [permit(&b, metadata.world_id), permit(&c, metadata.world_id)]
            .into_iter()
            .flatten()
            .any(|(ep, fence, heartbeat)| ep == 2 && fence == 2 && heartbeat >= 1)
    });
    assert!(daemon_b.alive() && daemon_c.alive());
    eprintln!("MEMBERSHIP_CHURN_OLD_QUORUM_RECOVERED");
}

#[test]
fn withdrawn_successors_cannot_receive_recovery_permits_despite_quorum() {
    let alice = peer_fixture();
    let bob = peer_fixture();
    let carol = peer_fixture();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(&alice, &[&alice, &bob, &carol], "withdrawn-recovery-candidates", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: &alice,
    };
    install_seed(&bob, &seed);
    install_seed(&carol, &seed);

    // These two eligible, fully replicated peers form the surviving 2-of-3
    // recovery quorum. Neither is allowed to host after explicit withdrawal.
    for peer in [&bob, &carol] {
        swarm_cli::hosting_budget::set_contribution(&peer.paths, metadata.world_id, 0).unwrap();
        assert!(swarm_cli::hosting_budget::require_contribution(&peer.paths, metadata.world_id).is_err());
        // Simulate an old or improperly refreshed "verified artifacts" proof:
        // local permission must still override the presence of that proof.
        let launch = swarm_cli::migration::load_runtime_config(&peer.paths, metadata.world_id).unwrap();
        host_readiness::record_runtime_verified(
            &peer.paths,
            metadata.world_id,
            &launch,
            descriptor.compatibility_fingerprint,
        )
        .unwrap();
        assert_eq!(
            host_readiness::local_runtime_readiness(
                &peer.paths,
                metadata.world_id,
                descriptor.compatibility_fingerprint,
            )
            .unwrap(),
            swarm_network::HostRuntimeReadinessV1::Unverified,
        );
    }

    let mut daemon_b = spawn_daemon(&bob, &[]);
    thread::sleep(Duration::from_millis(500));
    let mut daemon_c = spawn_daemon(&carol, &[address(&bob)]);
    thread::sleep(Duration::from_secs(12));
    for peer in [&bob, &carol] {
        assert!(
            permit(peer, metadata.world_id).is_none(),
            "a withdrawn player-only successor must never receive an authority permit"
        );
        assert_eq!(
            peer.storage.load_epoch_record(metadata.world_id).unwrap(),
            epoch,
            "withdrawal may not manufacture a new authority epoch"
        );
        let snapshot = peer.storage.latest_snapshot(metadata.world_id).unwrap().unwrap();
        assert_eq!(snapshot.manifest_hash().unwrap(), manifest.manifest_hash().unwrap());
    }
    assert!(daemon_b.alive() && daemon_c.alive(), "player-only peers must remain connected as replicas");
    eprintln!("WITHDRAWN_SUCCESSORS_NO_PERMIT");
}

#[test]
fn promised_voters_cannot_renew_the_predecessors_lease_after_reconnecting() {
    let a = peer_fixture();
    let b = peer_fixture();
    let c = peer_fixture();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(&a, &[&a, &b, &c], "recovery-promise-lease-fence", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: &a,
    };
    install_seed(&b, &seed);
    install_seed(&c, &seed);
    let world = metadata.world_id;

    // Persist genuine signed votes only while their daemon is stopped.
    // The fixture models an interrupted collection before publication, not
    // a fabricated certificate, an epoch advance, or a real Minecraft run.
    let mut ballot = RecoveryBallotV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        base_epoch: epoch.epoch_number,
        base_fencing_token: epoch.fencing_token,
        target_epoch: epoch.epoch_number + 1,
        target_fencing_token: epoch.fencing_token + 1,
        round: 1,
        candidate_peer_id: b.identity.peer_id(),
        candidate_public_key: b.identity.public_key(),
        base_snapshot_hash: manifest.manifest_hash().unwrap(),
        base_state_hash: manifest.state_root,
        membership_hash: membership.record_hash().unwrap(),
        signature: Vec::new(),
    };
    sign_recovery_ballot(&b.identity, &mut ballot).unwrap();
    let persist_vote = |peer: &PeerFixture| {
        let mut vote = RecoveryVoteV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            ballot_hash: ballot.ballot_hash().unwrap(),
            base_epoch: ballot.base_epoch,
            target_epoch: ballot.target_epoch,
            round: ballot.round,
            candidate_peer_id: ballot.candidate_peer_id,
            voter_peer_id: peer.identity.peer_id(),
            voter_public_key: peer.identity.public_key(),
            signature: Vec::new(),
        };
        sign_recovery_vote(&peer.identity, &mut vote).unwrap();
        assert_eq!(peer.storage.promise_recovery_ballot(&ballot, &vote).unwrap(), RecoveryPromiseResult::Accepted);
        peer.storage.load_recovery_promise(world).unwrap()
    };

    let log_path = a._temp.path().join("authority.log");
    let log = fs::File::create(&log_path).unwrap();
    let mut daemon_a = ManagedChild(
        daemon_command(&a, &[])
            .env("RUST_LOG", "info,swarm_network::node=debug")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    thread::sleep(Duration::from_millis(400));
    let mut daemon_b = spawn_daemon(&b, &[address(&a)]);
    wait_until("unpromised B supplies old majority", Duration::from_secs(25), || {
        permit(&a, world).is_some_and(|(ep, fence, _)| ep == epoch.epoch_number && fence == epoch.fencing_token)
    });
    daemon_b.stop();
    wait_until("old permit disappears after B stops", Duration::from_secs(15), || permit(&a, world).is_none());
    let b_promise = persist_vote(&b);
    let mut daemon_b = spawn_daemon(&b, &[address(&a)]);
    let mut daemon_c = spawn_daemon(&c, &[address(&a)]);
    let refused = |peer: &PeerFixture| {
        fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .any(|line| line.contains("LEASE_RECOVERY_FENCED") && line.contains(&peer.identity.peer_id().to_string()))
    };
    assert!(
        poll_until(Duration::from_secs(25), || refused(&b)),
        "timed out waiting for authenticated B refuses predecessor lease; authority log:\n{}",
        fs::read_to_string(&log_path).unwrap_or_default()
    );
    wait_until("unpromised C still supplies a majority", Duration::from_secs(25), || {
        permit(&a, world).is_some_and(|(ep, fence, _)| ep == epoch.epoch_number && fence == epoch.fencing_token)
    });
    daemon_c.stop();
    wait_until("old authority cannot count promised B alone", Duration::from_secs(15), || permit(&a, world).is_none());
    let c_promise = persist_vote(&c);
    let mut daemon_c = spawn_daemon(&c, &[address(&a)]);
    assert!(
        poll_until(Duration::from_secs(25), || refused(&c)),
        "timed out waiting for authenticated C refuses predecessor lease; authority log:\n{}",
        fs::read_to_string(&log_path).unwrap_or_default()
    );

    // Observe longer than two lease durations after both signed refusals.
    // An old permit must not reappear, nor may any promise disappear.
    let until = Instant::now() + Duration::from_secs(12);
    while Instant::now() < until {
        for peer in [&a, &b, &c] {
            assert!(permit(peer, world).is_none(), "no uncertified generation may receive a permit");
            assert_eq!(peer.storage.load_epoch_record(world).unwrap(), epoch);
        }
        assert!(daemon_a.alive() && daemon_b.alive() && daemon_c.alive());
        thread::sleep(WAIT_STEP);
    }
    assert_eq!(b.storage.load_recovery_promise(world).unwrap(), b_promise);
    assert_eq!(c.storage.load_recovery_promise(world).unwrap(), c_promise);
    eprintln!("RECOVERY_PROMISE_LEASE_FENCE_PASS: independent old majority works; both promised voters refuse");
}

#[test]
fn connected_minority_rejection_cannot_advance_majority_ballot_round() {
    if !adequate_host_memory_for_recovery() {
        return;
    }
    let peers = (0..5).map(|_| peer_fixture()).collect::<Vec<_>>();
    let refs = peers.iter().collect::<Vec<_>>();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(refs[0], &refs, "connected-minority-abstention", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: refs[0],
    };
    for peer in refs.iter().skip(1) {
        install_seed(peer, &seed);
    }
    let world = metadata.world_id;
    let dissenting = refs[4];
    // Seed only one dissenting voter, with a genuine higher-round promise.
    // It remains a replica/voter but has explicitly withdrawn hosting consent.
    let mut dissent = RecoveryBallotV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        base_epoch: epoch.epoch_number,
        base_fencing_token: epoch.fencing_token,
        target_epoch: epoch.epoch_number + 1,
        target_fencing_token: epoch.fencing_token + 1,
        round: u64::MAX,
        candidate_peer_id: dissenting.identity.peer_id(),
        candidate_public_key: dissenting.identity.public_key(),
        base_snapshot_hash: manifest.manifest_hash().unwrap(),
        base_state_hash: manifest.state_root,
        membership_hash: membership.record_hash().unwrap(),
        signature: Vec::new(),
    };
    sign_recovery_ballot(&dissenting.identity, &mut dissent).unwrap();
    let mut vote = RecoveryVoteV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        ballot_hash: dissent.ballot_hash().unwrap(),
        base_epoch: dissent.base_epoch,
        target_epoch: dissent.target_epoch,
        round: dissent.round,
        candidate_peer_id: dissent.candidate_peer_id,
        voter_peer_id: dissenting.identity.peer_id(),
        voter_public_key: dissenting.identity.public_key(),
        signature: Vec::new(),
    };
    sign_recovery_vote(&dissenting.identity, &mut vote).unwrap();
    assert_eq!(
        dissenting.storage.promise_recovery_ballot_at(&epoch, &dissent, &vote).unwrap(),
        RecoveryPromiseResult::Accepted
    );
    let promise_path = dissenting.storage.world_dir(world).join("metadata/recovery-promise.postcard");
    let original = fs::read(&promise_path).unwrap();
    // Exactly one surviving peer can host. Three initially connected voters
    // satisfy visibility but only two can sign the candidate's ballot.
    for peer in &refs[2..] {
        swarm_cli::hosting_budget::set_contribution(&peer.paths, world, 0).unwrap();
    }
    let candidate = refs[1];
    let first_voter = refs[2];
    let final_voter = refs[3];
    let log_path = candidate._temp.path().join("minority-refusal.log");
    let log = fs::File::create(&log_path).unwrap();
    let mut daemon_candidate = ManagedChild(
        daemon_command(candidate, &[])
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    thread::sleep(Duration::from_millis(400));
    let mut daemon_first = spawn_daemon(first_voter, &[address(candidate)]);
    let mut daemon_dissent = spawn_daemon(dissenting, &[address(candidate), address(first_voter)]);
    wait_until("candidate actually receives authenticated minority refusal", Duration::from_secs(30), || {
        fs::read_to_string(&log_path).unwrap_or_default().lines().any(|line| {
            line.contains("RECOVERY_BALLOT_ABSTENTION")
                && line.contains(&dissenting.identity.peer_id().to_string())
                && line.contains(&u64::MAX.to_string())
        })
    });
    wait_until("first other voter signs round one", Duration::from_secs(10), || {
        first_voter.storage.load_recovery_promise(world).is_ok_and(|promise| {
            promise.ballot.round == 1 && promise.ballot.candidate_peer_id == candidate.identity.peer_id()
        })
    });
    let local = candidate.storage.load_recovery_promise(world).unwrap();
    assert_eq!(local.ballot.round, 1);
    // Wait through multiple ticks without enough votes. The rejected
    // u64::MAX round must not overflow, restart, or advance the local ballot.
    thread::sleep(Duration::from_secs(3));
    assert_eq!(candidate.storage.load_recovery_promise(world).unwrap(), local);
    assert_eq!(candidate.storage.load_epoch_record(world).unwrap(), epoch);
    assert!(permit(candidate, world).is_none());
    assert_eq!(fs::read(&promise_path).unwrap(), original);
    assert!(daemon_candidate.alive());
    let mut daemon_final = spawn_daemon(final_voter, &[address(candidate), address(first_voter), address(dissenting)]);
    wait_until(
        "independent majority certifies original round despite connected minority",
        Duration::from_secs(40),
        || permit(candidate, world).is_some_and(|(ep, fence, _)| ep == 2 && fence == 2),
    );
    let accepted = candidate.storage.load_epoch_record(world).unwrap();
    let proof = candidate.storage.load_recovery_certificate(world).unwrap();
    assert_eq!(accepted.mode, EpochMode::Recovery);
    assert_eq!(proof.ballot, local.ballot);
    assert!(proof.votes.contains(&local.vote));
    assert_eq!(proof.votes.len(), 3);
    assert!(!proof.votes.iter().any(|vote| vote.voter_peer_id == dissenting.identity.peer_id()));
    assert!(refs.iter().enumerate().all(|(index, peer)| index == 1 || permit(peer, world).is_none()));
    assert!(daemon_candidate.alive() && daemon_first.alive() && daemon_dissent.alive() && daemon_final.alive());
    eprintln!("CONNECTED_MINORITY_REJECTION_ISOLATED");
}

#[test]
fn certified_majority_reconnects_dissenting_replica_without_rewriting_its_vote() {
    if !adequate_host_memory_for_recovery() {
        return;
    }
    let peers = (0..5).map(|_| peer_fixture()).collect::<Vec<_>>();
    let refs = peers.iter().collect::<Vec<_>>();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(refs[0], &refs, "certified-minority-reconciliation", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: refs[0],
    };
    for peer in refs.iter().skip(1) {
        install_seed(peer, &seed);
    }
    let world = metadata.world_id;
    let dissenting = refs[4];
    // Seed only the disconnected minority's actual signed vote. The three
    // other surviving daemons must form their certificate over the wire.
    let mut dissent = RecoveryBallotV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        base_epoch: epoch.epoch_number,
        base_fencing_token: epoch.fencing_token,
        target_epoch: epoch.epoch_number + 1,
        target_fencing_token: epoch.fencing_token + 1,
        round: 17,
        candidate_peer_id: dissenting.identity.peer_id(),
        candidate_public_key: dissenting.identity.public_key(),
        base_snapshot_hash: manifest.manifest_hash().unwrap(),
        base_state_hash: manifest.state_root,
        membership_hash: membership.record_hash().unwrap(),
        signature: Vec::new(),
    };
    sign_recovery_ballot(&dissenting.identity, &mut dissent).unwrap();
    let mut vote = RecoveryVoteV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        ballot_hash: dissent.ballot_hash().unwrap(),
        base_epoch: dissent.base_epoch,
        target_epoch: dissent.target_epoch,
        round: dissent.round,
        candidate_peer_id: dissent.candidate_peer_id,
        voter_peer_id: dissenting.identity.peer_id(),
        voter_public_key: dissenting.identity.public_key(),
        signature: Vec::new(),
    };
    sign_recovery_vote(&dissenting.identity, &mut vote).unwrap();
    assert_eq!(
        dissenting.storage.promise_recovery_ballot_at(&epoch, &dissent, &vote).unwrap(),
        RecoveryPromiseResult::Accepted
    );
    let promise = dissenting.storage.load_recovery_promise(world).unwrap();
    let promise_path = dissenting.storage.world_dir(world).join("metadata/recovery-promise.postcard");
    let original = fs::read(&promise_path).unwrap();
    let mut majority = Vec::new();
    for i in 1..4 {
        let addresses = refs[1..i].iter().map(|peer| address(peer)).collect::<Vec<_>>();
        majority.push(spawn_daemon(refs[i], &addresses));
        thread::sleep(Duration::from_millis(300));
    }
    wait_until("independent three-of-five certified successor permit", Duration::from_secs(40), || {
        refs[1..4].iter().any(|peer| permit(peer, world).is_some_and(|(ep, fence, _)| ep == 2 && fence == 2))
    });
    let winner_index =
        (1..4).find(|i| permit(refs[*i], world).is_some_and(|(ep, fence, _)| ep == 2 && fence == 2)).unwrap();
    let winner = refs[winner_index];
    let accepted = winner.storage.load_epoch_record(world).unwrap();
    let proof = winner.storage.load_recovery_certificate(world).unwrap();
    assert_eq!(accepted.mode, EpochMode::Recovery);
    assert_eq!(accepted.authority_peer_id, winner.identity.peer_id());
    assert_eq!(proof.ballot.candidate_peer_id, winner.identity.peer_id());
    assert!(proof.ballot.round < dissent.round);
    assert_eq!(proof.votes.len(), 3);
    assert!(!proof.votes.iter().any(|vote| vote.voter_peer_id == dissenting.identity.peer_id()));
    assert_eq!(dissenting.storage.load_epoch_record(world).unwrap(), epoch);
    assert_eq!(dissenting.storage.load_recovery_promise(world).unwrap(), promise);
    assert_eq!(fs::read(&promise_path).unwrap(), original);
    assert!(permit(dissenting, world).is_none());

    // Now the winner needs the previously dissenting replica: two existing
    // voters cannot renew a majority permit, even with an accepted certificate.
    let stopped = (1..4).find(|index| *index != winner_index).unwrap();
    majority[stopped - 1].stop();
    wait_until("accepted successor loses fresh majority permit", Duration::from_secs(15), || {
        permit(winner, world).is_none()
    });
    let log_path = dissenting._temp.path().join("dissent-adoption.log");
    let log = fs::File::create(&log_path).unwrap();
    let remaining = (1..4).find(|i| *i != stopped && *i != winner_index).unwrap();
    let mut dissent_daemon = ManagedChild(
        daemon_command(dissenting, &[address(winner), address(refs[remaining])])
            .env("RUST_LOG", "info")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    wait_until("dissenting replica receives the exact certified successor", Duration::from_secs(35), || {
        dissenting.storage.load_epoch_record(world).is_ok_and(|record| record == accepted)
            && dissenting.storage.load_recovery_certificate(world).is_ok_and(|certificate| certificate == proof)
            && !promise_path.exists()
    });
    // Prove the actual authenticated direct RecoveryEpoch handler consumed
    // the local vote, not merely an independent historical replay.
    wait_until("direct certified recovery promise adoption", Duration::from_secs(10), || {
        fs::read_to_string(&log_path).unwrap_or_default().contains("RECOVERY_PROMISE_ADOPTED_FROM_CERTIFICATE")
    });
    let hash = swarm_protocol::Hash32::from_domain_bytes(b"swarmcraft/recovery-promise/archive/v1\0", &original);
    let archived = dissenting
        .storage
        .world_dir(world)
        .join("metadata/authority-history")
        .join(format!("recovery-promise-{hash}.postcard"));
    assert_eq!(fs::read(&archived).unwrap(), original);
    wait_until("fresh majority renews permit with reconciled voter", Duration::from_secs(35), || {
        permit(winner, world)
            .is_some_and(|(ep, fence, _)| ep == accepted.epoch_number && fence == accepted.fencing_token)
    });
    assert_eq!(refs[0].storage.load_epoch_record(world).unwrap(), epoch);
    assert!(refs.iter().enumerate().all(|(index, peer)| index == winner_index || permit(peer, world).is_none()));
    assert!(majority[winner_index - 1].alive());
    assert!(majority[remaining - 1].alive());
    assert!(dissent_daemon.alive());
    assert_eq!(dissenting.storage.load_recovery_certificate(world).unwrap(), proof);
    assert_eq!(fs::read(archived).unwrap(), original);
    eprintln!("CERTIFIED_MINORITY_DISSENT_RECONCILED");
}

#[test]
fn three_peer_divergent_membership_partition_cannot_form_two_quorums() {
    let a = peer_fixture();
    let b = peer_fixture();
    let c = peer_fixture();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(&a, &[&a, &b], "membership-2-to-2-partition", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: &a,
    };
    install_seed(&b, &seed);
    pending_join(&c, &a, &metadata);
    prepare_proposal(&a, &membership, vec![member(&a), member(&c)]);

    let mut daemon_a = spawn_daemon(&a, &[]);
    thread::sleep(Duration::from_millis(500));
    let mut daemon_c = spawn_daemon(&c, &[address(&a)]);
    wait_until("new-side prepare", Duration::from_secs(20), || {
        c.storage.load_membership_promise(metadata.world_id).is_ok()
    });
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        a.storage.load_membership_certificate(metadata.world_id).unwrap().proposal.proposed,
        membership,
        "the existing certificate must remain the committed configuration"
    );
    assert_eq!(a.storage.load_membership_certificate_chain(metadata.world_id).unwrap().len(), 1);
    assert!(permit(&a, metadata.world_id).is_none());
    daemon_a.stop();
    daemon_c.stop();

    let mut daemon_b = spawn_daemon(&b, &[]);
    thread::sleep(Duration::from_secs(10));
    assert!(daemon_b.alive());
    assert!(permit(&b, metadata.world_id).is_none());
    assert_eq!(b.storage.load_epoch_record(metadata.world_id).unwrap().epoch_number, 1);
    eprintln!("DIVERGENT_MEMBERSHIP_NO_SPLIT_QUORUM");
}

fn assert_unclean_quorum_loss_does_not_enter_solo(member_count: usize) {
    if !adequate_host_memory_for_recovery() {
        return;
    }
    assert!(member_count == 3 || member_count == 5);
    let peers = (0..member_count).map(|_| peer_fixture()).collect::<Vec<_>>();
    let refs = peers.iter().collect::<Vec<_>>();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(refs[0], &refs, &format!("solo-race-{member_count}"), &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: refs[0],
    };
    for peer in refs.iter().skip(1) {
        install_seed(peer, &seed);
    }

    let first_addr = address(refs[0]);
    let initial_start = Instant::now();
    let mut daemons = Vec::new();
    daemons.push(spawn_daemon(refs[0], &[]));
    thread::sleep(Duration::from_millis(400));
    for peer in refs.iter().skip(1) {
        daemons.push(spawn_daemon(peer, std::slice::from_ref(&first_addr)));
        thread::sleep(Duration::from_millis(250));
    }
    wait_until("initial authority permit", Duration::from_secs(25), || {
        permit(refs[0], metadata.world_id).is_some_and(|(ep, fence, heartbeat)| ep == 1 && fence == 1 && heartbeat >= 1)
    });
    eprintln!("capacity voters={member_count} initial_permit_ms={}", initial_start.elapsed().as_millis());

    let majority_start = if member_count == 3 { 1 } else { 2 };
    let loss_start = Instant::now();
    for daemon in daemons.iter_mut().skip(majority_start) {
        daemon.stop();
    }
    wait_until("old authority permit removal", Duration::from_secs(12), || {
        permit(refs[0], metadata.world_id).is_none()
    });
    eprintln!("capacity voters={member_count} quorum_loss_fencing_ms={}", loss_start.elapsed().as_millis());
    let old_epoch = refs[0].storage.load_epoch_record(metadata.world_id).unwrap();
    assert_eq!(old_epoch.epoch_number, 1);
    assert_eq!(old_epoch.mode, EpochMode::Quorum);

    for daemon in daemons.iter_mut().take(majority_start) {
        daemon.stop();
    }
    let majority = &refs[majority_start..];
    let recovery_start = Instant::now();
    let majority_addrs = majority.iter().map(|peer| address(peer)).collect::<Vec<_>>();
    let mut survivors = Vec::new();
    for (index, peer) in majority.iter().enumerate() {
        let bootstraps = majority_addrs.iter().take(index).cloned().collect::<Vec<_>>();
        survivors.push(spawn_daemon(peer, &bootstraps));
        thread::sleep(Duration::from_millis(300));
    }
    if !poll_until(Duration::from_secs(35), || {
        majority.iter().any(|peer| permit(peer, metadata.world_id).is_some_and(|(ep, fence, _)| ep == 2 && fence == 2))
    }) {
        // Capture the live observation before stopping only these disposable
        // fixture children. Read stable persisted records after they stop,
        // before TempDir cleanup destroys the competing promise evidence.
        let memory = swarm_cli::hosting_budget::memory_snapshot();
        let observed: Vec<_> = majority
            .iter()
            .zip(survivors.iter_mut())
            .map(|(peer, child)| (child.alive(), permit(peer, metadata.world_id)))
            .collect();
        for child in &mut survivors {
            child.stop();
        }
        eprintln!(
            "RECOVERY_TIMEOUT_HOST_MEMORY {}",
            match memory {
                Ok(value) => serde_json::json!({"state": "readable", "record": value}),
                Err(error) => serde_json::json!({"state": "unreadable", "error": error.to_string()}),
            }
        );
        for (peer, (alive, observed_permit)) in majority.iter().zip(observed) {
            let mut evidence = recovery_failure_evidence(peer, metadata.world_id);
            evidence["alive_at_timeout"] = serde_json::json!(alive);
            evidence["permit_at_timeout"] = serde_json::json!(observed_permit);
            eprintln!("RECOVERY_TIMEOUT_SURVIVOR {evidence}");
        }
        panic!("timed out waiting for majority recovery permit");
    }
    eprintln!(
        "capacity voters={member_count} surviving_voters={} recovery_permit_ms={}",
        majority.len(),
        recovery_start.elapsed().as_millis()
    );
    assert!(survivors.iter_mut().all(ManagedChild::alive));
}

#[test]
fn three_daemon_unclean_quorum_loss_never_falls_back_to_solo() {
    assert_unclean_quorum_loss_does_not_enter_solo(3);
}

#[test]
fn five_daemon_unclean_quorum_loss_never_falls_back_to_solo() {
    assert_unclean_quorum_loss_does_not_enter_solo(5);
}

#[test]
fn recovery_timeout_evidence_distinguishes_split_promises_missing_and_corrupt() {
    let peers = (0..5).map(|_| peer_fixture()).collect::<Vec<_>>();
    let refs = peers.iter().collect::<Vec<_>>();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(refs[0], &refs, "split-promise-evidence", &source_temp);
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source_temp.path().join("world"),
        authority: refs[0],
    };
    for peer in refs.iter().skip(1) {
        install_seed(peer, &seed);
    }
    let world = metadata.world_id;
    let mut hashes = Vec::new();
    for (voter, candidate) in [(refs[2], refs[2]), (refs[3], refs[2]), (refs[4], refs[4])] {
        let mut ballot = RecoveryBallotV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            base_epoch: epoch.epoch_number,
            base_fencing_token: epoch.fencing_token,
            target_epoch: epoch.epoch_number + 1,
            target_fencing_token: epoch.fencing_token + 1,
            round: 1,
            candidate_peer_id: candidate.identity.peer_id(),
            candidate_public_key: candidate.identity.public_key(),
            base_snapshot_hash: manifest.manifest_hash().unwrap(),
            base_state_hash: manifest.state_root,
            membership_hash: membership.record_hash().unwrap(),
            signature: Vec::new(),
        };
        sign_recovery_ballot(&candidate.identity, &mut ballot).unwrap();
        let mut vote = RecoveryVoteV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            ballot_hash: ballot.ballot_hash().unwrap(),
            base_epoch: ballot.base_epoch,
            target_epoch: ballot.target_epoch,
            round: ballot.round,
            candidate_peer_id: ballot.candidate_peer_id,
            voter_peer_id: voter.identity.peer_id(),
            voter_public_key: voter.identity.public_key(),
            signature: Vec::new(),
        };
        sign_recovery_vote(&voter.identity, &mut vote).unwrap();
        assert_eq!(
            voter.storage.promise_recovery_ballot_at(&epoch, &ballot, &vote).unwrap(),
            RecoveryPromiseResult::Accepted
        );
        let promise = voter.storage.load_recovery_promise(world).unwrap();
        let evidence = recovery_failure_evidence(voter, world);
        assert_eq!(evidence["promise"]["state"], "present");
        assert_eq!(evidence["promise"]["signatures_valid"], true);
        assert_eq!(evidence["promise"]["voter_matches_fixture"], true);
        assert_eq!(evidence["promise"]["record"], serde_json::to_value(promise).unwrap());
        assert_eq!(evidence["certificate"]["state"], "missing");
        assert_eq!(evidence["epoch"]["record"], serde_json::to_value(&epoch).unwrap());
        assert_eq!(evidence["membership"]["hash"], membership.record_hash().unwrap().to_string());
        hashes.push(evidence["promise"]["ballot_hash"].as_str().unwrap().to_owned());
    }
    assert_eq!(hashes[0], hashes[1]);
    assert_ne!(hashes[0], hashes[2]);
    assert_eq!(recovery_failure_evidence(refs[0], world)["promise"]["state"], "missing");
    let corrupt = refs[1].storage.world_dir(world).join("metadata/recovery-promise.postcard");
    fs::write(&corrupt, b"corrupt promise").unwrap();
    assert_eq!(recovery_failure_evidence(refs[1], world)["promise"]["state"], "unreadable");
    assert_eq!(fs::read(corrupt).unwrap(), b"corrupt promise");
}

#[test]
fn stale_removed_voter_prepare_blocks_old_quorum_and_receives_revocation() {
    let a = peer_fixture();
    let b = peer_fixture();
    let c = peer_fixture();
    let d = peer_fixture();
    let e = peer_fixture();
    let source_temp = tempfile::tempdir().unwrap();
    let (metadata, config, descriptor, membership, epoch, manifest) =
        build_seed(&a, &[&a, &b, &c, &d, &e], "membership-5-to-3-removal", &source_temp);
    let source = source_temp.path().join("world");
    let seed = Seed {
        metadata: &metadata,
        config: &config,
        descriptor: &descriptor,
        membership: &membership,
        epoch: &epoch,
        manifest: &manifest,
        source: &source,
        authority: &a,
    };
    for peer in [&b, &c, &d, &e] {
        install_seed(peer, &seed);
    }

    let mut proposed = MembershipRecordV1 {
        protocol_version: membership.protocol_version,
        world_id: metadata.world_id,
        epoch: membership.epoch,
        sequence: membership.sequence + 1,
        previous_membership_hash: Some(membership.record_hash().unwrap()),
        members: vec![member(&a), member(&b), member(&c)],
        authority_peer_id: a.identity.peer_id(),
        authority_public_key: a.identity.public_key(),
        signature: Vec::new(),
    };
    proposed.members.sort_by_key(|entry| entry.peer_id);
    a.identity.sign_membership(&mut proposed).unwrap();
    let proposal = MembershipProposalV1 { previous: membership.clone(), proposed: proposed.clone() };
    let signed_vote = |peer: &PeerFixture| {
        let mut vote = membership_vote_for(&proposal, peer.identity.peer_id(), peer.identity.public_key()).unwrap();
        vote.signature = peer.identity.sign(&vote.signing_bytes().unwrap());
        vote
    };
    let a_vote = signed_vote(&a);
    let c_vote = signed_vote(&c);
    let d_vote = signed_vote(&d);
    let certificate = swarm_protocol::MembershipCertificateV1 {
        proposal: proposal.clone(),
        votes: vec![a_vote, c_vote, d_vote.clone()],
    };
    swarm_consensus::validate_membership_certificate_shape(&certificate).unwrap();

    // D participated in the intersecting old quorum but missed the final commit.
    // Its durable prepare must therefore fence the stale {B,D,E} old majority.
    assert_eq!(d.storage.promise_membership_proposal(&proposal, &d_vote).unwrap(), MembershipPromiseResult::Accepted);
    a.storage.save_membership_certificate(&certificate).unwrap();
    a.storage.save_membership_record(&proposed).unwrap();
    let mut current_descriptor = descriptor.clone();
    current_descriptor.members = proposed.members.clone();
    current_descriptor.normalize();
    a.storage.save_world_descriptor(&current_descriptor).unwrap();

    let d_addr = address(&d);
    let mut daemon_d = spawn_daemon(&d, &[]);
    thread::sleep(Duration::from_millis(400));
    let mut daemon_b = spawn_daemon(&b, std::slice::from_ref(&d_addr));
    let mut daemon_e = spawn_daemon(&e, std::slice::from_ref(&d_addr));
    thread::sleep(Duration::from_secs(10));
    for peer in [&b, &d, &e] {
        assert!(permit(peer, metadata.world_id).is_none());
        assert_eq!(peer.storage.load_epoch_record(metadata.world_id).unwrap().epoch_number, 1);
    }
    assert!(d.storage.load_membership_promise(metadata.world_id).is_ok());
    assert!(daemon_b.alive() && daemon_d.alive() && daemon_e.alive());
    daemon_b.stop();
    daemon_d.stop();
    daemon_e.stop();

    // On reconnect the current authority must deliver the exact revocation
    // certificate even though D is no longer in the current descriptor.
    let a_addr = address(&a);
    let mut daemon_a = spawn_daemon(&a, &[]);
    thread::sleep(Duration::from_millis(500));
    let mut daemon_d = spawn_daemon(&d, std::slice::from_ref(&a_addr));
    wait_until("removed peer revocation certificate", Duration::from_secs(20), || {
        d.storage.load_membership_record(metadata.world_id).is_ok_and(|record| record == proposed)
            && d.storage
                .load_world_descriptor(metadata.world_id)
                .is_ok_and(|descriptor| descriptor.member(d.identity.peer_id()).is_none())
    });
    assert!(d.storage.load_membership_promise(metadata.world_id).is_err());
    assert!(permit(&d, metadata.world_id).is_none());
    assert!(daemon_a.alive() && daemon_d.alive());
    eprintln!("REMOVED_VOTER_FENCED_AND_REVOKED");
}
