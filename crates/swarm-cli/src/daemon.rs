use anyhow::{anyhow, bail, Context, Result};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Debug,
    sync::mpsc as sync_mpsc,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use swarm_cli::{
    authority_permit::{clear_permit, refresh_permit_if, PERMIT_HEARTBEAT_INTERVAL},
    game_route_api::{
        GameRouteApiOperation, GameRouteApiReply, GameRouteApiServer, GameRouteDiagnostic, GameRouteStatusV1,
    },
    historical_authority::{
        collect_replay_proof, load_staged_replay, publish_stale_replay, stale_replay_recipient_allowed,
        verify_and_stage_first_contact_replay, verify_and_stage_stale_replay, verify_replay_proof,
    },
    host_readiness::{self, PeerReadinessObservation},
    hosting_budget, launch_guard,
    live_authority::{SignedHostFabricAttestation, SignedLiveAuthoritySource},
    live_runtime_registry::LiveFabricRuntimeRegistry,
    migration::{self, clear_world_wake_request, world_wake_requested},
    replica_cache::{self, PayloadBudget},
    replication_pacing::{ChunkPlan, ReplicationPacer},
    support_metrics::{self, Metric, Outcome},
};
use swarm_consensus::{
    elect_authority, has_quorum, membership_vote_for, reconcile_solo_history, validate_membership_certificate_shape,
    validate_membership_proposal_shape, validate_recovery_certificate_shape, AuthorityCandidate, AuthorityGeneration,
    MembershipConsensusError, SoloReconciliation,
};
use swarm_core::{
    discovery::sign_discovery_freshness_vote,
    lifecycle::{verify_join_request_signature, verify_leave_request_signature, verify_sleep_record_signature},
    protocol_v2::{
        sign_recovery_ballot, sign_recovery_vote, sign_solo_branch, verify_recovery_ballot_signature,
        verify_recovery_vote_signature, verify_solo_branch_signature, verify_world_config_signature,
    },
    random_nonce, verify_invite_signature, verify_lease_signature, verify_membership_signature, verify_signature,
    verify_snapshot_signature, verify_transfer_signature, DataPaths, PeerIdentity,
};
use swarm_network::{
    game_route::FreshAuthoritySource,
    game_route_control::{GameRouteControlResponseV1, GameRouteRefusalV1},
    game_route_host::AuthenticatedGameRouteHostSigner,
    game_route_host_controller::{
        GameRouteHostControlService, GameRouteHostReplyAction, MAX_PENDING_HOST_ROUTE_ACTIONS,
    },
    game_route_host_service::BoundedGameRouteHostResponder,
    game_transport::{GameStreamReceiver, VerifiedGameRouteStatus},
    load_or_create_transport_key, validate_invite_addresses, validate_invite_dial_address, BlobResumeV1,
    HostCapabilityV1, HostRuntimeReadinessV1, NetworkEvent, ReplicaAckV1, ResponseChannel, ServerModsReadinessV1,
    SwarmNode, TransportPeerId, WireRequest, WireResponse, MAX_BLOB_CHUNK, MAX_INVITE_ADDRESSES,
    MAX_INVITE_ADDRESS_CHARS,
};
use swarm_protocol::{
    peer_id_from_public_key, AuthorityLeaseGrantV1, AuthorityTransferV1, BlobDescriptor, DiscoveryCanonicalHeadV1,
    DiscoveryFreshnessChallengeV1, DiscoveryFreshnessVoteV1, DiscoveryMembershipProofV1, EpochMode, EpochRecordV1,
    Hash32, HistoricalReplayProofV1, MembershipCertificateV1, MembershipProposalV1, MembershipRecordV1,
    MembershipVoteV1, PeerId, RecoveryBallotV1, RecoveryCertificateV1, RecoveryVoteV1, SleepRecordV1,
    SnapshotManifestV1, TransferPhase, WorldDescriptorV1, WorldId, WorldStatusV1, PROTOCOL_VERSION,
};
use swarm_storage::{
    control::StaleReplayAnchorV1, replica::ReplicationError, stale_replay::StaleReplayDownload,
    world::JoinDenialReason, ActiveReplicationLease, DurableMembershipPromiseV1, DurableRecoveryPromiseV1,
    MembershipPromiseResult, RecoveryPromiseResult, Storage, StorageError,
};
use tokio::time::MissedTickBehavior;
use tokio::{
    sync::{mpsc, watch, Semaphore},
    task::JoinHandle,
};
use tracing::{info, warn};

#[path = "daemon_game_gateway.rs"]
mod game_gateway;
#[path = "daemon_live_quorum.rs"]
mod live_quorum;
#[path = "daemon_local_live_authority.rs"]
mod local_live_authority;
#[path = "daemon_parallel_replication.rs"]
mod parallel_replication;
#[path = "daemon_remote_fabric.rs"]
mod remote_fabric;

const MAX_IN_FLIGHT_HOST_FABRIC_RPC: usize = 4;
const MAX_HOST_FABRIC_RPC_WAIT: Duration = Duration::from_millis(2_450);
const MAX_HISTORICAL_REPLAY_WORKERS: usize = 2;
const STALE_REPLAY_RETRY: Duration = Duration::from_secs(15);
const MAX_TRACKED_REPLAY_OFFERS: usize = 1024;

struct HistoricalReplayReply {
    // None is a targeted proactive offer, not a response to a pull.
    channel: Option<ResponseChannel<WireResponse>>,
    transport: TransportPeerId,
    requester: PeerId,
    world: WorldId,
    result: Option<(Hash32, Hash32, Vec<u8>)>,
}

struct HistoricalReplayPublication {
    world: WorldId,
    result: Result<(PeerId, ReplicaAckV1)>,
}

struct HostFabricReplyAction {
    channel: ResponseChannel<WireResponse>,
    transport_peer: TransportPeerId,
    application_peer: PeerId,
    world: WorldId,
    nonce: [u8; 32],
    signed: Option<SignedHostFabricAttestation>,
}

struct PendingRemoteFabricProof {
    world: WorldId,
    authority: PeerId,
    transport: TransportPeerId,
    nonce: [u8; 32],
    started: Instant,
    response: sync_mpsc::SyncSender<Result<SignedHostFabricAttestation>>,
}

struct CompletedGameRouteStatus {
    world: WorldId,
    selection_revision: u64,
    response: tokio::sync::oneshot::Sender<GameRouteApiReply>,
    status: GameRouteStatusV1,
    verified: Option<VerifiedGameRouteStatus>,
    started: Instant,
}

/// An unexpected daemon return must close the local game-route control TCP
/// listener. Dropping a bare JoinHandle would detach an orphaned listener.
struct AbortServerOnDrop(JoinHandle<()>);

impl Drop for AbortServerOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
use swarm_network::game_route_control::GameRouteControlRequestV1;

const AUTHORITY_LEASE_DURATION_MS: u64 = 5_000;
const RECOVERY_SETTLE_DELAY: Duration = Duration::from_secs(2);
const STATUS_FRESHNESS: Duration = Duration::from_secs(3);
// The network layer intentionally returns RATE_LIMITED after the authenticated
// request budget is exhausted. Back off beyond that admission window instead
// of dropping replication data or busy-looping against the secured transport.
const REPLICATION_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(11);
// Limit snapshot verification and consent-guarded transfer phase transitions
// running outside the mutable libp2p event loop.
const MAX_IN_FLIGHT_TRANSFER_STEPS: usize = 4;
const MAX_REMEMBERED_TRANSFER_ACKS: usize = 1024;
// Snapshot RPC has a 30-second transport deadline; don't start overlapping
// manifest negotiations for the same peer while one can still be in flight.
const TRANSFER_MANIFEST_RETRY: Duration = Duration::from_secs(35);
const CACHE_MANIFEST_RETRY: Duration = Duration::from_secs(5);
const BACKGROUND_STATUS_WORLD_BATCH: usize = 4;
const GAME_QUORUM_CONTEXT_DOMAIN: &[u8] = b"swarmcraft/game-live-quorum-context/v1\0";
const LIVE_QUORUM_VOTE_LIFETIME_MS: u64 = 3_000;
const LIVE_QUORUM_MAX_CLOCK_SKEW_MS: u64 = 500;
const MAX_IN_MEMORY_LIVE_QUORUM_VOTES: usize = 1_024;

#[derive(Debug, Clone)]
enum OutboundContext {
    Manifest { world: WorldId, transport: TransportPeerId, snapshot_number: u64, historical_membership: Option<Hash32> },
    BlobChunk { world: WorldId, snapshot_number: u64, hash: Hash32, next_offset: u64, finished: bool },
    PullChunk(parallel_replication::PullRequest),
    Lease { world: WorldId, peer: PeerId, generation: AuthorityGeneration, membership_hash: Hash32, sent_at: Instant },
    RecoveryBallot { world: WorldId, peer: PeerId, ballot_hash: Hash32 },
    Join { world: WorldId, peer: PeerId, invite_hash: Hash32, nonce: [u8; 32] },
    MembershipProposal { world: WorldId, peer: PeerId, proposal_hash: Hash32 },
    MembershipCommit { world: WorldId, peer: PeerId, sequence: u64 },
    Epoch { world: WorldId, peer: PeerId, generation: AuthorityGeneration },
    Status { world: WorldId, peer: PeerId },
    HostCapability { world: WorldId, peer: PeerId },
    Transfer { peer: PeerId, record: AuthorityTransferV1 },
    Sleep { peer: PeerId, record: SleepRecordV1 },
    LiveQuorum { id: u64, peer: PeerId },
    HistoricalReplayProof { world: WorldId, peer: PeerId, membership_hash: Hash32 },
    StaleReplayProof { peer: PeerId, anchor: Box<StaleReplayAnchorV1> },
    HistoricalReplayNext { world: WorldId },
}

#[derive(Debug, Clone)]
struct TransferDeliveryAck {
    peer: PeerId,
    record: AuthorityTransferV1,
}

#[derive(Debug, Clone, Copy)]
enum AutomatedTransferStep {
    Accept,
    Commit,
    Activate,
}

struct CompletedTransferStep {
    world: WorldId,
    step: AutomatedTransferStep,
    result: Result<()>,
}

#[derive(Debug, Clone, Copy)]
struct LeaseAck {
    generation: AuthorityGeneration,
    // Local signed membership at request time. This is not a signed
    // remote membership receipt; never reuse it after a roster change.
    membership_hash: Hash32,
    // Bound by the local request's send time, never the delayed reply.
    sent_at: Instant,
}

impl LeaseAck {
    fn fresh_for(self, generation: AuthorityGeneration, membership_hash: Hash32, now: Instant) -> bool {
        self.generation == generation
            && self.membership_hash == membership_hash
            && now
                .checked_duration_since(self.sent_at)
                .is_some_and(|age| age < Duration::from_millis(AUTHORITY_LEASE_DURATION_MS))
    }
}

#[derive(Debug, Clone, Copy)]
struct InboundLease {
    generation: AuthorityGeneration,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct ObservedStatus {
    status: WorldStatusV1,
    observed_at: Instant,
}

#[derive(Debug, Clone)]
struct ObservedCapability {
    capability: HostCapabilityV1,
    observed_at: Instant,
}

#[derive(Debug, Clone)]
struct ReplicationState {
    snapshot_number: u64,
    historical_membership: Option<Hash32>,
    pending: VecDeque<BlobResumeV1>,
    in_flight: bool,
    retry_at: Option<Instant>,
    last_sent_at: Option<Instant>,
    paced: bool,
}

#[derive(Debug)]
struct HistoricalInboundReplica {
    transport: TransportPeerId,
    authority: PeerId,
    membership_hash: Hash32,
    manifest_hash: Hash32,
    stale_download: Option<StaleReplayDownload>,
}

#[derive(Debug, Default)]
struct LeaseRuntime {
    authenticated_peers: HashMap<TransportPeerId, PeerId>,
    lease_acks: HashMap<(WorldId, PeerId), LeaseAck>,
    recovery_ballots: HashMap<WorldId, RecoveryBallotV1>,
    recovery_votes: HashMap<(WorldId, PeerId), RecoveryVoteV1>,
    membership_votes: HashMap<(WorldId, PeerId), MembershipVoteV1>,
    epoch_acks: HashMap<(WorldId, PeerId), AuthorityGeneration>,
    permit_heartbeats: HashMap<WorldId, u64>,
    inbound_leases: HashMap<WorldId, InboundLease>,
    peer_status: HashMap<(WorldId, PeerId), ObservedStatus>,
    peer_capability: HashMap<(WorldId, PeerId), ObservedCapability>,
    recovery_not_before: HashMap<WorldId, Instant>,
    // Bounded retry bookkeeping, not replica or authority evidence.
    canonical_payload_sent: HashMap<(WorldId, PeerId), (AuthorityGeneration, Instant)>,
    replications: HashMap<(TransportPeerId, WorldId), ReplicationState>,
    replication_pacer: ReplicationPacer,
    replica_budget: PayloadBudget,
    pulls: parallel_replication::PullRuntime,
    transfer_acks: Vec<TransferDeliveryAck>,
    transfer_replica_acks: HashMap<(WorldId, PeerId), Hash32>,
    sleep_acks: HashMap<(WorldId, PeerId), SleepRecordV1>,
    // Historical diagnostics only; never used by transfer or quorum gates.
    last_checkpoint_ack: HashMap<WorldId, (PeerId, ReplicaAckV1, Instant)>,
    // Exact offered hash and next permitted offer deadline.
    transfer_manifest_requests: HashMap<(WorldId, PeerId), (Hash32, Instant)>,
    background_status_cursor: usize,
    live_quorum_vote_nonces: HashMap<(WorldId, PeerId, [u8; 32]), u64>,
    historical_inbound: HashMap<WorldId, HistoricalInboundReplica>,
    // GC roots must outlive the entire inbound manifest negotiation, not
    // only each individual chunk write.
    inbound_replication_pins: HashMap<WorldId, ActiveReplicationLease>,
    stale_replay_requests: HashMap<(WorldId, PeerId), Instant>,
    replay_offers_sent: HashMap<(WorldId, PeerId), Instant>,
}

struct HandlerContext<'a> {
    paths: &'a DataPaths,
    identity: &'a PeerIdentity,
    storage: &'a Storage,
}

struct RequestState<'a> {
    pending_manifests: &'a mut HashMap<WorldId, SnapshotManifestV1>,
    outbound: &'a mut HashMap<String, OutboundContext>,
    leases: &'a mut LeaseRuntime,
    now: Instant,
}

struct LocalAuthorityContext<'a> {
    paths: &'a DataPaths,
    storage: &'a Storage,
    identity: &'a PeerIdentity,
    descriptor: &'a WorldDescriptorV1,
    epoch: &'a EpochRecordV1,
    generation: AuthorityGeneration,
}

pub async fn run(
    paths: &DataPaths,
    storage: &Storage,
    listen: &str,
    explicit_application_peers: &[String],
    live_runtime_registry: LiveFabricRuntimeRegistry,
) -> Result<()> {
    let started = Instant::now();
    let mut listener_observed = false;
    let identity = PeerIdentity::load_or_create(paths)?;
    let transport_key = load_or_create_transport_key(&paths.transport_key())?;
    let hello = identity.signed_peer_hello(vec![
        "snapshot-replication-v1".into(),
        swarm_network::REPLICA_PULL_CAPABILITY.into(),
        "membership-v1".into(),
        "membership-leave-v1".into(),
        "membership-joint-consensus-v1".into(),
        "authority-transfer-v1".into(),
        "authority-lease-v1".into(),
        "epoch-v1".into(),
        "sleep-wake-v1".into(),
        "relay-dcutr-v1".into(),
        "recovery-ballot-v1".into(),
        "world-config-v1".into(),
        "solo-history-v1".into(),
        "background-replica-v1".into(),
        "host-readiness-v1".into(),
        "historical-replay-proof-v1".into(),
        "historical-replay-offer-v1".into(),
    ])?;
    let mut node = SwarmNode::new(transport_key, hello, identity.network_signing_key())?;
    // Only the existing signed live quorum collector plus SAME supervised
    // token-authenticated FabricSession can authorize a host route. Missing
    // quorum/consent/fencing/IPC refuses, never falls back to migration Ready.
    let game_route_events =
        node.take_game_route_control_events().context("authenticated game-route control subscription already owned")?;
    node.listen(listen.parse().context("invalid listen multiaddress")?)?;
    dial_explicit_application_peers(&mut node, explicit_application_peers)?;
    dial_invite_bootstraps(storage, &identity, &mut node, &HashMap::new())?;
    info!(peer = %identity.peer_id(), %listen, "SwarmCraft daemon starting");

    let mut pending_manifests: HashMap<WorldId, SnapshotManifestV1> = HashMap::new();
    let mut outbound: HashMap<String, OutboundContext> = HashMap::new();
    let mut leases = LeaseRuntime { replication_pacer: ReplicationPacer::from_environment()?, ..Default::default() };
    let (live_quorum_client, mut live_quorum_commands) = live_quorum::channel();
    let mut live_quorum_driver = live_quorum::LiveQuorumDriver::default();
    let (remote_fabric_client, mut remote_fabric_commands) = remote_fabric::channel();
    let mut pending_remote_fabric: HashMap<String, PendingRemoteFabricProof> = HashMap::new();
    let provider = Arc::new(local_live_authority::DaemonLocalLiveAuthority::new(
        paths.clone(),
        identity.peer_id(),
        node.local_transport_peer_id(),
        live_quorum_client,
        remote_fabric_client,
        live_runtime_registry.clone(),
        tokio::runtime::Handle::current(),
    ));
    let authority = Arc::new(SignedLiveAuthoritySource::new(
        paths.clone(),
        identity.peer_id(),
        node.local_transport_peer_id(),
        node.game_authenticated_peers(),
        provider.clone(),
    ));
    let signer = Arc::new(AuthenticatedGameRouteHostSigner::new(
        identity.network_signing_key(),
        node.local_transport_peer_id(),
        authority.clone(),
        paths.root.join("game-route-offer-sequences"),
    ));
    let responder = Arc::new(BoundedGameRouteHostResponder::new(signer.clone()));
    let (route_reply_tx, mut route_replies) = mpsc::channel::<GameRouteHostReplyAction>(MAX_PENDING_HOST_ROUTE_ACTIONS);
    let (route_shutdown, route_shutdown_rx) = watch::channel(false);
    let route_control_task = tokio::spawn(
        GameRouteHostControlService::new(responder, game_route_events).run(route_reply_tx, route_shutdown_rx),
    );
    // On daemon exit dropping route_shutdown closes the controller's watch;
    // detached proof tasks cannot enqueue a route once its receiver closes.
    let _route_control_ownership = (route_shutdown, route_control_task);
    let (fabric_reply_tx, mut fabric_replies) = mpsc::channel::<HostFabricReplyAction>(MAX_IN_FLIGHT_HOST_FABRIC_RPC);
    let fabric_workers = Arc::new(Semaphore::new(MAX_IN_FLIGHT_HOST_FABRIC_RPC));
    let mut fabric_tasks = tokio::task::JoinSet::new();
    let (replay_reply_tx, mut replay_replies) = mpsc::channel::<HistoricalReplayReply>(MAX_HISTORICAL_REPLAY_WORKERS);
    let replay_workers = Arc::new(Semaphore::new(MAX_HISTORICAL_REPLAY_WORKERS));
    let mut replay_tasks = tokio::task::JoinSet::new();
    let (replay_publication_tx, mut replay_publications) =
        mpsc::channel::<HistoricalReplayPublication>(MAX_HISTORICAL_REPLAY_WORKERS);
    let mut replay_publications_in_flight = HashSet::new();
    let mut game_stream_receiver: Option<ActiveGameReceiver> = None;
    let api_server = GameRouteApiServer::bind(paths).await?;
    let (game_api_tx, mut game_api_requests) = mpsc::channel(8);
    let _api_owner = AbortServerOnDrop(tokio::spawn(async move {
        if let Err(error) = api_server.serve(game_api_tx).await {
            warn!(%error, "local game-route status endpoint stopped; all further native status checks will fail closed");
        }
    }));
    let mut gateways = game_gateway::GameGatewayController::default();
    let (status_done_tx, mut status_done_rx) = mpsc::channel::<CompletedGameRouteStatus>(8);
    let mut status_tasks = tokio::task::JoinSet::new();
    let (transfer_done_tx, mut transfer_done_rx) = mpsc::channel::<CompletedTransferStep>(MAX_IN_FLIGHT_TRANSFER_STEPS);
    let mut transfer_steps_in_flight = HashSet::new();
    let mut lease_tick = tokio::time::interval(PERMIT_HEARTBEAT_INTERVAL);
    lease_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut replication_tick = tokio::time::interval(Duration::from_millis(50));
    replication_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    leases.pulls.pacer = ReplicationPacer::from_environment()?;
    let mut pull_tick = tokio::time::interval(Duration::from_millis(100));
    pull_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut join_retry_tick = tokio::time::interval(Duration::from_secs(5));
    join_retry_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        leases.inbound_replication_pins.retain(|world, _| pending_manifests.contains_key(world));
        tokio::select! {
            Some(command) = game_api_requests.recv() => {
                match command.operation {
                    GameRouteApiOperation::Select => {
                        let reply = match gateways.select(
                            paths, storage, &identity, &node, authority.clone(), signer.clone(), command.world,
                        ).await {
                            Ok(()) => GameRouteApiReply::Selected,
                            Err(error) => {
                                warn!(world = %command.world, %error, "local Minecraft gateway selection denied");
                                GameRouteApiReply::Unavailable
                            }
                        };
                        let _ = command.response.send(reply);
                    }
                    GameRouteApiOperation::Status => {
                        if let Some((resolver, addr)) = gateways.status_source(command.world) {
                            let reply = status_done_tx.clone();
                            let revision = gateways.revision();
                            status_tasks.spawn(async move {
                                let started = Instant::now();
                                let (status, verified) = game_gateway::resolve_status(command.world, resolver, addr).await;
                                let _ = reply.try_send(CompletedGameRouteStatus {
                                    world: command.world, selection_revision: revision,
                                    response: command.response, status, verified, started,
                                });
                            });
                        } else {
                            support_metrics::observe(Metric::GameRoute, Outcome::GatewayUnavailable, None, None);
                            let _ = command.response.send(GameRouteApiReply::Status {
                                value: Box::new(GameRouteStatusV1::unavailable_with_reason(command.world, GameRouteDiagnostic::GatewayUnavailable)),
                            });
                        }
                    }
                }
            }
            finished = status_tasks.join_next(), if !status_tasks.is_empty() => {
                if let Some(Err(error)) = finished { warn!(%error, "fresh Minecraft route status verifier failed"); }
            }
            Some(completed) = status_done_rx.recv() => {
                let current_selection = gateways.revision() == completed.selection_revision
                    && gateways.active_world() == Some(completed.world);
                let mut value = if !current_selection {
                    GameRouteStatusV1::unavailable_with_reason(completed.world, GameRouteDiagnostic::GatewayUnavailable)
                } else if let Some(proof) = completed.verified {
                    if current_verified_route_status_matches(
                        paths, storage, &identity, &node, &live_runtime_registry,
                        completed.world, &proof,
                    ) {
                        completed.status
                    } else {
                        GameRouteStatusV1::unavailable_with_reason(completed.world, GameRouteDiagnostic::AuthorityChanged)
                    }
                } else {
                    // Only classify an exact current accepted remote authority
                    // as disconnected. Discovery hints and generic NAT status
                    // cannot establish which peer owns this world's authority.
                    let disconnected = storage.load_epoch_record(completed.world).is_ok_and(|epoch| {
                        epoch.authority_peer_id != identity.peer_id()
                            && swarm_cli::live_authority::verify_playable_epoch(storage, &epoch).is_ok()
                            && authorize_committed_member(storage, completed.world, identity.peer_id()).is_ok()
                            && node.game_authenticated_peers().read().is_ok_and(|peers|
                                !peers.values().any(|peer| *peer == epoch.authority_peer_id))
                    });
                    if disconnected {
                        GameRouteStatusV1::unavailable_with_reason(completed.world, GameRouteDiagnostic::PeerLinkUnavailable)
                    } else {
                        completed.status
                    }
                };
                if current_selection {
                    value.recent_session = gateways.recent_session(completed.world);
                }
                support_metrics::observe(Metric::GameRoute, support_metrics::route_outcome(&value), Some(completed.started), None);
                let _ = completed.response.send(GameRouteApiReply::Status { value: Box::new(value) });
            }
            Some(command) = live_quorum_commands.recv() => {
                live_quorum_driver.start(storage, &identity, &mut node, &mut outbound, &leases, command);
            }
            Some(command) = remote_fabric_commands.recv() => {
                let eligible = storage.load_epoch_record(command.world).is_ok_and(|epoch| {
                    swarm_cli::live_authority::verify_playable_epoch(storage, &epoch).is_ok() && epoch.authority_peer_id == command.authority
                }) && authorize_member(storage, command.world, command.authority).is_ok()
                    && command.authority != identity.peer_id()
                    && command.nonce != [0; 32]
                    && pending_remote_fabric.len() < remote_fabric::REMOTE_HOST_RPC_CAPACITY;
                let remote = if eligible {
                    leases.authenticated_peers.iter().find_map(|(transport, app)| {
                        (*app == command.authority && node.application_peer(transport) == Some(command.authority))
                            .then_some(*transport)
                    })
                } else { None };
                let result = remote.and_then(|transport| {
                    node.send_request(&transport, WireRequest::HostFabricChallenge {
                        world_id: command.world, nonce: command.nonce,
                    }).ok().map(|id| (transport, id))
                });
                if let Some((transport, id)) = result {
                    pending_remote_fabric.insert(request_key(&id), PendingRemoteFabricProof {
                        world: command.world, authority: command.authority, transport,
                        nonce: command.nonce, started: Instant::now(), response: command.response,
                    });
                } else {
                    let _ = command.response.try_send(Err(anyhow!(
                        "no application-authenticated current authority for fresh remote Fabric proof"
                    )));
                }
            }
            completed = fabric_tasks.join_next(), if !fabric_tasks.is_empty() => {
                if let Some(Err(error)) = completed {
                    warn!(%error, "signed host Fabric proof worker failed");
                }
            }
            completed = replay_tasks.join_next(), if !replay_tasks.is_empty() => {
                if let Some(Err(error)) = completed {
                    warn!(%error, "historical replay worker failed");
                }
            }
            Some(publication) = replay_publications.recv() => {
                replay_publications_in_flight.remove(&publication.world);
                support_metrics::observe(Metric::HistoricalPublication,
                    if publication.result.is_ok() { Outcome::Completed } else { Outcome::Deferred }, None, None);
                match publication.result {
                    Ok((peer, ack)) => {
                        // Do not retain observations collected immediately
                        // before a publication's durable fence was installed.
                        clear_replay_runtime(&mut leases, &mut outbound, publication.world);
                        // Completion is only a replica receipt. It cannot
                        // create a lease or bypass the live freshness quorum.
                        if storage.load_epoch_record(publication.world).is_ok_and(|epoch| epoch.authority_peer_id == peer)
                            && storage.latest_snapshot(publication.world).ok().flatten().is_some_and(|manifest| replica_ack_matches_manifest(&ack, &manifest).unwrap_or(false))
                            && authorize_member(storage, publication.world, peer).is_ok()
                        {
                            if let Some((transport, _)) = leases.authenticated_peers.iter().find(|(transport, app)| **app == peer && node.application_peer(transport) == Some(peer)) {
                                let _ = node.send_request(transport, WireRequest::ReplicaAck(ack));
                            }
                        }
                        info!(world = %publication.world, "historical replay fully published; fresh live quorum remains required");
                    }
                    Err(error) => warn!(world = %publication.world, %error, "historical replay publication deferred"),
                }
            }
            Some(reply) = replay_replies.recv() => {
                // Recheck the authenticated connection and exact canonical
                // membership/epoch AFTER the worker finishes. Historical
                // data must not be disclosed to a newly removed member.
                let bytes = reply.result.and_then(|(membership_hash, epoch_hash, bytes)| {
                    (node.application_peer(&reply.transport) == Some(reply.requester)
                        && authorize_member(storage, reply.world, reply.requester).is_ok()
                        && storage.load_membership_record(reply.world).is_ok_and(|record| {
                            record.record_hash().ok() == Some(membership_hash)
                                && record.members.iter().any(|member| !member.banned && member.peer_id == reply.requester)
                        })
                        && storage.load_epoch_record(reply.world).is_ok_and(|epoch| {
                            epoch.authority_peer_id == identity.peer_id()
                                && epoch.record_hash().ok() == Some(epoch_hash)
                        }))
                        .then_some(bytes)
                });
                if let Some(channel) = reply.channel {
                    let response = WireResponse::HistoricalReplayProof(bytes);
                    if response.validate_limits().is_ok() {
                        let _ = node.respond(channel, response);
                    } else {
                        let _ = node.respond(channel, WireResponse::HistoricalReplayProof(None));
                    }
                } else if let Some(proof) = bytes {
                    // The exact current signed membership and connection
                    // were checked again above. Never broadcast this world
                    // or solicit an unrecognized peer using its private ID.
                    let _ = node.send_request(&reply.transport, WireRequest::HistoricalReplayOffer {
                        world_id: reply.world, proof,
                    });
                }
            }
            Some(reply) = fabric_replies.recv() => {
                // Requester might have disconnected or rotated its Noise-
                // authenticated application identity during the IPC request.
                let current = node.application_peer(&reply.transport_peer) == Some(reply.application_peer);
                let signed = if current && reply.signed.as_ref().is_some_and(|signed| {
                    current_host_fabric_reply_is_safe(
                        paths, storage, &identity, &node, &live_runtime_registry,
                        reply.world, reply.application_peer, reply.nonce, signed,
                    )
                }) {
                    reply.signed.and_then(|signed| postcard::to_allocvec(&signed).ok())
                } else {
                    None
                };
                let response = WireResponse::HostFabricAttestation(signed);
                if response.validate_limits().is_ok() {
                    let _ = node.respond(reply.channel, response);
                } else {
                    let _ = node.respond(reply.channel, WireResponse::HostFabricAttestation(None));
                }
            }
            Some(action) = route_replies.recv() => {
                let authenticated = node.application_peer(&action.transport_peer) == Some(action.application_peer);
                let safe = authenticated && queued_game_route_response_current(
                    paths, storage, &identity, &live_runtime_registry, &action.response,
                );
                let response = if safe {
                    action.response
                } else {
                    GameRouteControlResponseV1::Refused(GameRouteRefusalV1::FencedOrConsentWithdrawn)
                };
                if let Err(error) = node.respond_game_route(action.channel, response) {
                    tracing::debug!(%error, "game route response could not be delivered on authenticated connection");
                }
            }
            _ = join_retry_tick.tick() => {
                // Reconnect only the bounded, validated explicit dial hints.
                // A failed initial dial or a replacement rejected by the
                // remote must not strand an otherwise authorized voter.
                // SwarmNode coalesces dials while connected or already dialing.
                if let Err(error) = dial_explicit_application_peers(&mut node, explicit_application_peers) {
                    warn!(%error, "explicit application peer reconnect deferred");
                }
                // Desktop stages invitations while its daemon is already running.
                // Retry only signed, unexpired requests to authenticated inviters.
                if let Err(error) = dial_invite_bootstraps(storage, &identity, &mut node, &leases.authenticated_peers) {
                    warn!(%error, "pending invite dial deferred");
                }
                for (transport, peer) in &leases.authenticated_peers {
                    if node.application_peer(transport) == Some(*peer) {
                        if let Err(error) = push_pending_membership_requests(storage, &mut node, transport, *peer, &mut outbound) {
                            warn!(%peer, %error, "pending membership delivery deferred");
                        }
                    }
                }
                if let Err(error) = request_background_replica_statuses(storage, &identity, &mut node, &mut outbound, &mut leases) {
                    warn!(%error, "background replica status polling deferred");
                }
                match drive_historical_replay_downloads(storage, &identity, &mut node, &mut outbound, &leases) {
                    Ok(ready) => {
                        for world in ready {
                            if replay_publications_in_flight.contains(&world) { continue; }
                            let Ok(slot) = Arc::clone(&replay_workers).try_acquire_owned() else { break };
                            replay_publications_in_flight.insert(world);
                            let storage = storage.clone();
                            let local = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                            let replies = replay_publication_tx.clone();
                            replay_tasks.spawn_blocking(move || {
                                let _slot = slot;
                                let result = publish_historical_replay(&storage, &local, world);
                                let _ = replies.blocking_send(HistoricalReplayPublication { world, result });
                            });
                        }
                    }
                    Err(error) => warn!(%error, "historical replay download deferred"),
                }
                match drive_stale_replay_downloads(storage, &identity, &mut node, &mut outbound, &leases) {
                    Ok(ready) => {
                        for world in ready {
                            if replay_publications_in_flight.contains(&world) { continue; }
                            let Ok(slot) = Arc::clone(&replay_workers).try_acquire_owned() else { break };
                            replay_publications_in_flight.insert(world);
                            // Do not carry stale lease/readiness observations
                            // across the publication boundary.
                            clear_permit(paths, world)?;
                            clear_replay_runtime(&mut leases, &mut outbound, world);
                            pending_manifests.remove(&world);
                            leases.historical_inbound.remove(&world);
                            let storage = storage.clone();
                            let local = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                            let replies = replay_publication_tx.clone();
                            replay_tasks.spawn_blocking(move || {
                                let _slot = slot;
                                let result = publish_stale_historical_replay(&storage, &local, world);
                                let _ = replies.blocking_send(HistoricalReplayPublication { world, result });
                            });
                        }
                    }
                    Err(error) => warn!(%error, "isolated stale replay download deferred"),
                }
                leases.historical_inbound.retain(|world, pending| {
                    let current = if let Some(download) = &pending.stale_download {
                        download.is_current()
                    } else {
                        first_contact_target_matches(storage, *world, pending.authority, pending.membership_hash).unwrap_or(false)
                    };
                    if !current {
                        pending_manifests.remove(world);
                        false
                    } else {
                        true
                    }
                });
            }
            _ = pull_tick.tick(), if leases.pulls.has_work() => {
                let context = HandlerContext { paths, identity: &identity, storage };
                if let Err(error) = parallel_replication::drive(&context, &mut node, &mut pending_manifests, &mut outbound, &mut leases, Instant::now()) {
                    warn!(%error, "receiver-driven replication deferred");
                }
            }
            _ = replication_tick.tick(), if !leases.replications.is_empty() => {
                let context = HandlerContext { paths, identity: &identity, storage };
                retry_due_replication(&context, &mut node, &mut outbound, &mut leases, Instant::now())?;
            }
            _ = lease_tick.tick() => {
                // Status hints expire after three seconds. The slower
                // invitation retry tick (five seconds) cannot reliably
                // consume a player-only peer's previous status response.
                if let Err(error) = request_historical_replay_proofs(storage, &identity, &mut node, &mut outbound, &mut leases) {
                    warn!(%error, "historical replay proof request deferred");
                }
                if let Err(error) = request_stale_replay_proofs(storage, &identity, &mut node, &mut outbound, &mut leases) {
                    warn!(%error, "stale replica proof request deferred");
                }
                // Do not consume the last proof-worker slot with optional
                // discovery; ordinary pulls and publication take priority.
                if replay_workers.available_permits() == MAX_HISTORICAL_REPLAY_WORKERS {
                    match select_historical_replay_offer(storage, &identity, &node, &mut leases) {
                        Ok(Some((world, transport, recipient))) => {
                            if let Ok(slot) = Arc::clone(&replay_workers).try_acquire_owned() {
                                let storage = storage.clone();
                                let signer = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                                let replies = replay_reply_tx.clone();
                                replay_tasks.spawn_blocking(move || {
                                    let _slot = slot;
                                    let result = collect_member_replay_proof(&storage, &signer, world, recipient).ok();
                                    let _ = replies.try_send(HistoricalReplayReply { channel: None, transport, requester: recipient, world, result });
                                });
                            }
                        }
                        Ok(None) => {}
                        Err(error) => warn!(%error, "targeted historical proof offer deferred"),
                    }
                }
                pending_remote_fabric.retain(|_, pending| {
                    if pending.started.elapsed() >= remote_fabric::REMOTE_HOST_RPC_TIMEOUT {
                        let _ = pending.response.try_send(Err(anyhow!("remote signed Fabric IPC proof timed out")));
                        false
                    } else { true }
                });
                maintain_game_stream_receiver(
                    paths, storage, &identity, &node, &live_runtime_registry,
                    &authority, &mut game_stream_receiver,
                );
                live_quorum_driver.expire(Instant::now());
                maintain_authority_leases(
                    paths,
                    storage,
                    &identity,
                    &mut node,
                    &mut outbound,
                    &mut leases,
                    Instant::now(),
                )?;
                if let Err(error) = drive_staged_transfers(
                    TransferDriveContext {
                        paths,
                        storage,
                        identity: &identity,
                        completed: &transfer_done_tx,
                        in_flight: &mut transfer_steps_in_flight,
                    },
                    &mut node,
                    &mut outbound,
                    &mut leases,
                ) {
                    warn!(%error, "automated transfer tick blocked; preserving signed phase and retrying");
                }
            }
            Some(done) = transfer_done_rx.recv() => {
                transfer_steps_in_flight.remove(&done.world);
                match done.result {
                    Ok(()) => info!(world = %done.world, step = ?done.step, "signed transfer step committed locally"),
                    Err(error) => warn!(world = %done.world, step = ?done.step, %error, "automatic transfer step refused; signed state remains available for retry"),
                }
            }
            event = node.next_event() => {
                match event? {
                    NetworkEvent::Listening { address } => {
                        if !listener_observed {
                            listener_observed = true;
                            support_metrics::observe(Metric::DaemonListener, Outcome::Completed, Some(started), None);
                        }
                        info!(%address, "daemon listening");
                    }
                    NetworkEvent::Authenticated { transport_peer, application_peer } => {
                        leases.authenticated_peers.insert(transport_peer, application_peer);
                        info!(transport = %transport_peer, peer = %application_peer, "peer authenticated");
                        push_pending_membership_requests(storage, &mut node, &transport_peer, application_peer, &mut outbound)?;
                        push_known_worlds(
                            storage,
                            &mut node,
                            &transport_peer,
                            application_peer,
                            identity.peer_id(),
                            &mut outbound,
                        )?;
                    }
                    NetworkEvent::InboundRequest { transport_peer, request, channel } => {
                        let application_peer = node
                            .application_peer(&transport_peer)
                            .context("authenticated request lost application peer mapping")?;
                        if let WireRequest::HistoricalReplayOffer { world_id, proof } = &request {
                            let world = *world_id;
                            // Generic receipt is not an admission or replica
                            // acknowledgement. It discloses neither local
                            // world existence nor the outcome of verification.
                            let _ = node.respond(channel, WireResponse::HistoricalReplayScheduled);
                            if request.validate_limits().is_ok()
                                && leases.authenticated_peers.get(&transport_peer) == Some(&application_peer)
                                && node.application_peer(&transport_peer) == Some(application_peer)
                            {
                                if let Ok(slot) = Arc::clone(&replay_workers).try_acquire_owned() {
                                    let storage = storage.clone();
                                    let local = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                                    let bytes = proof.clone();
                                    replay_tasks.spawn_blocking(move || {
                                        let _slot = slot;
                                        if let Err(error) = verify_and_stage_offered_replay(&storage, &local, world, application_peer, &bytes) {
                                            tracing::debug!(%world, peer = %application_peer, %error, "targeted historical proof offer refused");
                                        } else {
                                            info!(%world, peer = %application_peer, "certified historical proof offer pinned; no live authority granted");
                                        }
                                    });
                                }
                            }
                            continue;
                        }
                        if let WireRequest::HistoricalReplayProof { world_id } = &request {
                            let world = *world_id;
                            let accepted = authorize_committed_member(storage, world, application_peer).is_ok()
                                && storage.load_epoch_record(world).is_ok_and(|epoch| {
                                    epoch.authority_peer_id == identity.peer_id()
                                        && epoch.authority_public_key == identity.public_key()
                                })
                                && node.application_peer(&transport_peer) == Some(application_peer);
                            let slot = if accepted { Arc::clone(&replay_workers).try_acquire_owned().ok() } else { None };
                            if let Some(slot) = slot {
                                let storage = storage.clone();
                                let signer = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                                let replies = replay_reply_tx.clone();
                                replay_tasks.spawn_blocking(move || {
                                    let _slot = slot;
                                    let result = collect_member_replay_proof(&storage, &signer, world, application_peer);
                                    let result = match result {
                                        Ok(value) => Some(value),
                                        Err(error) => {
                                            tracing::debug!(%world, %error, "historical replay proof refused");
                                            None
                                        }
                                    };
                                    let _ = replies.try_send(HistoricalReplayReply { channel: Some(channel), transport: transport_peer, requester: application_peer, world, result });
                                });
                            } else {
                                let _ = node.respond(channel, WireResponse::HistoricalReplayProof(None));
                            }
                            continue;
                        }
                        if let WireRequest::HostFabricChallenge { world_id, nonce } = &request {
                            let (world_id, nonce) = (*world_id, *nonce);
                            let accepted = nonce != [0; 32]
                                && authorize_member(storage, world_id, application_peer).is_ok()
                                && node.application_peer(&transport_peer) == Some(application_peer);
                            let slot = if accepted { Arc::clone(&fabric_workers).try_acquire_owned().ok() } else { None };
                            if let Some(slot) = slot {
                                let source = Arc::clone(&provider);
                                let replies = fabric_reply_tx.clone();
                                fabric_tasks.spawn(async move {
                                    let job = tokio::task::spawn_blocking(move || {
                                        let _slot = slot;
                                        source.attest_remote_requester(world_id, application_peer, nonce)
                                    });
                                    let signed = match tokio::time::timeout(MAX_HOST_FABRIC_RPC_WAIT, job).await {
                                        Ok(Ok(Ok(proof))) => Some(proof),
                                        Ok(Ok(Err(error))) => {
                                            tracing::debug!(world = %world_id, %error, "host Fabric attestation refused");
                                            None
                                        }
                                        Ok(Err(error)) => {
                                            warn!(world = %world_id, %error, "host Fabric worker crashed");
                                            None
                                        }
                                        Err(_) => None,
                                    };
                                    let _ = replies.try_send(HostFabricReplyAction {
                                        channel, transport_peer, application_peer, world: world_id, nonce, signed,
                                    });
                                });
                            } else {
                                let _ = node.respond(channel, WireResponse::HostFabricAttestation(None));
                            }
                            continue;
                        }
                        let context = HandlerContext { paths, identity: &identity, storage };
                        let mut state = RequestState {
                            pending_manifests: &mut pending_manifests,
                        outbound: &mut outbound,
                            leases: &mut leases,
                            now: Instant::now(),
                        };
            if let Err(error) = handle_request(
                &context,
                &mut node,
                transport_peer,
                application_peer,
                request,
                channel,
                &mut state,
            ) {
                warn!(peer = %application_peer, %error, "inbound authenticated request rejected");
            }
                    }
                    NetworkEvent::Response { transport_peer, request_id, response } => {
                        if let Some(pending) = pending_remote_fabric.remove(&request_key(&request_id)) {
                            let verified = verify_remote_host_fabric_rpc(
                                storage, &node, identity.peer_id(), transport_peer, &pending, response,
                            );
                            let _ = pending.response.try_send(verified);
                            continue;
                        }
                        // Receiving HelloAccepted means the remote has authenticated our
                        // signed PeerHello. If we have also authenticated theirs, both sides
                        // can now safely accept canonical world synchronization requests.
                        // Re-push here because the earlier Authenticated event can race the
                        // remote handshake and be rejected with HANDSHAKE_REQUIRED.
                        if matches!(response, WireResponse::HelloAccepted { .. }) {
                            if let Some(application_peer) = node.application_peer(&transport_peer) {
                                leases.authenticated_peers.insert(transport_peer, application_peer);
                                push_pending_membership_requests(
                                    storage,
                                    &mut node,
                                    &transport_peer,
                                    application_peer,
                                    &mut outbound,
                                )?;
                                push_known_worlds(
                                    storage,
                                    &mut node,
                                    &transport_peer,
                                    application_peer,
                                    identity.peer_id(),
                                    &mut outbound,
                                )?;
                            }
                        }
                        let context = outbound.remove(&request_key(&request_id));
                        match context {
                            Some(OutboundContext::PullChunk(request)) => {
                                let context = HandlerContext { paths, identity: &identity, storage };
                                parallel_replication::response(&context, &node, (transport_peer, request, response),
                                    &pending_manifests, &mut leases, Instant::now());
                            }
                            Some(OutboundContext::LiveQuorum { id, peer }) => {
                                live_quorum_driver.on_response(
                                    storage,
                                    &identity,
                                    &node,
                                    &leases,
                                    live_quorum::InboundVoteResult { id, peer, transport: transport_peer, response },
                                );
                            }
                            Some(OutboundContext::HistoricalReplayProof { world, peer, membership_hash }) => {
                                if node.application_peer(&transport_peer) != Some(peer)
                                    || leases.authenticated_peers.get(&transport_peer) != Some(&peer)
                                {
                                    continue;
                                }
                                if response.validate_limits().is_err() {
                                    continue;
                                }
                                if let WireResponse::HistoricalReplayProof(Some(bytes)) = response {
                                    if let Ok(slot) = Arc::clone(&replay_workers).try_acquire_owned() {
                                        let storage = storage.clone();
                                        let local = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                                        replay_tasks.spawn_blocking(move || {
                                            let _slot = slot;
                                            if let Err(error) = verify_and_stage_replay_proof(&storage, &local, world, peer, membership_hash, &bytes) {
                                                warn!(%world, %peer, %error, "historical replay proof rejected");
                                            } else {
                                                info!(%world, %peer, "signed historical replay proof staged; live authority remains unavailable");
                                            }
                                        });
                                    }
                                }
                            }
                            Some(OutboundContext::StaleReplayProof { peer, anchor }) => {
                                if node.application_peer(&transport_peer) != Some(peer)
                                    || leases.authenticated_peers.get(&transport_peer) != Some(&peer)
                                    || response.validate_limits().is_err()
                                {
                                    continue;
                                }
                                if let WireResponse::HistoricalReplayProof(Some(bytes)) = response {
                                    if let Ok(slot) = Arc::clone(&replay_workers).try_acquire_owned() {
                                        let storage = storage.clone();
                                        let local = PeerIdentity::from_secret_bytes(identity.network_signing_key().to_bytes());
                                        replay_tasks.spawn_blocking(move || {
                                            let _slot = slot;
                                            let world = anchor.epoch.world_id;
                                            let result = (|| -> Result<()> {
                                                let proof: HistoricalReplayProofV1 = postcard::from_bytes(&bytes)?;
                                                verify_and_stage_stale_replay(&storage, &local, peer, &anchor, proof)
                                            })();
                                            if let Err(error) = result {
                                                warn!(%world, %peer, %error, "stale replica history rejected");
                                            } else {
                                                info!(%world, %peer, "signed successor history pinned to stale replica; canonical state unchanged");
                                            }
                                        });
                                    }
                                }
                            }
                            other => handle_response(
                                &HandlerContext { paths, identity: &identity, storage },
                                &mut node,
                                &transport_peer,
                                other,
                                response,
                                &mut outbound,
                                &mut leases,
                            )?,
                        }
                    }
                    NetworkEvent::OutboundFailure { transport_peer, request_id, error } => {
                        if let Some(pending) = pending_remote_fabric.remove(&request_key(&request_id)) {
                            let _ = pending.response.try_send(Err(anyhow!("remote host Fabric RPC failed: {error}")));
                            continue;
                        }
                        if let Some(context) = outbound.remove(&request_key(&request_id)) {
                            match context {
                                OutboundContext::Lease { world, peer, generation, membership_hash, sent_at } => {
                                    if leases.lease_acks.get(&(world, peer)).is_some_and(|ack|
                                        ack.generation == generation && ack.membership_hash == membership_hash && ack.sent_at <= sent_at)
                                    {
                                        leases.lease_acks.remove(&(world, peer));
                                    }
                                }
                                OutboundContext::RecoveryBallot { world, peer, ballot_hash } => {
                                    discard_recovery_vote_for_request(&mut leases, world, peer, ballot_hash);
                                }
                                OutboundContext::MembershipProposal { world, peer, .. } => {
                                    leases.membership_votes.remove(&(world, peer));
                                }
                                OutboundContext::Join { .. } | OutboundContext::MembershipCommit { .. } => {}
                                OutboundContext::Epoch { world, peer, .. } => {
                                    leases.epoch_acks.remove(&(world, peer));
                                }
                                OutboundContext::Status { world, peer } => {
                                    leases.peer_status.remove(&(world, peer));
                                }
                                OutboundContext::HostCapability { world, peer } => {
                                    leases.peer_capability.remove(&(world, peer));
                                }
                                OutboundContext::Transfer { .. } | OutboundContext::Sleep { .. } => {}
                                OutboundContext::LiveQuorum { id, .. } => {
                                    live_quorum_driver.fail(id, anyhow!("fresh-quorum signature RPC failed"));
                                }
                                OutboundContext::Manifest { .. } => {}
                                OutboundContext::HistoricalReplayProof { .. } | OutboundContext::HistoricalReplayNext { .. } | OutboundContext::StaleReplayProof { .. } => {}
                                OutboundContext::PullChunk(request) => {
                                    leases.pulls.failure(&request, Instant::now(), Duration::from_secs(3));
                                }
                                OutboundContext::BlobChunk { world, .. } => {
                                    leases.replications.remove(&(transport_peer, world));
                                }
                            }
                        }
                        warn!(transport = %transport_peer, %error, "outbound peer request failed; replication will renegotiate after reconnect");
                    }
                    NetworkEvent::Disconnected { transport_peer } | NetworkEvent::Connected { transport_peer } => {
                        // ConnectionEstablished also revokes old connection-bound
                        // authentication inside SwarmNode, even if another physical
                        // connection is still open. Never keep an old lease/vote
                        // or flood the replacement with pre-auth requests.
                        pending_remote_fabric.retain(|_, pending| {
                            if pending.transport == transport_peer {
                                let _ = pending.response.try_send(Err(anyhow!("remote Fabric authority disconnected")));
                                false
                            } else { true }
                        });
                        live_quorum_driver.on_disconnect(&transport_peer);
                        if let Some(application_peer) = leases.authenticated_peers.remove(&transport_peer) {
                            discard_peer_outbound_contexts(&mut outbound, transport_peer, application_peer);
                            leases.lease_acks.retain(|(_, peer), _| *peer != application_peer);
                            leases.recovery_votes.retain(|(_, peer), _| *peer != application_peer);
                            leases.membership_votes.retain(|(_, peer), _| *peer != application_peer);
                            leases.epoch_acks.retain(|(_, peer), _| *peer != application_peer);
                            leases.peer_status.retain(|(_, peer), _| *peer != application_peer);
                            leases.peer_capability.retain(|(_, peer), _| *peer != application_peer);
                            leases.transfer_acks.retain(|ack| ack.peer != application_peer);
                            leases.transfer_replica_acks.retain(|(_, peer), _| *peer != application_peer);
                            leases.sleep_acks.retain(|(_, peer), _| *peer != application_peer);
                            leases.transfer_manifest_requests.retain(|(_, peer), _| *peer != application_peer);
                            leases.canonical_payload_sent.retain(|(_, peer), _| *peer != application_peer);
                            leases.historical_inbound.retain(|world, replica| {
                                if replica.transport == transport_peer {
                                    pending_manifests.remove(world);
                                    false
                                } else {
                                    true
                                }
                            });
                            leases.stale_replay_requests.retain(|(_, peer), _| *peer != application_peer);
                            leases.replay_offers_sent.retain(|(_, peer), _| *peer != application_peer);
                        }
                        leases.replications.retain(|(peer, _), _| *peer != transport_peer);
                        leases.pulls.disconnect(&mut outbound, transport_peer, Instant::now());
                        info!(transport = %transport_peer, "transport session changed; fresh connection-bound proof required");
                    }
                    NetworkEvent::Discovered { transport_peer, address } => {
                        info!(transport = %transport_peer, %address, "peer discovered");
                    }
                }
            }
        }
    }
}

/// Assert the typed refusal contract in tests without granting a route.
#[cfg(test)]
fn disabled_game_route_response(
    request: &GameRouteControlRequestV1,
    authenticated: bool,
) -> GameRouteControlResponseV1 {
    let reason = if !authenticated {
        GameRouteRefusalV1::Unauthorized
    } else if request.validate().is_err() {
        GameRouteRefusalV1::ExpiredOrMalformed
    } else {
        GameRouteRefusalV1::QuorumUnavailable
    };
    GameRouteControlResponseV1::Refused(reason)
}

/// Last-mile denial-only fence: a proof can finish concurrently with a
/// transfer, consent withdrawal or disconnect while waiting in the reply
/// channel. Recheck before sending. This MUST NOT replace the signer's full
/// fresh-quorum and authenticated Fabric proof checks.
fn queued_game_route_response_current(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    registry: &LiveFabricRuntimeRegistry,
    response: &GameRouteControlResponseV1,
) -> bool {
    let (world, epoch_number, fencing_token, authority_peer, consent_revision) = match response {
        GameRouteControlResponseV1::Offer(offer) => {
            (offer.world_id, offer.epoch, offer.fencing_token, offer.authority_peer_id, Some(offer.consent_revision))
        }
        GameRouteControlResponseV1::ChallengeResponse(reply) => {
            (reply.challenge.world_id, reply.epoch, reply.fencing_token, reply.authority_peer_id, None)
        }
        GameRouteControlResponseV1::Refused(_) => return true,
    };
    authority_peer == identity.peer_id()
        && local_host_generation_eligible(
            paths,
            storage,
            identity,
            registry,
            HostRouteGeneration { world, epoch_number, fencing_token, consent_revision },
        )
}

/// Denial-only final edge check on a signed remote Fabric IPC reply. The
/// remote requester must still independently verify the signed canonical
/// majority, membership, checkpoint, consent and entire Fabric transcript.
#[allow(clippy::too_many_arguments)]
fn current_host_fabric_reply_is_safe(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    node: &SwarmNode,
    registry: &LiveFabricRuntimeRegistry,
    world: WorldId,
    requester: PeerId,
    nonce: [u8; 32],
    attestation: &SignedHostFabricAttestation,
) -> bool {
    let Ok(now) = unix_millis() else { return false };
    if attestation.world_id != world
        || attestation.requester_peer_id != requester
        || attestation.challenge_nonce != nonce
        || attestation.authority_peer_id != identity.peer_id()
        || attestation.authority_public_key != identity.public_key()
        || attestation.authority_transport_peer != node.local_transport_peer_id().to_bytes()
        || attestation.verify(now).is_err()
        || !local_host_generation_eligible(
            paths,
            storage,
            identity,
            registry,
            HostRouteGeneration {
                world,
                epoch_number: attestation.canonical.epoch,
                fencing_token: attestation.canonical.fencing_token,
                consent_revision: Some(attestation.consent_revision),
            },
        )
    {
        return false;
    }
    let Ok(Some(snapshot)) = storage.latest_snapshot(world) else { return false };
    matches!(snapshot.manifest_hash(), Ok(hash) if hash == attestation.canonical.checkpoint_hash)
        && snapshot.state_root == attestation.canonical.state_root
}

/// Network envelopes are not trust. Each remote signed runtime attestation
/// must be bound to the exact still-authenticated authority transport and
/// original requester nonce, with current locally accepted canonical state.
/// The independent SignedLiveAuthoritySource additionally validates majority
/// quorum, membership history, consent and full checkpoint byte integrity.
fn verify_remote_host_fabric_rpc(
    storage: &Storage,
    node: &SwarmNode,
    local_peer: PeerId,
    transport: TransportPeerId,
    pending: &PendingRemoteFabricProof,
    response: WireResponse,
) -> Result<SignedHostFabricAttestation> {
    if pending.started.elapsed() >= remote_fabric::REMOTE_HOST_RPC_TIMEOUT
        || transport != pending.transport
        || node.application_peer(&transport) != Some(pending.authority)
        || response.validate_limits().is_err()
    {
        anyhow::bail!("remote Fabric response arrived late or without the originally authenticated authority");
    }
    let WireResponse::HostFabricAttestation(Some(bytes)) = response else {
        anyhow::bail!("remote signed Fabric authority proof was refused or unavailable");
    };
    let signed: SignedHostFabricAttestation =
        postcard::from_bytes(&bytes).context("invalid signed host Fabric attestation encoding")?;
    signed.verify(unix_millis()?)?;
    if signed.world_id != pending.world
        || signed.requester_peer_id != local_peer
        || signed.challenge_nonce != pending.nonce
        || signed.authority_peer_id != pending.authority
        || signed.authority_transport_peer != transport.to_bytes()
    {
        anyhow::bail!("remote Fabric attestation was misbound to the requested world, nonce or peer");
    }
    let epoch = storage.load_epoch_record(pending.world)?;
    let snapshot = storage.latest_snapshot(pending.world)?.context("missing accepted local checkpoint")?;
    if swarm_cli::live_authority::verify_playable_epoch(storage, &epoch).is_err()
        || epoch.authority_peer_id != pending.authority
        || epoch.epoch_number != signed.canonical.epoch
        || epoch.fencing_token != signed.canonical.fencing_token
        || signed.canonical.checkpoint_hash != snapshot.manifest_hash()?
        || signed.canonical.state_root != snapshot.state_root
    {
        anyhow::bail!("remote runtime proof conflicts with locally accepted canonical authority and checkpoint");
    }
    Ok(signed)
}

/// Refuse a status that completed after its authority disconnected, the
/// canonical checkpoint changed, signed transfer fenced the old host or the
/// route's actual monotonic lifetime expired. These checks only REMOVE a
/// VerifiedForwardRoute; they can never mint one.
fn current_verified_route_status_matches(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    node: &SwarmNode,
    registry: &LiveFabricRuntimeRegistry,
    world: WorldId,
    proof: &VerifiedGameRouteStatus,
) -> bool {
    let authenticated = if proof.authority_peer_id() == identity.peer_id() {
        proof.transport_peer() == node.local_transport_peer_id()
            && local_host_generation_eligible(
                paths,
                storage,
                identity,
                registry,
                HostRouteGeneration {
                    world,
                    epoch_number: proof.epoch(),
                    fencing_token: proof.fencing_token(),
                    consent_revision: Some(proof.consent_revision()),
                },
            )
    } else {
        node.application_peer(&proof.transport_peer()) == Some(proof.authority_peer_id())
    };
    if proof.world_id() != world
        || !authenticated
        || proof.epoch() == 0
        || proof.fencing_token() == 0
        || !unix_millis().is_ok_and(|now| now >= proof.verified_at_unix_ms() && now < proof.valid_until_unix_ms())
    {
        return false;
    }
    let (Ok(epoch), Ok(head), Ok(descriptor)) = (
        storage.load_epoch_record(world),
        storage.canonical_snapshot_head(world),
        storage.load_world_descriptor(world),
    ) else {
        return false;
    };
    // A membership revocation during an asynchronous proof invalidates even
    // an otherwise correctly signed old route before Desktop sees it.
    let member = descriptor.member(proof.authority_peer_id());
    if swarm_cli::live_authority::verify_playable_epoch(storage, &epoch).is_err()
        || epoch.authority_peer_id != proof.authority_peer_id()
        || epoch.epoch_number != proof.epoch()
        || epoch.fencing_token != proof.fencing_token()
        || authorize_member(storage, world, identity.peer_id()).is_err()
        || !member.is_some_and(|member| {
            !member.banned && member.authority_eligible && member.public_key == epoch.authority_public_key
        })
        || !head.head.is_some_and(|h| h.manifest_hash == proof.checkpoint_hash())
        || !matches!(launch_guard::load_sleep_record_fail_closed(storage, world), Ok(None))
        || !matches!(active_signed_transfer_fences_authority(storage, &descriptor, &epoch), Ok(false))
    {
        return false;
    }
    storage.list_solo_conflicts(world).is_ok_and(|conflicts| conflicts.is_empty())
}

struct HostRouteGeneration {
    world: WorldId,
    epoch_number: u64,
    fencing_token: u64,
    consent_revision: Option<u64>,
}

/// Denial-only final generation check. A fresh signed proof is still mandatory
/// for every offer, challenge and Minecraft stream, regardless of this result.
fn local_host_generation_eligible(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    registry: &LiveFabricRuntimeRegistry,
    generation: HostRouteGeneration,
) -> bool {
    let HostRouteGeneration { world, epoch_number, fencing_token, consent_revision } = generation;
    let Ok(_profile) = hosting_budget::hosting_profile_guard(paths) else { return false };
    let Ok(epoch) = storage.load_epoch_record(world) else { return false };
    if swarm_cli::live_authority::verify_playable_epoch(storage, &epoch).is_err()
        || epoch.authority_peer_id != identity.peer_id()
        || epoch.authority_public_key != identity.public_key()
        || epoch.epoch_number != epoch_number
        || epoch.fencing_token != fencing_token
        || !registry.currently_registered_generation(world, AuthorityGeneration { epoch: epoch_number, fencing_token })
    {
        return false;
    }
    if !matches!(hosting_budget::load_consent(paths, world), Ok(Some(consent)) if
        consent.enabled && consent.peer_id == identity.peer_id()
            && consent_revision.is_none_or(|revision| revision == consent.revision)
            && hosting_budget::verify_live_cpu_consent(paths, world, &consent).is_ok())
    {
        return false;
    }
    if !matches!(migration::no_local_route_transition_pending(paths, &epoch), Ok(true))
        || !matches!(launch_guard::load_sleep_record_fail_closed(storage, world), Ok(None))
    {
        return false;
    }
    let Ok(descriptor) = storage.load_world_descriptor(world) else { return false };
    matches!(active_signed_transfer_fences_authority(storage, &descriptor, &epoch), Ok(false))
}

struct ActiveGameReceiver {
    runtime: swarm_cli::live_runtime_registry::LiveRuntimeIdentity,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<Result<(), swarm_network::game_transport::GameTransportError>>,
}

/// Exactly one owned JVM may receive the process-wide game substream protocol.
/// On a generation change, transfer, consent withdrawal or lost supervisor,
/// stop the old receiver and all its sessions before admitting a new runtime.
fn maintain_game_stream_receiver(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    node: &SwarmNode,
    registry: &LiveFabricRuntimeRegistry,
    authority: &Arc<SignedLiveAuthoritySource>,
    running: &mut Option<ActiveGameReceiver>,
) {
    let desired = registry.unique_supervised_runtime().filter(|entry| {
        local_host_generation_eligible(
            paths,
            storage,
            identity,
            registry,
            HostRouteGeneration {
                world: entry.world,
                epoch_number: entry.generation.epoch,
                fencing_token: entry.generation.fencing_token,
                consent_revision: None,
            },
        )
    });
    if running.as_ref().is_some_and(|active| Some(active.runtime) == desired && !active.task.is_finished()) {
        return;
    }
    if let Some(old) = running.take() {
        let _ = old.shutdown.send(true);
        old.task.abort();
    }
    let Some(runtime) = desired else { return };
    let evidence: Arc<dyn FreshAuthoritySource> = authority.clone();
    let receiver = match GameStreamReceiver::new(
        runtime.world,
        node.local_transport_peer_id(),
        runtime.managed_port,
        evidence,
        node.game_authenticated_peers(),
        paths.root.join("game-stream-replay"),
    ) {
        Ok(receiver) => Arc::new(receiver.with_activity(node.game_traffic_activity())),
        Err(error) => {
            warn!(world = %runtime.world, %error, "refusing game stream receiver startup");
            return;
        }
    };
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(receiver.serve(node.game_stream_control(), rx));
    *running = Some(ActiveGameReceiver { runtime, shutdown, task });
}

struct CurrentLiveVoteContext<'a> {
    membership: &'a MembershipRecordV1,
    epoch: &'a EpochRecordV1,
    config: &'a swarm_protocol::WorldConfigV1,
    head: &'a DiscoveryCanonicalHeadV1,
    requester: PeerId,
    now_unix_ms: u64,
}

/// The digest MUST agree with Agent 1's canonical_quorum_hash contract. This
/// context hash alone has no authority: each voter signs a new nonce-bound
/// request over the independently accepted signed canonical state.
fn canonical_live_quorum_context_hash(
    world: WorldId,
    membership_hash: Hash32,
    epoch: &EpochRecordV1,
    config_hash: Hash32,
    head: &DiscoveryCanonicalHeadV1,
) -> Result<Hash32> {
    Ok(Hash32::from_domain_bytes(
        GAME_QUORUM_CONTEXT_DOMAIN,
        &postcard::to_allocvec(&(
            world,
            membership_hash,
            epoch.authority_peer_id,
            epoch.epoch_number,
            epoch.fencing_token,
            config_hash,
            head,
        ))?,
    ))
}

fn current_live_vote_matches_challenge(
    context: CurrentLiveVoteContext<'_>,
    challenge: &DiscoveryFreshnessChallengeV1,
) -> Result<bool> {
    let CurrentLiveVoteContext { membership, epoch, config, head, requester, now_unix_ms } = context;
    let world = membership.world_id;
    let membership_hash = membership.record_hash()?;
    let config_hash = config.config_hash()?;
    let expected_hash = canonical_live_quorum_context_hash(world, membership_hash, epoch, config_hash, head)?;
    Ok(challenge.protocol_version == PROTOCOL_VERSION
        && challenge.verifier_peer_id == requester
        && challenge.nonce != [0; 32]
        && challenge.world_id == world
        && challenge.announcement_hash == expected_hash
        && challenge.membership_sequence == membership.sequence
        && challenge.membership_hash == membership_hash
        && challenge.pending_membership_proposal_hash.is_none()
        && challenge.authority_peer_id == epoch.authority_peer_id
        && challenge.authority_epoch == epoch.epoch_number
        && challenge.fencing_token == epoch.fencing_token
        && challenge.config_sequence == config.sequence
        && challenge.config_hash == config_hash
        && challenge.canonical_head == Some(*head)
        && challenge.expires_unix_ms > challenge.issued_unix_ms
        && challenge.expires_unix_ms - challenge.issued_unix_ms <= LIVE_QUORUM_VOTE_LIFETIME_MS
        && challenge.issued_unix_ms <= now_unix_ms.saturating_add(LIVE_QUORUM_MAX_CLOCK_SKEW_MS)
        && challenge.expires_unix_ms > now_unix_ms)
}

/// This signs a *single authenticated, one-use canonical quorum vote*, never
/// a route or hosting permit. Refuse unknown/private nonmembers, joint
/// membership transitions, recovery/solo modes, stale host generations,
/// pending higher recovery promises and any unreadable signed state.
fn sign_local_live_quorum_vote(
    storage: &Storage,
    identity: &PeerIdentity,
    requester: PeerId,
    challenge: &DiscoveryFreshnessChallengeV1,
    now_unix_ms: u64,
) -> Result<Option<DiscoveryFreshnessVoteV1>> {
    let world = challenge.world_id;
    if world == WorldId::default() || requester != challenge.verifier_peer_id {
        return Ok(None);
    }
    let descriptor = storage.load_world_descriptor(world)?;
    let membership = storage.load_membership_record(world)?;
    verify_membership_signature(&membership)?;
    if descriptor.world_id != world || membership.world_id != world {
        return Ok(None);
    }
    // Public-discovery service can handle joint-membership records; this
    // daemon P0 live-provider leg refuses to sign until the transition is
    // committed and there is a single unambiguous current voter set.
    if load_optional_membership_promise(storage, world)?.is_some() {
        return Ok(None);
    }
    for peer in [requester, identity.peer_id()] {
        let active = authorized_descriptor_member(&descriptor, peer).ok();
        let committed = membership.members.iter().find(|member| member.peer_id == peer && !member.banned);
        if !matches!((active, committed), (Some(a), Some(b)) if a.public_key == b.public_key) {
            return Ok(None);
        }
    }
    let local_member = membership.members.iter().find(|member| member.peer_id == identity.peer_id());
    if local_member.is_none_or(|member| member.public_key != identity.public_key()) {
        return Ok(None);
    }
    let epoch = storage.load_epoch_record(world)?;
    epoch.validate_semantics()?;
    verify_signature(epoch.authority_peer_id, epoch.authority_public_key, &epoch.signing_bytes()?, &epoch.signature)?;
    if swarm_cli::live_authority::verify_playable_epoch(storage, &epoch).is_err()
        || epoch.world_id != world
        || membership.authority_peer_id != epoch.authority_peer_id
        || membership.authority_public_key != epoch.authority_public_key
        || membership.epoch != epoch.epoch_number
    {
        return Ok(None);
    }
    if active_signed_transfer_fences_authority(storage, &descriptor, &epoch)? {
        return Ok(None);
    }
    if launch_guard::load_sleep_record_fail_closed(storage, world)?.is_some() {
        return Ok(None);
    }
    if storage.require_recovery_transition_clear(&epoch).is_err() {
        return Ok(None);
    }
    swarm_cli::live_authority::require_conflict_free_live_history(storage, world)?;
    swarm_cli::live_authority::require_live_recovery_reservation(storage, world, &epoch)?;
    let config = storage.load_world_config(world)?;
    verify_world_config_signature(&config)?;
    if config.authority_peer_id != epoch.authority_peer_id || config.authority_public_key != epoch.authority_public_key
    {
        return Ok(None);
    }
    let latest = storage.latest_snapshot(world)?.context("canonical live vote requires an accepted checkpoint")?;
    verify_snapshot_signature(&latest)?;
    if latest.world_id != world || latest.epoch > epoch.epoch_number {
        return Ok(None);
    }
    let canonical_head = storage.canonical_snapshot_head(world)?.head.context("canonical snapshot head missing")?;
    if canonical_head.manifest_hash != latest.manifest_hash()?
        || canonical_head.snapshot_number != latest.snapshot_number
        || canonical_head.epoch != latest.epoch
        || canonical_head.sequence != latest.sequence
    {
        return Ok(None);
    }
    let head = DiscoveryCanonicalHeadV1 {
        snapshot_number: canonical_head.snapshot_number,
        manifest_hash: canonical_head.manifest_hash,
        epoch: canonical_head.epoch,
        sequence: canonical_head.sequence,
    };
    if !current_live_vote_matches_challenge(
        CurrentLiveVoteContext {
            membership: &membership,
            epoch: &epoch,
            config: &config,
            head: &head,
            requester,
            now_unix_ms,
        },
        challenge,
    )? {
        return Ok(None);
    }
    Ok(Some(sign_discovery_freshness_vote(identity, challenge)?))
}

/// A transfer is not a generic message broadcast. In a multi-member world the
/// source must deliver each signed phase to every other voter before handing
/// the next phase to the successor. Otherwise a witness that missed Prepared
/// cannot validate Committed, and the successor could strand its quorum.
/// Disconnected witnesses block progress rather than silently disappearing.
fn transfer_witnesses(descriptor: &WorldDescriptorV1, record: &AuthorityTransferV1) -> Vec<PeerId> {
    descriptor
        .members
        .iter()
        .filter(|member| !member.banned && member.peer_id != record.from_peer_id && member.peer_id != record.to_peer_id)
        .map(|member| member.peer_id)
        .collect()
}

fn transfer_delivered(acks: &[TransferDeliveryAck], peer: PeerId, record: &AuthorityTransferV1) -> bool {
    acks.iter().any(|ack| ack.peer == peer && ack.record == *record)
}

fn pending_transfer_witnesses(
    descriptor: &WorldDescriptorV1,
    record: &AuthorityTransferV1,
    acks: &[TransferDeliveryAck],
) -> Vec<PeerId> {
    transfer_witnesses(descriptor, record).into_iter().filter(|peer| !transfer_delivered(acks, *peer, record)).collect()
}

fn transfer_recipients(
    local: PeerId,
    descriptor: &WorldDescriptorV1,
    record: &AuthorityTransferV1,
    acks: &[TransferDeliveryAck],
) -> Vec<PeerId> {
    let witnesses = pending_transfer_witnesses(descriptor, record, acks);
    let candidate = match (record.phase, local) {
        (TransferPhase::Prepared | TransferPhase::Committed, peer) if peer == record.from_peer_id => {
            if !witnesses.is_empty() {
                return witnesses;
            }
            Some(record.to_peer_id)
        }
        (TransferPhase::Accepted, peer) if peer == record.to_peer_id => Some(record.from_peer_id),
        (TransferPhase::Accepted, peer) if peer == record.from_peer_id => return witnesses,
        _ => None,
    };
    candidate.filter(|peer| !transfer_delivered(acks, *peer, record)).into_iter().collect()
}

/// Re-read durable, independently signed state before any automatic phase
/// transition or retransmission. This is a conservative eligibility test;
/// migration's existing consent guard, snapshot verification and fencing
/// checks are still mandatory inside each actual phase operation.
fn validate_persisted_transfer(
    storage: &Storage,
    descriptor: &WorldDescriptorV1,
    record: &AuthorityTransferV1,
) -> Result<bool> {
    ensure_no_membership_prepare(storage, record.world_id)?;
    verify_transfer_signature(record)?;
    let source = authorized_descriptor_member(descriptor, record.from_peer_id)?;
    let target = authorized_descriptor_member(descriptor, record.to_peer_id)?;
    if !target.authority_eligible || source.peer_id == target.peer_id {
        return Ok(false);
    }
    let signer = authorized_descriptor_member(descriptor, record.signer_peer_id)?;
    let expected_signer = match record.phase {
        TransferPhase::Prepared | TransferPhase::Committed => record.from_peer_id,
        TransferPhase::Accepted => record.to_peer_id,
    };
    if record.signer_peer_id != expected_signer || record.signer_public_key != signer.public_key {
        return Ok(false);
    }
    let epoch = storage.load_epoch_record(record.world_id)?;
    verify_signature(epoch.authority_peer_id, epoch.authority_public_key, &epoch.signing_bytes()?, &epoch.signature)?;
    if epoch.authority_peer_id != record.from_peer_id || epoch.authority_public_key != source.public_key {
        return Ok(false);
    }
    let expected = AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token }
        .checked_next()
        .context("transfer generation exhausted")?;
    if record.next_epoch != expected.epoch || record.next_fencing_token != expected.fencing_token {
        return Ok(false);
    }
    let Some(latest) = storage.latest_snapshot(record.world_id)? else { return Ok(false) };
    verify_snapshot_signature(&latest)?;
    Ok(latest.manifest_hash()? == record.base_snapshot_hash)
}

/// A freshly activated successor must announce its signed epoch to already
/// connected witnesses. Otherwise their old epoch rejects the successor's
/// lease, and the new host can never reach a quorum until everyone reconnects.
/// This match is a *precondition* only: remote voters still validate the
/// committed transfer, exact old epoch, new fencing token, base checkpoint and
/// authority signature themselves before accepting WireRequest::Epoch.
fn activated_epoch_matches_transfer(record: &AuthorityTransferV1, epoch: &EpochRecordV1, local: PeerId) -> bool {
    record.phase == TransferPhase::Committed
        && record.to_peer_id == local
        && epoch.world_id == record.world_id
        && epoch.mode == EpochMode::Quorum
        && epoch.authority_peer_id == local
        && epoch.epoch_number == record.next_epoch
        && epoch.fencing_token == record.next_fencing_token
        && epoch.previous_epoch_hash.is_some()
}

/// Prepared/Accepted/Committed records with the old epoch still accepted
/// must never authorize a new permit, election or recovery ballot. Only a
/// signed successor epoch (or independently signed later epoch) releases
/// that handoff fence. A future epoch cannot excuse an incomplete transfer.
fn transfer_fences_epoch(record: &AuthorityTransferV1, epoch: &EpochRecordV1) -> Result<bool> {
    if record.world_id != epoch.world_id || record.from_peer_id == record.to_peer_id {
        return Err(anyhow!("transfer does not match the current world or changes no authority"));
    }
    if activated_epoch_matches_transfer(record, epoch, record.to_peer_id) {
        return Ok(false);
    }
    if record.phase == TransferPhase::Committed
        && epoch.epoch_number > record.next_epoch
        && epoch.fencing_token > record.next_fencing_token
    {
        return Ok(false);
    }
    let next = AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token }
        .checked_next()
        .context("authority generation exhausted during transfer fence")?;
    if epoch.authority_peer_id != record.from_peer_id
        || record.next_epoch != next.epoch
        || record.next_fencing_token != next.fencing_token
    {
        return Err(anyhow!("transfer state conflicts with the accepted authority generation"));
    }
    Ok(true)
}

fn active_signed_transfer_fences_authority(
    storage: &Storage,
    descriptor: &WorldDescriptorV1,
    epoch: &EpochRecordV1,
) -> Result<bool> {
    let record = match storage.load_transfer_record(epoch.world_id) {
        Ok(record) => record,
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    verify_transfer_signature(&record)?;
    verify_signature(epoch.authority_peer_id, epoch.authority_public_key, &epoch.signing_bytes()?, &epoch.signature)?;
    if authorized_descriptor_member(descriptor, epoch.authority_peer_id)?.public_key != epoch.authority_public_key {
        return Err(anyhow!("signed epoch authority does not match current membership"));
    }
    let fenced = transfer_fences_epoch(&record, epoch)?;
    if fenced && !validate_persisted_transfer(storage, descriptor, &record)? {
        return Err(anyhow!("in-flight transfer is invalid or no longer matches the canonical snapshot"));
    }
    Ok(fenced)
}

/// The lease tick isn't the only path capable of changing authority: a peer
/// can send a valid-looking signed lease, recovery ballot/certificate, sleep,
/// or competing epoch while a prepared handoff is in progress. Guard those
/// inbound entry points against the SAME durable signed transfer fence.
///
/// The one exception is the exact signed successor epoch that completes an
/// already committed transfer. Its signature, membership, checkpoint and
/// parent-generation checks still run in the regular Epoch handler.
fn transfer_allows_inbound_epoch(
    transfer: &AuthorityTransferV1,
    accepted: &EpochRecordV1,
    incoming: &EpochRecordV1,
) -> Result<bool> {
    Ok(transfer.phase == TransferPhase::Committed
        && transfer.world_id == incoming.world_id
        && transfer.from_peer_id == accepted.authority_peer_id
        && transfer.to_peer_id == incoming.authority_peer_id
        && incoming.mode == EpochMode::Quorum
        && transfer.next_epoch == incoming.epoch_number
        && transfer.next_fencing_token == incoming.fencing_token
        && incoming.previous_epoch_hash == Some(epoch_record_hash(accepted)?))
}

fn ensure_no_competing_authority_during_transfer(
    storage: &Storage,
    world: WorldId,
    incoming_epoch: Option<&EpochRecordV1>,
) -> Result<()> {
    let transfer = match storage.load_transfer_record(world) {
        Ok(record) => record,
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let descriptor = storage.load_world_descriptor(world)?;
    let accepted = storage.load_epoch_record(world)?;
    if !active_signed_transfer_fences_authority(storage, &descriptor, &accepted)? {
        return Ok(());
    }
    if let Some(incoming) = incoming_epoch {
        if transfer_allows_inbound_epoch(&transfer, &accepted, incoming)? {
            return Ok(());
        }
    }
    Err(anyhow!("pending signed authority transfer blocks conflicting lease, recovery, sleep or epoch request"))
}

struct ActivatedTransferContext<'a> {
    paths: &'a DataPaths,
    storage: &'a Storage,
    identity: &'a PeerIdentity,
    descriptor: &'a WorldDescriptorV1,
    record: &'a AuthorityTransferV1,
    epoch: &'a EpochRecordV1,
}

fn announce_activated_transfer_epoch(
    context: ActivatedTransferContext<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    leases: &LeaseRuntime,
) -> Result<()> {
    let ActivatedTransferContext { paths, storage, identity, descriptor, record, epoch } = context;
    let world = record.world_id;
    if !activated_epoch_matches_transfer(record, epoch, identity.peer_id())
        || epoch.authority_public_key != identity.public_key()
    {
        return Err(anyhow!("activated transfer is not the locally signed successor"));
    }
    ensure_no_membership_prepare(storage, world)?;
    verify_transfer_signature(record)?;
    verify_signature(epoch.authority_peer_id, epoch.authority_public_key, &epoch.signing_bytes()?, &epoch.signature)?;
    let local_member = authorized_descriptor_member(descriptor, identity.peer_id())?;
    if !local_member.authority_eligible || local_member.public_key != epoch.authority_public_key {
        return Err(anyhow!("new authority is not eligible in current membership"));
    }
    let latest = storage.latest_snapshot(world)?.context("successor lacks the signed canonical checkpoint")?;
    verify_snapshot_signature(&latest)?;
    if latest.manifest_hash()? != record.base_snapshot_hash {
        let promoted = storage
            .list_snapshots(world)?
            .into_iter()
            .find(|snapshot| snapshot.epoch == epoch.epoch_number)
            .context("successor lacks its promoted transfer checkpoint")?;
        verify_snapshot_signature(&promoted)?;
        if promoted.previous_snapshot_hash != Some(record.base_snapshot_hash)
            || promoted.authority_peer_id != epoch.authority_peer_id
            || promoted.authority_public_key != epoch.authority_public_key
            || promoted.state_root != epoch.base_state_hash
        {
            return Err(anyhow!("successor snapshot does not descend from the signed transfer checkpoint"));
        }
    } else if epoch.base_state_hash != latest.state_root {
        return Err(anyhow!("successor epoch base differs from the signed transfer checkpoint"));
    }
    // A signed epoch does not override local voluntary consent. Its recipients
    // will independently require fresh majority-backed leases before hosting.
    hosting_budget::require_contribution(paths, world)?;
    let generation = AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token };
    for (transport, member) in &leases.authenticated_peers {
        if *member == identity.peer_id() || authorized_descriptor_member(descriptor, *member).is_err() {
            continue;
        }
        if leases.epoch_acks.get(&(world, *member)) == Some(&generation)
            || epoch_request_pending(outbound, world, *member, generation)
        {
            continue;
        }
        match node.send_request(transport, WireRequest::Epoch(epoch.clone())) {
            Ok(id) => {
                outbound.insert(request_key(&id), OutboundContext::Epoch { world, peer: *member, generation });
            }
            Err(error) => warn!(%world, peer = %member, %error, "successor epoch publication deferred"),
        }
    }
    Ok(())
}

fn transfer_request_pending(
    outbound: &HashMap<String, OutboundContext>,
    peer: PeerId,
    record: &AuthorityTransferV1,
) -> bool {
    outbound.values().any(
        |context| matches!(context, OutboundContext::Transfer { peer: p, record: r } if *p == peer && *r == *record),
    )
}

/// A valid signature identifies who approved a phase, not who is permitted to
/// deliver it. In particular, a witness must not replay a signed Prepared or
/// Committed phase to the target before the source's witness-ack gate.
fn authorize_transfer_delivery(record: &AuthorityTransferV1, sender: PeerId) -> Result<()> {
    let allowed = match record.phase {
        TransferPhase::Prepared | TransferPhase::Committed => sender == record.from_peer_id,
        // The target sends Accepted to the source; only the source may relay
        // that already signed phase to other witnesses.
        TransferPhase::Accepted => sender == record.to_peer_id || sender == record.from_peer_id,
    };
    if !allowed {
        return Err(anyhow!("transfer phase was relayed by an unauthorized authenticated member"));
    }
    Ok(())
}

/// The final Fabric save barrier produces a *new* canonical checkpoint. It is
/// not enough to send a Prepared token to an already-connected peer: the
/// peer's transfer validator requires the exact verified snapshot. Drive the
/// existing authenticated blob replication protocol first and only progress
/// after each active member reports successful replica finalization.
///
/// A replica acknowledgement is an authenticated transport report, not a
/// canonical authority vote. Transfer phases still require the separately
/// signed source/target transcripts, exact generation and fencing checks.
fn replicate_transfer_checkpoint(
    storage: &Storage,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    descriptor: &WorldDescriptorV1,
    record: &AuthorityTransferV1,
) -> Result<bool> {
    replicate_exact_checkpoint(
        storage,
        node,
        outbound,
        runtime,
        descriptor,
        (record.from_peer_id, record.base_snapshot_hash),
    )
}

fn replicate_exact_checkpoint(
    storage: &Storage,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    descriptor: &WorldDescriptorV1,
    boundary: (PeerId, Hash32),
) -> Result<bool> {
    let (source, expected_hash) = boundary;
    let world = descriptor.world_id;
    let checkpoint = storage.latest_snapshot(world)?.context("prepared transfer lacks a canonical checkpoint")?;
    verify_snapshot_signature(&checkpoint)?;
    if checkpoint.manifest_hash()? != expected_hash {
        return Err(anyhow!("signed boundary no longer references the exact final checkpoint"));
    }
    // For an original-generation world, a late replica might be several
    // checkpoints behind when a transfer or sleep is requested. Keep asking
    // for progress even though the old authority is no longer renewing a
    // lease. The status handler offers direct extensions; only the actual
    // exact final ReplicaAck below can release the signed boundary.
    let needs_history = checkpoint.snapshot_number > 1
        && checkpoint.epoch == crate::world_genesis::GENESIS_EPOCH
        && genesis_bootstrap_base(storage, world)?.is_some();
    if needs_history {
        request_world_statuses(storage, node, outbound, runtime, descriptor, source)?;
    }
    let mut all_replicated = true;
    let now = Instant::now();
    for member in descriptor.members.iter().filter(|member| !member.banned && member.peer_id != source) {
        let peer = member.peer_id;
        if authorize_committed_member(storage, world, peer).is_err() {
            all_replicated = false;
            continue;
        }
        if checkpoint_acknowledged(runtime, world, expected_hash, peer) {
            continue;
        }
        all_replicated = false;
        let Some((transport, _)) = runtime.authenticated_peers.iter().find(|(_, app)| **app == peer) else {
            continue; // Offline members are never silently counted as verified replicas.
        };
        if needs_history
            && !runtime.peer_status.get(&(world, peer)).is_some_and(|observed| {
                now.saturating_duration_since(observed.observed_at) < STATUS_FRESHNESS
                    && observed.status.epoch == checkpoint.epoch
                    && observed.status.sequence == checkpoint.sequence
                    && observed.status.latest_snapshot == Some(expected_hash)
                    && observed.status.state_hash == Some(checkpoint.state_root)
                    && observed.status.compatibility_fingerprint == descriptor.compatibility_fingerprint
            })
        {
            continue;
        }
        if runtime.replications.contains_key(&(*transport, world))
            || manifest_request_pending(outbound, world, transport)
            || runtime
                .transfer_manifest_requests
                .get(&(world, peer))
                .is_some_and(|(hash, when)| *hash == expected_hash && now < *when)
        {
            continue;
        }
        match node.send_request(transport, WireRequest::SnapshotManifest(checkpoint.clone())) {
            Ok(id) => {
                outbound.insert(
                    request_key(&id),
                    OutboundContext::Manifest {
                        world,
                        transport: *transport,
                        snapshot_number: checkpoint.snapshot_number,
                        historical_membership: None,
                    },
                );
                runtime
                    .transfer_manifest_requests
                    .insert((world, peer), (expected_hash, now + TRANSFER_MANIFEST_RETRY));
            }
            Err(error) => warn!(%world, %peer, %error, "final transfer checkpoint replication deferred"),
        }
    }
    Ok(all_replicated)
}

fn checkpoint_acknowledged(runtime: &LeaseRuntime, world: WorldId, hash: Hash32, peer: PeerId) -> bool {
    runtime.transfer_replica_acks.get(&(world, peer)) == Some(&hash)
}

/// Sleeping revokes authority immediately, but the network service must
/// continue to distribute the final verified save and its signed boundary.
/// A recipient may acknowledge Sleep only after accepting that exact save.
fn replicate_sleep_boundary(
    storage: &Storage,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    descriptor: &WorldDescriptorV1,
    record: &SleepRecordV1,
) -> Result<()> {
    let world = record.world_id;
    let epoch = storage.load_epoch_record(world)?;
    let latest = storage.latest_snapshot(world)?.context("sleep checkpoint missing")?;
    validate_sleep_recovery_base(record, &epoch, &latest)?;
    verify_snapshot_signature(&latest)?;
    ensure_no_membership_prepare(storage, world)?;
    ensure_no_competing_authority_during_transfer(storage, world, None)?;
    replicate_exact_checkpoint(
        storage,
        node,
        outbound,
        runtime,
        descriptor,
        (record.authority_peer_id, record.latest_snapshot_hash),
    )?;
    for (transport, peer) in &runtime.authenticated_peers {
        if *peer == record.authority_peer_id
            || authorized_descriptor_member(descriptor, *peer).is_err()
            || runtime.transfer_replica_acks.get(&(world, *peer)) != Some(&record.latest_snapshot_hash)
            || runtime.sleep_acks.get(&(world, *peer)) == Some(record)
            || outbound.values().any(
                |request| matches!(request, OutboundContext::Sleep { peer: p, record: r } if p == peer && r == record),
            )
        {
            continue;
        }
        let id = node.send_request(transport, WireRequest::Sleep(record.clone()))?;
        outbound.insert(request_key(&id), OutboundContext::Sleep { peer: *peer, record: record.clone() });
    }
    Ok(())
}

fn launch_automated_transfer_step(
    paths: &DataPaths,
    record: &AuthorityTransferV1,
    step: AutomatedTransferStep,
    completed: &mpsc::Sender<CompletedTransferStep>,
) -> Result<()> {
    let paths = paths.clone();
    let world = record.world_id;
    let token = hex::encode(postcard::to_allocvec(record)?);
    let completed = completed.clone();
    // Never read/verify a large checkpoint or acquire a consent file lock in
    // SwarmNode's mutable event loop. All three operations re-check the exact
    // signed phase and require current membership and/or local hosting consent.
    tokio::task::spawn_blocking(move || {
        let result = (|| -> Result<()> {
            let storage = Storage::open(paths.root.clone())?;
            match step {
                AutomatedTransferStep::Accept => {
                    migration::accept_manual_transfer(&paths, &storage, world, &token)?;
                }
                AutomatedTransferStep::Commit => {
                    migration::commit_manual_transfer(&paths, &storage, world, &token)?;
                }
                AutomatedTransferStep::Activate => {
                    migration::activate_manual_transfer(&paths, &storage, world, &token)?;
                }
            }
            Ok(())
        })();
        let _ = completed.blocking_send(CompletedTransferStep { world, step, result });
    });
    Ok(())
}

struct TransferDriveContext<'a> {
    paths: &'a DataPaths,
    storage: &'a Storage,
    identity: &'a PeerIdentity,
    completed: &'a mpsc::Sender<CompletedTransferStep>,
    in_flight: &'a mut HashSet<WorldId>,
}

fn drive_staged_transfers(
    context: TransferDriveContext<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    leases: &mut LeaseRuntime,
) -> Result<()> {
    let TransferDriveContext { paths, storage, identity, completed, in_flight } = context;
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        let record = match storage.load_transfer_record(world) {
            Ok(record) => record,
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => {
                warn!(%world, %error, "cannot read signed transfer for automatic handoff");
                continue;
            }
        };
        let descriptor = match storage.load_world_descriptor(world) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                warn!(%world, %error, "cannot load membership for automatic handoff");
                continue;
            }
        };
        if record.phase == TransferPhase::Committed && record.to_peer_id == identity.peer_id() {
            match storage.load_epoch_record(world) {
                Ok(epoch) if activated_epoch_matches_transfer(&record, &epoch, identity.peer_id()) => {
                    if let Err(error) = announce_activated_transfer_epoch(
                        ActivatedTransferContext {
                            paths,
                            storage,
                            identity,
                            descriptor: &descriptor,
                            record: &record,
                            epoch: &epoch,
                        },
                        node,
                        outbound,
                        leases,
                    ) {
                        warn!(%world, %error, "activated successor epoch cannot be announced");
                    }
                    continue;
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(%world, %error, "cannot establish current epoch for transfer");
                    continue;
                }
            }
        }
        match validate_persisted_transfer(storage, &descriptor, &record) {
            Ok(true) => {}
            Ok(false) => continue, // Superseded, fenced, or unrelated generation.
            Err(error) => {
                warn!(%world, %error, "signed transfer fails canonical preflight");
                continue;
            }
        }

        let local = identity.peer_id();
        if record.phase == TransferPhase::Prepared
            && local == record.from_peer_id
            && !replicate_transfer_checkpoint(storage, node, outbound, leases, &descriptor, &record)?
        {
            continue;
        }
        let witnesses_waiting = pending_transfer_witnesses(&descriptor, &record, &leases.transfer_acks);
        for peer in transfer_recipients(local, &descriptor, &record, &leases.transfer_acks) {
            if transfer_request_pending(outbound, peer, &record) {
                continue;
            }
            let Some((transport, _)) = leases.authenticated_peers.iter().find(|(_, member)| **member == peer) else {
                // All configured witnesses must confirm the phase; losing a
                // connection cannot be treated as approval to skip a voter.
                continue;
            };
            match node.send_request(transport, WireRequest::AuthorityTransfer(record.clone())) {
                Ok(id) => {
                    outbound.insert(request_key(&id), OutboundContext::Transfer { peer, record: record.clone() });
                }
                Err(error) => warn!(%world, %peer, %error, "signed transfer delivery deferred"),
            }
        }

        if in_flight.contains(&world) || in_flight.len() >= MAX_IN_FLIGHT_TRANSFER_STEPS {
            continue;
        }
        let step = match (record.phase, local) {
            (TransferPhase::Prepared, peer) if peer == record.to_peer_id => Some(AutomatedTransferStep::Accept),
            (TransferPhase::Accepted, peer) if peer == record.from_peer_id && witnesses_waiting.is_empty() => {
                Some(AutomatedTransferStep::Commit)
            }
            (TransferPhase::Committed, peer) if peer == record.to_peer_id => Some(AutomatedTransferStep::Activate),
            _ => None,
        };
        if let Some(step) = step {
            // The intent to transfer was already explicitly created by the
            // source via the safe Fabric checkpoint barrier. The target still
            // requires its own explicit per-world contribution consent.
            in_flight.insert(world);
            if let Err(error) = launch_automated_transfer_step(paths, &record, step, completed) {
                in_flight.remove(&world);
                warn!(%world, step = ?step, %error, "cannot schedule automatic transfer");
            }
        }
    }
    Ok(())
}

fn maintain_authority_leases(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    now: Instant,
) -> Result<()> {
    let recovery_initial_delay = Duration::from_millis(AUTHORITY_LEASE_DURATION_MS) + RECOVERY_SETTLE_DELAY;
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        if storage.stale_publication_pending(world)? {
            clear_permit(paths, world)?;
            support_metrics::observe(Metric::LeasePermit, Outcome::Fenced, None, None);
            clear_replay_runtime(runtime, outbound, world);
            continue;
        }
        if storage.crash_retirement_pending(world)? {
            clear_permit(paths, world)?;
            support_metrics::observe(Metric::LeasePermit, Outcome::Fenced, None, None);
            // Retain authenticated status hints and isolated downloads so a
            // later certified successor can extend the frozen replay. No
            // old-generation lease, vote, heartbeat or replication survives.
            runtime.lease_acks.retain(|(w, _), _| *w != world);
            runtime.recovery_ballots.remove(&world);
            runtime.recovery_votes.retain(|(w, _), _| *w != world);
            runtime.membership_votes.retain(|(w, _), _| *w != world);
            runtime.epoch_acks.retain(|(w, _), _| *w != world);
            runtime.permit_heartbeats.remove(&world);
            runtime.inbound_leases.remove(&world);
            runtime.replications.retain(|(_, w), _| *w != world);
            continue;
        }
        if storage.first_contact_publication_started(world)? {
            clear_permit(paths, world)?;
            support_metrics::observe(Metric::LeasePermit, Outcome::Fenced, None, None);
            continue;
        }
        if let Err(error) = recover_committed_membership(storage, identity, world) {
            clear_permit(paths, world)?;
            clear_runtime_world(runtime, world);
            warn!(%world, %error, "committed membership recovery blocked");
            continue;
        }
        if let Err(error) = publish_host_readiness_snapshot(paths, storage, identity, runtime, world, now) {
            warn!(%world, %error, "host-readiness snapshot could not be published");
        }
        let sleep_record = match launch_guard::load_sleep_record_fail_closed(storage, world) {
            Ok(record) => record,
            Err(error) => {
                warn!(%world, %error, "corrupt or unreadable sleep boundary blocks authority recovery");
                clear_permit(paths, world)?;
                clear_runtime_world(runtime, world);
                continue;
            }
        };
        let membership_promise = match load_optional_membership_promise(storage, world) {
            Ok(promise) => promise,
            Err(error) => {
                warn!(%world, %error, "corrupt or unreadable membership prepare blocks authority");
                clear_permit(paths, world)?;
                runtime.permit_heartbeats.remove(&world);
                continue;
            }
        };
        if let Some(promise) = membership_promise.as_ref() {
            clear_permit(paths, world)?;
            runtime.permit_heartbeats.remove(&world);
            if let Err(error) = maintain_membership_transition(storage, identity, node, outbound, runtime, promise) {
                warn!(%world, %error, "membership transition blocked; retaining durable prepare");
            }
            continue;
        }

        let wake_requested = sleep_record.is_some() && world_wake_requested(paths, world);
        if sleep_record.is_some() && !wake_requested {
            clear_permit(paths, world)?;
            clear_sleeping_world(runtime, world);
            if let Ok(descriptor) = storage.load_world_descriptor(world) {
                if let Some(record) =
                    sleep_record.as_ref().filter(|record| record.authority_peer_id == identity.peer_id())
                {
                    if let Err(error) = replicate_sleep_boundary(storage, node, outbound, runtime, &descriptor, record)
                    {
                        warn!(%world, %error, "signed sleep replication deferred");
                    }
                }
                request_world_statuses(storage, node, outbound, runtime, &descriptor, identity.peer_id())?;
                request_host_capabilities(node, outbound, runtime, &descriptor, identity.peer_id())?;
            }
            continue;
        }
        let Ok(descriptor) = storage.load_world_descriptor(world) else {
            clear_permit(paths, world)?;
            continue;
        };
        let Some(local_member) = descriptor.member(identity.peer_id()) else {
            clear_permit(paths, world)?;
            continue;
        };
        if local_member.banned || local_member.public_key != identity.public_key() {
            clear_permit(paths, world)?;
            continue;
        }

        let Ok(epoch) = storage.load_epoch_record(world) else {
            clear_permit(paths, world)?;
            continue;
        };
        // An explicit staged transfer fences the old lease owner and every
        // prospective crash-recovery candidate until the exact signed
        // successor epoch is accepted. Corrupt transfer state is a denial.
        match active_signed_transfer_fences_authority(storage, &descriptor, &epoch) {
            Ok(false) => {}
            Ok(true) => {
                clear_permit(paths, world)?;
                support_metrics::observe(Metric::LeasePermit, Outcome::Fenced, None, None);
                runtime.permit_heartbeats.remove(&world);
                runtime.lease_acks.retain(|(w, _), _| *w != world);
                runtime.inbound_leases.remove(&world);
                runtime.recovery_ballots.remove(&world);
                runtime.recovery_votes.retain(|(w, _), _| *w != world);
                continue;
            }
            Err(error) => {
                warn!(%world, %error, "unreadable, conflicting or unsigned transfer blocks all local authority operations");
                clear_permit(paths, world)?;
                clear_runtime_world(runtime, world);
                continue;
            }
        }
        let generation = AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token };
        let member_count = descriptor.members.iter().filter(|member| !member.banned).count();
        runtime.recovery_not_before.entry(world).or_insert(now + recovery_initial_delay);

        if !wake_requested
            && epoch.authority_peer_id == identity.peer_id()
            && epoch.authority_public_key == identity.public_key()
        {
            if let Err(error) = ensure_recovery_allows_lease(storage, &epoch) {
                clear_permit(paths, world)?;
                support_metrics::observe(Metric::LeasePermit, Outcome::Fenced, None, None);
                runtime.permit_heartbeats.remove(&world);
                runtime.lease_acks.retain(|(w, _), _| *w != world);
                warn!(%world, %error, "durable recovery state fences local authority lease");
                continue;
            }
            // A replica-only daemon never renews a local hosting permit or
            // promotes authority artifacts, even for a stale self-owned epoch.
            // Retain shared profile ownership across all writes in this tick.
            let Ok(_profile) = hosting_budget::hosting_profile_guard(paths) else {
                clear_permit(paths, world)?;
                runtime.permit_heartbeats.remove(&world);
                continue;
            };
            if epoch.mode == EpochMode::Recovery || (epoch.mode == EpochMode::Quorum && epoch.epoch_number > 0) {
                if let Err(error) = migration::ensure_authority_artifacts(storage, identity, &epoch) {
                    // The supervisor may be finishing the exact same
                    // promotion. Do not crash the daemon or grant a lease
                    // until the durable artifacts agree with this epoch.
                    clear_permit(paths, world)?;
                    warn!(%world, %error, "authority artifacts are not yet synchronized; withholding permit");
                    continue;
                }
            }
            request_world_statuses(storage, node, outbound, runtime, &descriptor, identity.peer_id())?;
            request_host_capabilities(node, outbound, runtime, &descriptor, identity.peer_id())?;
            let context =
                LocalAuthorityContext { paths, storage, identity, descriptor: &descriptor, epoch: &epoch, generation };
            maintain_local_authority(&context, node, outbound, runtime)?;
            continue;
        }

        clear_permit(paths, world)?;
        runtime.permit_heartbeats.remove(&world);
        if !local_member.authority_eligible || member_count <= 1 {
            continue;
        }

        request_world_statuses(storage, node, outbound, runtime, &descriptor, identity.peer_id())?;
        request_host_capabilities(node, outbound, runtime, &descriptor, identity.peer_id())?;
        if !wake_requested && runtime.authenticated_peers.values().any(|peer| *peer == epoch.authority_peer_id) {
            continue;
        }
        if !wake_requested && !recovery_window_open(runtime, world, generation, now) {
            continue;
        }

        let Some(latest) = storage.latest_snapshot(world)? else {
            continue;
        };
        storage.verify_snapshot(&latest)?;
        verify_snapshot_signature(&latest)?;
        let latest_hash = latest.manifest_hash()?;
        if let Some(record) = &sleep_record {
            validate_sleep_recovery_base(record, &epoch, &latest)?;
        }
        let mut visible_peers = vec![identity.peer_id()];
        let mut candidates = Vec::new();
        let local_capability = host_readiness::local_host_capability(paths, storage, world, false)?;
        if local_capability
            .as_ref()
            .is_some_and(|capability| host_capability_ready(capability, world, descriptor.compatibility_fingerprint))
        {
            candidates.push(AuthorityCandidate {
                peer_id: identity.peer_id(),
                accepted_epoch: epoch.epoch_number,
                canonical_sequence: latest.sequence,
                snapshot_complete: true,
                compatible: true,
                authority_eligible: true,
                banned: false,
            });
        }

        for member in descriptor.members.iter().filter(|member| member.peer_id != identity.peer_id() && !member.banned)
        {
            if !runtime.authenticated_peers.values().any(|peer| *peer == member.peer_id) {
                continue;
            }
            let Some(observed) = runtime.peer_status.get(&(world, member.peer_id)) else {
                continue;
            };
            if now.saturating_duration_since(observed.observed_at) > STATUS_FRESHNESS {
                continue;
            }
            let status = &observed.status;
            if status.world_id != world
                || status.epoch != epoch.epoch_number
                || status.sequence != latest.sequence
                || status.latest_snapshot != Some(latest_hash)
                || status.state_hash != Some(latest.state_root)
                || status.compatibility_fingerprint != descriptor.compatibility_fingerprint
            {
                continue;
            }
            visible_peers.push(member.peer_id);
            if member.authority_eligible
                && status.authority_eligible
                && observed_host_candidate_ready(
                    runtime,
                    world,
                    member.peer_id,
                    descriptor.compatibility_fingerprint,
                    now,
                )
            {
                candidates.push(AuthorityCandidate {
                    peer_id: member.peer_id,
                    accepted_epoch: status.epoch,
                    canonical_sequence: status.sequence,
                    snapshot_complete: true,
                    compatible: true,
                    authority_eligible: true,
                    banned: false,
                });
            }
        }

        if !has_quorum(member_count, visible_peers.len()) || candidates.is_empty() {
            continue;
        }
        let Some(selection) = select_recovery_attempt(storage, identity, &epoch, &candidates)? else {
            continue;
        };

        let recovery_generation =
            generation.checked_next().context("authority generation exhausted during crash recovery")?;
        drive_recovery_ballot(
            RecoveryAttempt {
                paths,
                storage,
                identity,
                descriptor: &descriptor,
                previous: &epoch,
                latest: &latest,
                visible_peers: &visible_peers,
                recovery_generation,
                wake: wake_requested,
                selection,
            },
            node,
            outbound,
            runtime,
        )?;
    }
    Ok(())
}

struct RecoverySelection {
    required_certificate: Option<RecoveryCertificateV1>,
}

fn select_recovery_attempt(
    storage: &Storage,
    identity: &PeerIdentity,
    previous: &EpochRecordV1,
    candidates: &[AuthorityCandidate],
) -> Result<Option<RecoverySelection>> {
    let preferred = elect_authority(candidates)?;
    if preferred == identity.peer_id() {
        return Ok(Some(RecoverySelection { required_certificate: None }));
    }
    if !candidates.iter().any(|candidate| {
        candidate.peer_id == identity.peer_id() && elect_authority(std::slice::from_ref(candidate)).is_ok()
    }) {
        tracing::debug!(world = %previous.world_id, %preferred, "recovery ranking observes ready remote candidate while local candidate is unavailable");
        return Ok(None);
    }

    // Ranking chooses a new proposal, not a replacement for an already
    // certified value. A ready local candidate can resume only its exact
    // staged majority proof with its own retained signed vote. The caller
    // still requires visible quorum, expiry/sleep and eligible local state.
    let Some(promise) = load_optional_recovery_promise(storage, previous.world_id)? else {
        return Ok(None);
    };
    if promise.ballot.candidate_peer_id != identity.peer_id()
        || promise.ballot.candidate_public_key != identity.public_key()
        || promise.vote.voter_peer_id != identity.peer_id()
        || promise.vote.voter_public_key != identity.public_key()
    {
        return Ok(None);
    }
    let Some(proof) = storage.load_pending_recovery_certificate(previous)? else {
        return Ok(None);
    };
    if !pending_recovery_matches_promise(Some(&proof), Some(&promise)) {
        return Ok(None);
    }
    let membership = storage.load_membership_record(previous.world_id)?;
    verify_membership_signature(&membership)?;
    verify_recovery_ballot_signature(&proof.ballot)?;
    validate_recovery_voters(&proof, &membership)?;
    // The driver must reread this exact proof; it must not start a fresh
    // election if the certificate disappeared or changed after selection.
    // Canonical-base and consent/durability checks still run before promotion.
    Ok(Some(RecoverySelection { required_certificate: Some(proof) }))
}

struct RecoveryAttempt<'a> {
    paths: &'a DataPaths,
    storage: &'a Storage,
    identity: &'a PeerIdentity,
    descriptor: &'a WorldDescriptorV1,
    previous: &'a EpochRecordV1,
    latest: &'a SnapshotManifestV1,
    visible_peers: &'a [PeerId],
    recovery_generation: AuthorityGeneration,
    wake: bool,
    selection: RecoverySelection,
}

/// Only a genuinely missing canonical promise is the absence of a durable vote.
/// Decoding, metadata, and permission errors must fence recovery instead.
fn load_optional_recovery_promise(storage: &Storage, world: WorldId) -> Result<Option<DurableRecoveryPromiseV1>> {
    match storage.load_recovery_promise(world) {
        Ok(promise) => {
            verify_recovery_ballot_signature(&promise.ballot)?;
            verify_recovery_vote_signature(&promise.vote)?;
            Ok(Some(promise))
        }
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A corrupt accepted epoch is never a bootstrap epoch. Recovery and ordinary
/// epoch handlers must check this before writing ancillary control records.
fn load_optional_epoch_record(storage: &Storage, world: WorldId) -> Result<Option<EpochRecordV1>> {
    match storage.load_epoch_record(world) {
        Ok(epoch) => Ok(Some(epoch)),
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn ensure_active_recovery_promise(storage: &Storage, ballot: &RecoveryBallotV1) -> Result<()> {
    let durable = load_optional_recovery_promise(storage, ballot.world_id)?
        .context("cached recovery ballot has no readable canonical durable promise")?;
    if durable.ballot.ballot_hash()? != ballot.ballot_hash()? {
        return Err(anyhow!("cached recovery ballot differs from its durable promise"));
    }
    Ok(())
}

/// A durable recovery vote is a promise not to renew the predecessor's
/// authority. The lease path must enforce the same fence as live route votes,
/// including after daemon restart. Unreadable or invalid promises deny renewal.
fn ensure_recovery_allows_lease(storage: &Storage, epoch: &EpochRecordV1) -> Result<()> {
    storage.require_recovery_transition_clear(epoch).context("durable recovery evidence fences authority lease")?;
    swarm_cli::live_authority::require_live_recovery_reservation(storage, epoch.world_id, epoch)?;
    Ok(())
}

fn same_recovery_value(a: &RecoveryBallotV1, b: &RecoveryBallotV1) -> bool {
    a.protocol_version == b.protocol_version
        && swarm_consensus::same_canonical_base(a, b)
        && a.candidate_peer_id == b.candidate_peer_id
        && a.candidate_public_key == b.candidate_public_key
}

/// An observed refusal is not evidence that the signed local value/round
/// has changed. Only an exact staged certificate can be resumed, and the
/// candidate must still retain its matching durable self vote.
fn pending_recovery_matches_promise(
    pending: Option<&RecoveryCertificateV1>,
    durable: Option<&DurableRecoveryPromiseV1>,
) -> bool {
    pending.is_none_or(|proof| {
        durable.is_some_and(|promise| promise.ballot == proof.ballot && proof.votes.contains(&promise.vote))
    })
}

/// A refusal or failed request must not invalidate another peer's signed
/// vote, nor a vote belonging to a different ballot. In particular a
/// minority's reported higher round is not authority to create a new ballot.
fn discard_recovery_vote_for_request(runtime: &mut LeaseRuntime, world: WorldId, peer: PeerId, ballot_hash: Hash32) {
    if runtime.recovery_votes.get(&(world, peer)).is_some_and(|vote| vote.ballot_hash == ballot_hash) {
        runtime.recovery_votes.remove(&(world, peer));
    }
}

fn drive_recovery_ballot(
    attempt: RecoveryAttempt<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let RecoveryAttempt {
        paths,
        storage,
        identity,
        descriptor,
        previous,
        latest,
        visible_peers,
        recovery_generation,
        wake,
        selection,
    } = attempt;
    let world = descriptor.world_id;
    let consent = match hosting_budget::require_contribution(paths, world) {
        Ok(consent) => consent,
        Err(error) => {
            tracing::debug!(%world, %error, "local consent or memory no longer allows recovery");
            return Ok(());
        }
    };
    let base_snapshot_hash = latest.manifest_hash()?;
    let membership = storage.load_membership_record(world)?;
    verify_membership_signature(&membership)?;
    let membership_hash = membership.record_hash()?;
    if membership.members != descriptor.members {
        return Ok(());
    }
    let template = RecoveryBallotV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        base_epoch: previous.epoch_number,
        base_fencing_token: previous.fencing_token,
        target_epoch: recovery_generation.epoch,
        target_fencing_token: recovery_generation.fencing_token,
        round: 1,
        candidate_peer_id: identity.peer_id(),
        candidate_public_key: identity.public_key(),
        base_snapshot_hash,
        base_state_hash: latest.state_root,
        membership_hash,
        signature: Vec::new(),
    };
    let durable = load_optional_recovery_promise(storage, world)?;
    let pending = storage.load_pending_recovery_certificate(previous)?;
    if selection.required_certificate.as_ref().is_some_and(|required| pending.as_ref() != Some(required)) {
        return Ok(());
    }
    if let Some(promise) = durable.as_ref() {
        if !same_recovery_value(&promise.ballot, &template)
            || promise.vote.voter_peer_id != identity.peer_id()
            || promise.vote.voter_public_key != identity.public_key()
        {
            return Ok(());
        }
    }
    if !pending_recovery_matches_promise(pending.as_ref(), durable.as_ref()) {
        return Ok(());
    }
    let active_is_usable = runtime.recovery_ballots.get(&world).is_some_and(|ballot| {
        same_recovery_value(ballot, &template) && durable.as_ref().is_some_and(|promise| promise.ballot == *ballot)
    });
    if runtime.recovery_ballots.contains_key(&world) && durable.is_none() {
        bail!("cached recovery ballot lost its durable promise");
    }

    if !active_is_usable {
        if let Some(promise) = durable.as_ref() {
            // A restart does not constitute a new election round. Confirm the
            // exact durable self-vote under the canonical base lock, including
            // retry after a visible rename whose directory sync failed.
            storage.confirm_recovery_promise_at(previous, promise)?;
            runtime.recovery_votes.retain(|(vote_world, _), _| *vote_world != world);
            runtime.recovery_votes.insert((world, identity.peer_id()), promise.vote.clone());
            runtime.recovery_ballots.insert(world, promise.ballot.clone());
        } else {
            // With no durable self vote the only initial round is one.
            // A candidate persists its own signed vote before transmitting
            // a ballot. A remote rejection is not proof that local history
            // is intact or that another round is needed.
            let mut ballot = template.clone();
            sign_recovery_ballot(identity, &mut ballot)?;
            let mut local_vote = RecoveryVoteV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: world,
                ballot_hash: ballot.ballot_hash()?,
                base_epoch: ballot.base_epoch,
                target_epoch: ballot.target_epoch,
                round: ballot.round,
                candidate_peer_id: ballot.candidate_peer_id,
                voter_peer_id: identity.peer_id(),
                voter_public_key: identity.public_key(),
                signature: Vec::new(),
            };
            sign_recovery_vote(identity, &mut local_vote)?;
            match storage.promise_recovery_ballot_at(previous, &ballot, &local_vote)? {
                RecoveryPromiseResult::Accepted => {}
                RecoveryPromiseResult::Idempotent => {
                    local_vote = storage.load_recovery_promise(world)?.vote;
                }
                RecoveryPromiseResult::Rejected { .. } => return Ok(()),
            }
            runtime.recovery_votes.retain(|(vote_world, _), _| *vote_world != world);
            runtime.recovery_votes.insert((world, identity.peer_id()), local_vote);
            runtime.recovery_ballots.insert(world, ballot);
        }
    }

    let ballot = runtime.recovery_ballots.get(&world).context("active recovery ballot disappeared")?.clone();
    let members =
        membership.members.iter().filter(|member| !member.banned).map(|member| member.peer_id).collect::<Vec<_>>();
    let certificate = if let Some(proof) = pending.filter(|proof| proof.ballot == ballot) {
        // Reuse the exact proof only for the still-current durable promise.
        // Reverify every signature and the signed canonical voter set below.
        let local_vote = storage.load_recovery_promise(world)?.vote;
        if !proof.votes.contains(&local_vote) {
            bail!("persisted recovery certificate lacks its local durable vote");
        }
        proof
    } else {
        let ballot_hash = ballot.ballot_hash()?;
        for (transport_peer, application_peer) in &runtime.authenticated_peers {
            if *application_peer == identity.peer_id() || !visible_peers.contains(application_peer) {
                continue;
            }
            if recovery_ballot_request_pending(outbound, world, *application_peer, ballot_hash) {
                continue;
            }
            let request_id =
                node.send_request(transport_peer, WireRequest::RecoveryBallot(Box::new(ballot.clone())))?;
            outbound.insert(
                request_key(&request_id),
                OutboundContext::RecoveryBallot { world, peer: *application_peer, ballot_hash },
            );
        }

        let votes = runtime
            .recovery_votes
            .iter()
            .filter(|((vote_world, _), vote)| *vote_world == world && vote.matches_ballot(&ballot).unwrap_or(false))
            .map(|(_, vote)| vote.clone())
            .collect::<Vec<_>>();
        if !has_quorum(members.len(), votes.len()) {
            return Ok(());
        }
        RecoveryCertificateV1 { ballot: ballot.clone(), votes }
    };
    verify_recovery_ballot_signature(&certificate.ballot)?;
    validate_recovery_voters(&certificate, &membership)?;

    // An in-memory ballot is not a substitute for its canonical durable promise.
    // Recheck after collecting quorum votes, immediately before any promotion write.
    // Persist the quorum proof before the epoch. A crash between these writes can
    // safely retry promotion; the proof itself never grants an older round power.
    hosting_budget::with_consent_guarded_operation(paths, world, &consent, || {
        ensure_active_recovery_promise(storage, &ballot)?;
        Ok(storage.stage_recovery_certificate_at(previous, &certificate, identity, true)?)
    })?;
    #[cfg(debug_assertions)]
    if let Ok(delay_ms) = std::env::var("SWARMCRAFT_TEST_PAUSE_AFTER_RECOVERY_CERTIFICATE_MS") {
        if let Ok(delay_ms) = delay_ms.parse::<u64>() {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
    }
    let next = hosting_budget::with_consent_guarded_operation(paths, world, &consent, || {
        ensure_active_recovery_promise(storage, &ballot)?;
        if storage.load_epoch_record(world)? != *previous
            || storage.load_membership_record(world)? != membership
            || storage.latest_snapshot(world)?.as_ref() != Some(latest)
        {
            bail!("canonical recovery base changed before promotion");
        }
        promote_recovery_epoch(storage, identity, previous, latest, &certificate, wake)
    })?;
    if selection.required_certificate.is_some() {
        info!(%world, peer = %identity.peer_id(), round = ballot.round, epoch = next.epoch_number, "resumed exact certified recovery despite changed candidate ranking");
    }
    if wake {
        finish_recovery_retry_sleep_cleanup(storage, &next, &certificate)?;
        clear_world_wake_request(paths, world)?;
    }
    storage.clear_adopted_recovery_promise_at(&next, &certificate, identity)?;
    runtime.lease_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.epoch_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.inbound_leases.remove(&world);
    runtime.canonical_payload_sent.retain(|(replica_world, _), _| *replica_world != world);
    runtime.recovery_ballots.remove(&world);
    runtime.recovery_votes.retain(|(vote_world, _), _| *vote_world != world);

    for (transport_peer, application_peer) in &runtime.authenticated_peers {
        if *application_peer == identity.peer_id() || !visible_peers.contains(application_peer) {
            continue;
        }
        let request_id = node.send_request(
            transport_peer,
            WireRequest::RecoveryEpoch { record: next.clone(), certificate: Box::new(certificate.clone()) },
        )?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::Epoch { world, peer: *application_peer, generation: recovery_generation },
        );
    }
    if wake {
        info!(world = %world, epoch = next.epoch_number, round = ballot.round, peer = %identity.peer_id(), "sleeping world woke with a durable quorum ballot");
    } else {
        info!(world = %world, epoch = next.epoch_number, round = ballot.round, peer = %identity.peer_id(), "authority recovered with durable quorum ballot");
    }
    Ok(())
}

fn maintain_local_authority(
    context: &LocalAuthorityContext<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let world = context.descriptor.world_id;
    if context.epoch.mode == EpochMode::Recovery && !maintain_recovery_epoch_quorum(context, node, outbound, runtime)? {
        clear_permit(context.paths, world)?;
        support_metrics::observe(Metric::LeasePermit, Outcome::QuorumMissing, None, None);
        return Ok(());
    }

    let membership = context.storage.load_membership_record(world)?;
    verify_membership_signature(&membership)?;
    if membership.members != context.descriptor.members {
        clear_permit(context.paths, world)?;
        runtime.lease_acks.retain(|(w, _), _| *w != world);
        return Ok(());
    }
    let membership_hash = membership.record_hash()?;
    let lease = signed_lease(context.identity, world, context.generation)?;
    for (transport_peer, application_peer) in &runtime.authenticated_peers {
        let Some(member) = context.descriptor.member(*application_peer) else {
            continue;
        };
        if member.banned || *application_peer == context.identity.peer_id() {
            continue;
        }
        if lease_request_pending(outbound, world, *application_peer, context.generation, membership_hash) {
            continue;
        }
        let sent_at = Instant::now();
        let request_id = node.send_request(transport_peer, WireRequest::LeaseGrant(lease.clone()))?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::Lease {
                world,
                peer: *application_peer,
                generation: context.generation,
                membership_hash,
                sent_at,
            },
        );
    }

    let member_count = context.descriptor.members.iter().filter(|member| !member.banned).count();
    let confirmed = confirmed_lease_voters(context, runtime, membership_hash, Instant::now());
    if has_quorum(member_count, confirmed) {
        if context.epoch.mode == EpochMode::Solo {
            refresh_solo_branch(context.storage, context.identity, context.epoch)?;
            promote_solo_to_quorum(context, node, outbound, runtime)?;
            clear_permit(context.paths, world)?;
            return Ok(());
        }
        let result = context.storage.with_current_lease_publication(
            context.epoch,
            &membership,
            context.descriptor,
            || -> Result<bool> {
                // The world lock may have been contended. Recount at the
                // publication boundary rather than using the earlier clock.
                if !has_quorum(member_count, confirmed_lease_voters(context, runtime, membership_hash, Instant::now()))
                {
                    clear_permit(context.paths, world)?;
                    return Ok(false);
                }
                let heartbeat = runtime.permit_heartbeats.entry(world).or_default();
                *heartbeat = heartbeat.checked_add(1).context("authority heartbeat exhausted")?;
                let heartbeat = *heartbeat;
                let refreshed = refresh_permit_if(context.paths, world, context.generation, heartbeat, || {
                    has_quorum(member_count, confirmed_lease_voters(context, runtime, membership_hash, Instant::now()))
                })?;
                if !refreshed {
                    clear_permit(context.paths, world)?;
                }
                Ok(refreshed)
            },
        );
        match result {
            Ok(refreshed) => support_metrics::observe(
                Metric::LeasePermit,
                if refreshed { Outcome::PermitRefreshed } else { Outcome::QuorumMissing },
                None,
                None,
            ),
            Err(error) => {
                clear_permit(context.paths, world)?;
                runtime.lease_acks.retain(|(w, _), _| *w != world);
                runtime.permit_heartbeats.remove(&world);
                support_metrics::observe(Metric::LeasePermit, Outcome::Fenced, None, None);
                warn!(%world, %error, "durable lease publication fence refused refresh");
                return Ok(());
            }
        }
    } else {
        let result = clear_permit(context.paths, world);
        support_metrics::observe(
            Metric::LeasePermit,
            if result.is_ok() { Outcome::QuorumMissing } else { Outcome::Failed },
            None,
            None,
        );
        result?;
        request_world_statuses(
            context.storage,
            node,
            outbound,
            runtime,
            context.descriptor,
            context.identity.peer_id(),
        )?;
    }
    // A later recovery reservation may have appeared after this tick's
    // observation. A stale tick must not remove it.
    if let Err(error) = context.storage.clear_recovery_reservation_at(context.epoch) {
        clear_permit(context.paths, world)?;
        runtime.lease_acks.retain(|(w, _), _| *w != world);
        warn!(%world, %error, "recovery reservation retirement refused");
        return Ok(());
    }
    let _ = context.storage.clear_recovery_promise_after_epoch_advance(world, context.epoch.epoch_number)?;
    Ok(())
}

/// Only exact local roster/generation acknowledgements within their original
/// request windows count. Reevaluate immediately before visible publication.
fn confirmed_lease_voters(
    context: &LocalAuthorityContext<'_>,
    runtime: &LeaseRuntime,
    membership_hash: Hash32,
    now: Instant,
) -> usize {
    1 + context
        .descriptor
        .members
        .iter()
        .filter(|member| member.peer_id != context.identity.peer_id() && !member.banned)
        .filter(|member| runtime.authenticated_peers.values().any(|peer| *peer == member.peer_id))
        .filter(|member| {
            runtime
                .lease_acks
                .get(&(context.descriptor.world_id, member.peer_id))
                .is_some_and(|ack| ack.fresh_for(context.generation, membership_hash, now))
        })
        .count()
}

fn solo_mode_allowed(storage: &Storage, world: WorldId) -> Result<bool> {
    let Ok(config) = storage.load_world_config(world) else {
        return Ok(false);
    };
    verify_world_config_signature(&config)?;
    Ok(config.authority_policy.allow_solo_advancement)
}

fn refresh_solo_branch(storage: &Storage, identity: &PeerIdentity, epoch: &EpochRecordV1) -> Result<()> {
    if epoch.mode != EpochMode::Solo {
        return Ok(());
    }
    let latest = storage.latest_snapshot(epoch.world_id)?.context("solo epoch has no snapshot")?;
    verify_snapshot_signature(&latest)?;
    let mut branch =
        storage.load_solo_branch(epoch.world_id).context("solo epoch is missing durable branch ancestry")?;
    verify_solo_branch_signature(&branch)?;
    if branch.authority_peer_id != identity.peer_id() || branch.world_id != epoch.world_id {
        return Err(anyhow!("solo branch authority does not match the local accepted authority"));
    }
    let latest_hash = latest.manifest_hash()?;
    if branch.head_snapshot_hash == latest_hash && branch.state_hash == latest.state_root {
        return Ok(());
    }
    branch.head_snapshot_hash = latest_hash;
    branch.head_epoch = epoch.epoch_number;
    branch.head_sequence = latest.sequence;
    branch.state_hash = latest.state_root;
    sign_solo_branch(identity, &mut branch)?;
    storage.save_solo_branch(&branch)?;
    Ok(())
}

fn promote_solo_to_quorum(
    context: &LocalAuthorityContext<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<EpochRecordV1> {
    let latest = context
        .storage
        .latest_snapshot(context.descriptor.world_id)?
        .context("cannot restore quorum without a solo head snapshot")?;
    let next_generation =
        context.generation.checked_next().context("authority generation exhausted while restoring quorum")?;
    let mut next = EpochRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: context.descriptor.world_id,
        epoch_number: next_generation.epoch,
        previous_epoch_hash: Some(epoch_record_hash(context.epoch)?),
        base_state_hash: latest.state_root,
        authority_peer_id: context.identity.peer_id(),
        authority_public_key: context.identity.public_key(),
        mode: EpochMode::Quorum,
        fencing_token: next_generation.fencing_token,
        reason: "quorum restored after explicit solo history replication".into(),
        signature: Vec::new(),
    };
    next.signature = context.identity.sign(&next.signing_bytes()?);
    context.storage.publish_non_recovery_epoch_at(Some(context.epoch), &next)?;
    let generation = AuthorityGeneration { epoch: next.epoch_number, fencing_token: next.fencing_token };
    for (transport_peer, application_peer) in &runtime.authenticated_peers {
        let Some(member) = context.descriptor.member(*application_peer) else { continue };
        if member.banned || *application_peer == context.identity.peer_id() {
            continue;
        }
        let request_id = node.send_request(transport_peer, WireRequest::Epoch(next.clone()))?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::Epoch { world: next.world_id, peer: *application_peer, generation },
        );
    }
    info!(world = %next.world_id, epoch = next.epoch_number, "quorum restored after solo mode");
    Ok(next)
}

fn maintain_recovery_epoch_quorum(
    context: &LocalAuthorityContext<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<bool> {
    let world = context.descriptor.world_id;
    let certificate = context
        .storage
        .load_recovery_certificate(world)
        .context("accepted recovery epoch is missing its durable quorum certificate")?;
    if certificate.ballot.target_epoch != context.generation.epoch
        || certificate.ballot.target_fencing_token != context.generation.fencing_token
        || certificate.ballot.candidate_peer_id != context.identity.peer_id()
    {
        return Err(anyhow!("durable recovery certificate does not match the accepted recovery generation"));
    }
    for (transport_peer, application_peer) in &runtime.authenticated_peers {
        let Some(member) = context.descriptor.member(*application_peer) else {
            continue;
        };
        if member.banned || *application_peer == context.identity.peer_id() {
            continue;
        }
        if runtime.epoch_acks.get(&(world, *application_peer)) == Some(&context.generation)
            || epoch_request_pending(outbound, world, *application_peer, context.generation)
        {
            continue;
        }
        let request_id = node.send_request(
            transport_peer,
            WireRequest::RecoveryEpoch { record: context.epoch.clone(), certificate: Box::new(certificate.clone()) },
        )?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::Epoch { world, peer: *application_peer, generation: context.generation },
        );
    }

    let member_count = context.descriptor.members.iter().filter(|member| !member.banned).count();
    let confirmed = 1 + context
        .descriptor
        .members
        .iter()
        .filter(|member| member.peer_id != context.identity.peer_id() && !member.banned)
        .filter(|member| runtime.authenticated_peers.values().any(|peer| *peer == member.peer_id))
        .filter(|member| runtime.epoch_acks.get(&(world, member.peer_id)) == Some(&context.generation))
        .count();
    Ok(has_quorum(member_count, confirmed))
}

fn signed_lease(
    identity: &PeerIdentity,
    world: WorldId,
    generation: AuthorityGeneration,
) -> Result<AuthorityLeaseGrantV1> {
    let mut lease = AuthorityLeaseGrantV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        epoch: generation.epoch,
        fencing_token: generation.fencing_token,
        lease_duration_ms: AUTHORITY_LEASE_DURATION_MS,
        authority_peer_id: identity.peer_id(),
        authority_public_key: identity.public_key(),
        nonce: random_nonce(),
        signature: Vec::new(),
    };
    identity.sign_lease(&mut lease)?;
    Ok(lease)
}

// This is independent of authority renewal and hosting consent. Only a
// committed source may offer data, and status remains an untrusted routing hint.
fn request_background_replica_statuses(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    if runtime.authenticated_peers.is_empty() {
        return Ok(());
    }
    let mut worlds = storage.list_worlds()?.into_iter().map(|metadata| metadata.world_id).collect::<Vec<_>>();
    worlds.sort_by_key(|world| world.to_string());
    if worlds.is_empty() {
        runtime.background_status_cursor = 0;
        return Ok(());
    }
    let start = runtime.background_status_cursor % worlds.len();
    let count = worlds.len().min(BACKGROUND_STATUS_WORLD_BATCH);
    runtime.background_status_cursor = (start + count) % worlds.len();
    for index in 0..count {
        let world = worlds[(start + index) % worlds.len()];
        let local = identity.peer_id();
        if !ordinary_replica_upload_allowed(storage, world, local)
            || parallel_replication::scope(storage, world, local).is_err()
        {
            continue;
        }
        let Ok(descriptor) = storage.load_world_descriptor(world) else { continue };
        if let Err(error) = request_world_statuses(storage, node, outbound, runtime, &descriptor, local) {
            warn!(%world, %error, "background replica status request deferred");
        }
    }
    Ok(())
}

fn request_world_statuses(
    storage: &Storage,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &LeaseRuntime,
    descriptor: &WorldDescriptorV1,
    local_peer: PeerId,
) -> Result<()> {
    storage.load_world(descriptor.world_id)?;
    for (transport_peer, application_peer) in &runtime.authenticated_peers {
        if *application_peer == local_peer
            || !descriptor.member(*application_peer).is_some_and(|member| !member.banned)
            || node.application_peer(transport_peer) != Some(*application_peer)
        {
            continue;
        }
        if status_request_pending(outbound, descriptor.world_id, *application_peer) {
            continue;
        }
        let request_id =
            node.send_request(transport_peer, WireRequest::WorldStatus { world_id: descriptor.world_id })?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::Status { world: descriptor.world_id, peer: *application_peer },
        );
    }
    Ok(())
}

fn request_host_capabilities(
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &LeaseRuntime,
    descriptor: &WorldDescriptorV1,
    local_peer: PeerId,
) -> Result<()> {
    for (transport_peer, application_peer) in &runtime.authenticated_peers {
        if *application_peer == local_peer {
            continue;
        }
        let Some(member) = descriptor.member(*application_peer) else {
            continue;
        };
        if member.banned || capability_request_pending(outbound, descriptor.world_id, *application_peer) {
            continue;
        }
        let request_id =
            node.send_request(transport_peer, WireRequest::HostCapability { world_id: descriptor.world_id })?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::HostCapability { world: descriptor.world_id, peer: *application_peer },
        );
    }
    Ok(())
}

fn host_capability_ready(capability: &HostCapabilityV1, world: WorldId, compatibility_fingerprint: Hash32) -> bool {
    capability.world_id == world
        && capability.compatibility_fingerprint == compatibility_fingerprint
        && capability.runtime == HostRuntimeReadinessV1::Ready
        && capability.server_mods == ServerModsReadinessV1::Ready
        && capability.conflict_free
}

fn observed_host_candidate_ready(
    runtime: &LeaseRuntime,
    world: WorldId,
    peer: PeerId,
    compatibility_fingerprint: Hash32,
    now: Instant,
) -> bool {
    runtime.authenticated_peers.values().any(|authenticated| *authenticated == peer)
        && runtime
            .peer_capability
            .get(&(world, peer))
            .filter(|observed| now.saturating_duration_since(observed.observed_at) <= STATUS_FRESHNESS)
            .is_some_and(|observed| host_capability_ready(&observed.capability, world, compatibility_fingerprint))
}

fn validate_sleep_recovery_base(
    record: &SleepRecordV1,
    epoch: &EpochRecordV1,
    latest: &SnapshotManifestV1,
) -> Result<()> {
    verify_sleep_record_signature(record)?;
    if record.world_id != epoch.world_id
        || record.epoch != epoch.epoch_number
        || record.fencing_token != epoch.fencing_token
        || record.authority_peer_id != epoch.authority_peer_id
        || record.authority_public_key != epoch.authority_public_key
        || record.latest_snapshot_hash != latest.manifest_hash()?
    {
        return Err(anyhow!("sleep boundary does not match the accepted generation and exact canonical snapshot"));
    }
    Ok(())
}

fn peer_readiness_observations(
    descriptor: &WorldDescriptorV1,
    local_peer: PeerId,
    runtime: &LeaseRuntime,
    now: Instant,
) -> Vec<PeerReadinessObservation> {
    descriptor
        .members
        .iter()
        .filter(|member| member.peer_id != local_peer && !member.banned)
        .map(|member| {
            let peer = member.peer_id;
            let reachable = runtime.authenticated_peers.values().any(|value| *value == peer);
            let status = runtime
                .peer_status
                .get(&(descriptor.world_id, peer))
                .filter(|observed| now.saturating_duration_since(observed.observed_at) <= STATUS_FRESHNESS)
                .map(|observed| observed.status.clone());
            let capability = runtime
                .peer_capability
                .get(&(descriptor.world_id, peer))
                .filter(|observed| now.saturating_duration_since(observed.observed_at) <= STATUS_FRESHNESS)
                .map(|observed| observed.capability.clone());
            PeerReadinessObservation { peer_id: peer, reachable, status, capability }
        })
        .collect()
}

fn local_recovery_quorum_without_authority(
    storage: &Storage,
    world: WorldId,
    local_peer: PeerId,
    runtime: &LeaseRuntime,
    now: Instant,
) -> Result<bool> {
    let Ok(descriptor) = storage.load_world_descriptor(world) else {
        return Ok(false);
    };
    let Ok(epoch) = storage.load_epoch_record(world) else {
        return Ok(false);
    };
    let Some(latest) = storage.latest_snapshot(world)? else {
        return Ok(false);
    };
    let observations = peer_readiness_observations(&descriptor, local_peer, runtime, now);
    host_readiness::surviving_recovery_quorum(&descriptor, &epoch, &latest, local_peer, &observations)
}

fn publish_host_readiness_snapshot(
    paths: &DataPaths,
    storage: &Storage,
    identity: &PeerIdentity,
    runtime: &LeaseRuntime,
    world: WorldId,
    now: Instant,
) -> Result<()> {
    let observations = storage
        .load_world_descriptor(world)
        .map(|descriptor| peer_readiness_observations(&descriptor, identity.peer_id(), runtime, now))
        .unwrap_or_default();
    let mut report = host_readiness::evaluate_from_storage(storage, identity.peer_id(), world, &observations)?;
    if report.state == host_readiness::HostReadinessState::Sleeping {
        if let Ok(Some(record)) = launch_guard::load_sleep_record_fail_closed(storage, world) {
            if record.authority_peer_id == identity.peer_id() {
                let descriptor = storage.load_world_descriptor(world)?;
                let pending = descriptor
                    .members
                    .iter()
                    .filter(|member| !member.banned && member.peer_id != identity.peer_id())
                    .filter(|member| runtime.sleep_acks.get(&(world, member.peer_id)) != Some(&record))
                    .count();
                if pending != 0 {
                    report.safe_to_shutdown = false;
                    report.detail = format!("Saved and sleeping locally; waiting for {pending} active peer(s) to acknowledge the exact saved checkpoint and signed sleep boundary. Keep networking online.");
                }
            }
        }
    }
    if let (Some(checkpoint), Some((peer, ack, observed_at))) =
        (&mut report.checkpoint, runtime.last_checkpoint_ack.get(&world))
    {
        checkpoint.last_replica_ack = Some(host_readiness::ReplicaAcknowledgment {
            peer_id: peer.to_string(),
            snapshot_number: ack.snapshot_number,
            manifest_hash: ack.manifest_hash.to_string(),
            age_ms: now.saturating_duration_since(*observed_at).as_millis().try_into().unwrap_or(u64::MAX),
        });
    }
    if let Some(checkpoint) = &mut report.checkpoint {
        if let (Ok(descriptor), Ok(membership), Ok(epoch)) = (
            storage.load_world_descriptor(world),
            storage.load_membership_record(world),
            storage.load_epoch_record(world),
        ) {
            if descriptor.members == membership.members && verify_membership_signature(&membership).is_ok() {
                let mut matching = Vec::new();
                let mut receipts = Vec::new();
                for member in
                    membership.members.iter().filter(|member| !member.banned && member.peer_id != identity.peer_id())
                {
                    let name = member.peer_id.to_string();
                    if !report.peers.iter().any(|peer| peer.peer_id == name && peer.reachable && peer.current_state) {
                        continue;
                    }
                    matching.push(name.clone());
                    // Never count a status hint alone as a verified receipt.
                    // These are observations, not a new recovery gate.
                    if runtime
                        .transfer_replica_acks
                        .get(&(world, member.peer_id))
                        .is_some_and(|hash| hash.to_string() == checkpoint.manifest_hash)
                    {
                        receipts.push(name);
                    }
                }
                matching.sort_unstable();
                matching.dedup();
                receipts.sort_unstable();
                receipts.dedup();
                checkpoint.replica_coverage = Some(host_readiness::ReplicaCoverage {
                    membership_hash: membership.record_hash()?.to_string(),
                    epoch_hash: epoch.record_hash()?.to_string(),
                    preferred_total_copies: descriptor.preferred_replication_factor,
                    connected_matching_status_peers: matching,
                    connected_exact_receipt_peers: receipts,
                });
            }
        }
    }
    host_readiness::publish_report(paths, world, &report)
}

fn recovery_window_open(runtime: &LeaseRuntime, world: WorldId, generation: AuthorityGeneration, now: Instant) -> bool {
    if let Some(lease) = runtime.inbound_leases.get(&world) {
        if lease.generation > generation {
            return false;
        }
        if lease.generation == generation {
            return now >= lease.expires_at + RECOVERY_SETTLE_DELAY;
        }
    }
    runtime.recovery_not_before.get(&world).is_some_and(|deadline| now >= *deadline)
}

fn promote_recovery_epoch(
    storage: &Storage,
    identity: &PeerIdentity,
    previous: &EpochRecordV1,
    latest: &SnapshotManifestV1,
    certificate: &RecoveryCertificateV1,
    wake: bool,
) -> Result<EpochRecordV1> {
    let next_generation = AuthorityGeneration { epoch: previous.epoch_number, fencing_token: previous.fencing_token }
        .checked_next()
        .context("authority generation exhausted during recovery promotion")?;
    let mut next = EpochRecordV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: previous.world_id,
        epoch_number: next_generation.epoch,
        previous_epoch_hash: Some(epoch_record_hash(previous)?),
        base_state_hash: latest.state_root,
        authority_peer_id: identity.peer_id(),
        authority_public_key: identity.public_key(),
        mode: EpochMode::Recovery,
        fencing_token: next_generation.fencing_token,
        reason: if wake {
            "quorum wake from exact durable sleep boundary".into()
        } else {
            "automatic crash recovery after durable quorum ballot".into()
        },
        signature: Vec::new(),
    };
    next.signature = identity.sign(&next.signing_bytes()?);
    storage.publish_recovery_epoch_at(previous, &next, certificate, identity, true)?;
    Ok(next)
}

fn clear_sleeping_world(runtime: &mut LeaseRuntime, world: WorldId) {
    runtime.lease_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.recovery_ballots.remove(&world);
    runtime.recovery_votes.retain(|(vote_world, _), _| *vote_world != world);
    runtime.membership_votes.retain(|(vote_world, _), _| *vote_world != world);
    runtime.epoch_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.permit_heartbeats.remove(&world);
    runtime.inbound_leases.remove(&world);
    runtime.recovery_not_before.remove(&world);
    runtime.canonical_payload_sent.retain(|(replica_world, _), _| *replica_world != world);
}

fn clear_runtime_world(runtime: &mut LeaseRuntime, world: WorldId) {
    runtime.lease_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.recovery_ballots.remove(&world);
    runtime.recovery_votes.retain(|(ack_world, _), _| *ack_world != world);
    runtime.membership_votes.retain(|(ack_world, _), _| *ack_world != world);
    runtime.epoch_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.peer_status.retain(|(status_world, _), _| *status_world != world);
    runtime.peer_capability.retain(|(status_world, _), _| *status_world != world);
    runtime.permit_heartbeats.remove(&world);
    runtime.inbound_leases.remove(&world);
    runtime.recovery_not_before.remove(&world);
    runtime.canonical_payload_sent.retain(|(replica_world, _), _| *replica_world != world);
}

/// A publication is not a handoff acknowledgement or a fresh lease. Drop
/// observations and in-flight generation-specific requests for this world,
/// retaining unrelated worlds and independently validated quorum RPCs.
fn clear_replay_runtime(runtime: &mut LeaseRuntime, outbound: &mut HashMap<String, OutboundContext>, world: WorldId) {
    clear_runtime_world(runtime, world);
    runtime.replications.retain(|(_, replica_world), _| *replica_world != world);
    runtime.transfer_acks.retain(|ack| ack.record.world_id != world);
    runtime.transfer_replica_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.sleep_acks.retain(|(ack_world, _), _| *ack_world != world);
    runtime.last_checkpoint_ack.remove(&world);
    runtime.transfer_manifest_requests.retain(|(replica_world, _), _| *replica_world != world);
    runtime.historical_inbound.remove(&world);
    runtime.pulls.cancel(outbound, world);
    runtime.stale_replay_requests.retain(|(replay_world, _), _| *replay_world != world);
    runtime.replay_offers_sent.retain(|(replay_world, _), _| *replay_world != world);
    outbound.retain(|_, context| {
        let request_world = match context {
            OutboundContext::Manifest { world, .. }
            | OutboundContext::BlobChunk { world, .. }
            | OutboundContext::Lease { world, .. }
            | OutboundContext::RecoveryBallot { world, .. }
            | OutboundContext::Join { world, .. }
            | OutboundContext::MembershipProposal { world, .. }
            | OutboundContext::MembershipCommit { world, .. }
            | OutboundContext::Epoch { world, .. }
            | OutboundContext::Status { world, .. }
            | OutboundContext::HostCapability { world, .. }
            | OutboundContext::HistoricalReplayProof { world, .. }
            | OutboundContext::HistoricalReplayNext { world } => *world,
            OutboundContext::StaleReplayProof { anchor, .. } => anchor.epoch.world_id,
            OutboundContext::PullChunk(request) => request.target.world_id,
            OutboundContext::Transfer { record, .. } => record.world_id,
            OutboundContext::Sleep { record, .. } => record.world_id,
            // Quorum responses are independently bound to their exact
            // challenge and canonical generation by LiveQuorumDriver.
            OutboundContext::LiveQuorum { .. } => return true,
        };
        request_world != world
    });
}

/// Pending requests tied to a retired peer session cannot delay a new
/// lease, vote, join or status request, or accept a delayed old response.
fn discard_peer_outbound_contexts(
    outbound: &mut HashMap<String, OutboundContext>,
    transport: TransportPeerId,
    peer: PeerId,
) {
    outbound.retain(|_, context| match context {
        OutboundContext::Manifest { transport: request_transport, .. } => *request_transport != transport,
        OutboundContext::Lease { peer: request_peer, .. }
        | OutboundContext::RecoveryBallot { peer: request_peer, .. }
        | OutboundContext::Join { peer: request_peer, .. }
        | OutboundContext::MembershipProposal { peer: request_peer, .. }
        | OutboundContext::MembershipCommit { peer: request_peer, .. }
        | OutboundContext::Epoch { peer: request_peer, .. }
        | OutboundContext::Status { peer: request_peer, .. }
        | OutboundContext::HostCapability { peer: request_peer, .. }
        | OutboundContext::Transfer { peer: request_peer, .. }
        | OutboundContext::Sleep { peer: request_peer, .. }
        | OutboundContext::LiveQuorum { peer: request_peer, .. }
        | OutboundContext::HistoricalReplayProof { peer: request_peer, .. }
        | OutboundContext::StaleReplayProof { peer: request_peer, .. } => *request_peer != peer,
        // Pulls are cancelled by PullRuntime::disconnect. These two legacy
        // contexts have no peer key and cannot be removed by guessing.
        OutboundContext::PullChunk(_)
        | OutboundContext::BlobChunk { .. }
        | OutboundContext::HistoricalReplayNext { .. } => true,
    });
}

fn lease_request_pending(
    outbound: &HashMap<String, OutboundContext>,
    world: WorldId,
    peer: PeerId,
    generation: AuthorityGeneration,
    membership_hash: Hash32,
) -> bool {
    outbound.values().any(|context| {
        matches!(
            context,
            OutboundContext::Lease {
                world: request_world,
                peer: request_peer,
                generation: request_generation,
                membership_hash: request_membership,
                ..
            } if *request_world == world && *request_peer == peer && *request_generation == generation
                && *request_membership == membership_hash
        )
    })
}

fn recovery_ballot_request_pending(
    outbound: &HashMap<String, OutboundContext>,
    world: WorldId,
    peer: PeerId,
    ballot_hash: Hash32,
) -> bool {
    outbound.values().any(|context| {
        matches!(
            context,
            OutboundContext::RecoveryBallot {
                world: request_world,
                peer: request_peer,
                ballot_hash: request_hash,
            } if *request_world == world && *request_peer == peer && *request_hash == ballot_hash
        )
    })
}

fn epoch_request_pending(
    outbound: &HashMap<String, OutboundContext>,
    world: WorldId,
    peer: PeerId,
    generation: AuthorityGeneration,
) -> bool {
    outbound.values().any(|context| {
        matches!(
            context,
            OutboundContext::Epoch {
                world: request_world,
                peer: request_peer,
                generation: request_generation,
            } if *request_world == world && *request_peer == peer && *request_generation == generation
        )
    })
}

fn status_request_pending(outbound: &HashMap<String, OutboundContext>, world: WorldId, peer: PeerId) -> bool {
    outbound.values().any(|context| {
        matches!(context, OutboundContext::Status { world: request_world, peer: request_peer } if *request_world == world && *request_peer == peer)
    })
}

fn manifest_request_pending(
    outbound: &HashMap<String, OutboundContext>,
    world: WorldId,
    transport: &TransportPeerId,
) -> bool {
    outbound.values().any(|context| {
        matches!(context, OutboundContext::Manifest { world: w, transport: t, .. } if *w == world && t == transport)
    })
}

fn capability_request_pending(outbound: &HashMap<String, OutboundContext>, world: WorldId, peer: PeerId) -> bool {
    outbound.values().any(|context| {
        matches!(context, OutboundContext::HostCapability { world: request_world, peer: request_peer } if *request_world == world && *request_peer == peer)
    })
}

/// Bootstrap/relay infrastructure is never application-authenticated.
/// A specifically configured world peer must instead use an application
/// transport connection, where the receiver performs a fresh signed PeerHello
/// and independently checks world membership, generation and quorum.
/// These hints cannot authorize any game stream or select a Minecraft IP.
fn canonical_application_dial_hints(values: &[String]) -> Result<Vec<String>> {
    if values.len() > MAX_INVITE_ADDRESSES {
        bail!("too many explicit application peer transport hints");
    }
    let mut canonical = Vec::with_capacity(values.len());
    for value in values {
        if value.is_empty() || value != value.trim() || value.chars().count() > MAX_INVITE_ADDRESS_CHARS {
            bail!("invalid explicit application peer transport hint length or whitespace");
        }
        // Only the exact localhost QUIC + transport-PeerId form is allowed
        // as a private CLI hint. Public invitation validation still rejects
        // ALL loopback addresses; no special case enters signed invitations.
        let validated = if let Some(rest) = value.strip_prefix("/ip4/127.0.0.1/udp/") {
            let (port, claimed_peer) = rest
                .split_once("/quic-v1/p2p/")
                .context("loopback peer hint must have a QUIC port and transport PeerId")?;
            let port: u16 = port.parse().context("invalid loopback application peer port")?;
            let peer: TransportPeerId = claimed_peer.parse().context("invalid loopback application transport peer")?;
            if port == 0 || value != &format!("/ip4/127.0.0.1/udp/{port}/quic-v1/p2p/{peer}") {
                bail!("loopback application peer hint is not a canonical private QUIC transport address");
            }
            value.clone()
        } else {
            validate_invite_addresses(std::slice::from_ref(value))
                .context("invalid explicit application peer transport hint")?
                .into_iter()
                .next()
                .context("missing validated application transport address")?
        };
        validate_invite_dial_address(&validated.parse()?)
            .context("explicit application peer DNS address is not safe")?;
        let (_, identity) = value
            .rsplit_once("/p2p/")
            .context("explicit application peer must end with a libp2p /p2p/<transport-peer> identity")?;
        let _: TransportPeerId = identity.parse().context("invalid explicit application transport peer identity")?;
        if !canonical.contains(&validated) {
            canonical.push(validated);
        }
    }
    Ok(canonical)
}

fn dial_explicit_application_peers(node: &mut SwarmNode, values: &[String]) -> Result<()> {
    for value in canonical_application_dial_hints(values)? {
        let address = value.parse().context("invalid explicit application peer multiaddress")?;
        validate_invite_dial_address(&address).context("explicit peer DNS address is not safe to dial")?;
        let (_, identity) =
            value.rsplit_once("/p2p/").context("explicit application peer is missing its transport identity")?;
        let peer: TransportPeerId = identity.parse().context("invalid explicit peer transport identity")?;
        if peer == node.local_transport_peer_id() {
            return Err(anyhow!("explicit application peer cannot be this daemon's own transport identity"));
        }
        node.dial(address).context("failed to dial explicitly selected application peer")?;
    }
    Ok(())
}

#[cfg(test)]
mod explicit_application_dial_tests {
    use super::*;

    #[test]
    fn application_hints_require_bounded_identity_bound_transport_addresses() {
        let peer = swarm_network::generate_transport_key().public().to_peer_id();
        let address = format!("/ip4/127.0.0.1/udp/41100/quic-v1/p2p/{peer}");
        // Public invite validation must continue refusing machine-local
        // loopback, even though a privately configured test peer can dial it.
        assert!(validate_invite_addresses(std::slice::from_ref(&address)).is_err());
        assert_eq!(
            canonical_application_dial_hints(&[address.clone(), address.clone()]).unwrap(),
            vec![address.clone()]
        );
        assert!(canonical_application_dial_hints(&[format!("/ip4/127.0.0.1/udp/0/quic-v1/p2p/{peer}")]).is_err());
        assert!(canonical_application_dial_hints(&[format!("/ip4/127.0.0.1/tcp/41100/p2p/{peer}")]).is_err());
        assert!(canonical_application_dial_hints(&["/ip4/127.0.0.1/udp/41100/quic-v1".into()]).is_err());
        assert!(canonical_application_dial_hints(&["127.0.0.1:25565".into()]).is_err());
        assert!(canonical_application_dial_hints(&["/ip4/127.0.0.1/udp/41100/quic-v1/p2p/not-a-peer".into()]).is_err());
        assert!(canonical_application_dial_hints(&vec![address; 9]).is_err());
    }
}

fn dial_invite_bootstraps(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    authenticated: &HashMap<TransportPeerId, PeerId>,
) -> Result<()> {
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        let (request, pending) = match storage.load_pending_join(world) {
            Ok(request) => (request, true),
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                let Ok(request) = storage.load_completed_join(world) else { continue };
                (request, false)
            }
            Err(error) => {
                warn!(%world, %error, "unreadable pending invitation; reconnect hint refused");
                continue;
            }
        };
        if verify_join_request_signature(&request).is_err()
            || verify_invite_signature(&request.invite).is_err()
            || request.invite.genesis != metadata.genesis
            || request.joining_member.peer_id != identity.peer_id()
            || request.joining_member.public_key != identity.public_key()
            || authenticated.iter().any(|(transport, peer)| {
                *peer == request.invite.inviter_peer_id && node.application_peer(transport) == Some(*peer)
            })
        {
            continue;
        }
        if pending {
            if crate::invite::validate_invite_expiry(request.invite.expires_unix_ms, unix_millis()?).is_err() {
                continue;
            }
        } else {
            // An expired invitation is never resent as a JoinRequest. Its
            // signed addresses can be used only as routing hints for two
            // still-committed peers. Connection-bound auth remains mandatory.
            let Ok(membership) = storage.load_membership_record(world) else { continue };
            if verify_membership_signature(&membership).is_err()
                || !membership.members.iter().any(|member| {
                    !member.banned && member.peer_id == identity.peer_id() && member.public_key == identity.public_key()
                })
                || !membership.members.iter().any(|member| {
                    !member.banned
                        && member.peer_id == request.invite.inviter_peer_id
                        && member.public_key == request.invite.inviter_public_key
                })
            {
                continue;
            }
        }
        for value in request.invite.bootstrap_addrs {
            match value.parse() {
                Ok(address) => {
                    if let Err(error) = validate_invite_dial_address(&address) {
                        warn!(world = %metadata.world_id, %value, %error, "invite bootstrap DNS scope validation failed");
                        continue;
                    }
                    if let Err(error) = node.dial(address) {
                        warn!(world = %metadata.world_id, %value, %error, "invite bootstrap dial failed");
                    }
                }
                Err(error) => warn!(world = %metadata.world_id, %value, %error, "invalid invite bootstrap address"),
            }
        }
    }
    Ok(())
}

fn push_pending_membership_requests(
    storage: &Storage,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    application_peer: PeerId,
    outbound: &mut HashMap<String, OutboundContext>,
) -> Result<()> {
    for metadata in storage.list_worlds()? {
        if let Ok(join) = storage.load_pending_join(metadata.world_id) {
            if join.invite.inviter_peer_id == application_peer
                && verify_join_request_signature(&join).is_ok()
                && verify_invite_signature(&join.invite).is_ok()
                && crate::invite::validate_invite_expiry(join.invite.expires_unix_ms, unix_millis()?).is_ok()
            {
                let world = join.world_id;
                let invite_hash = join.invite.record_hash()?;
                let nonce = join.nonce;
                if !outbound.values().any(|context| matches!(context,
                    OutboundContext::Join { world: pending_world, peer, invite_hash: pending_hash, nonce: pending_nonce }
                        if *pending_world == world && *peer == application_peer && *pending_hash == invite_hash && *pending_nonce == nonce))
                {
                    let id = node.send_request(transport_peer, WireRequest::JoinRequest(Box::new(join)))?;
                    outbound.insert(request_key(&id), OutboundContext::Join { world, peer: application_peer, invite_hash, nonce });
                }
            }
        }
        if let Ok(leave) = storage.load_pending_leave(metadata.world_id) {
            if let Ok(membership) = storage.load_membership_record(metadata.world_id) {
                if membership.authority_peer_id == application_peer {
                    node.send_request(transport_peer, WireRequest::LeaveRequest(Box::new(leave)))?;
                }
            }
        }
    }
    Ok(())
}

/// A first-contact member of a migrated world cannot bootstrap an arbitrary
/// latest epoch. Never run ordinary live snapshot/epoch admission until the
/// certified historical replay has finished.
fn requires_historical_replay(storage: &Storage, world: WorldId) -> Result<bool> {
    // Crash-retirement replay is isolated stale replay, not first contact.
    if storage.crash_retirement_pending(world)? {
        return Ok(false);
    }
    if load_optional_epoch_record(storage, world)?.is_some() {
        return Ok(false);
    }
    if storage.first_contact_replay_pinned(world)? {
        return Ok(true);
    }
    match storage.load_membership_record(world) {
        Ok(record) => {
            verify_membership_signature(&record)?;
            Ok(record.epoch > swarm_cli::world_genesis::GENESIS_EPOCH)
        }
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn awaiting_committed_join(storage: &Storage, world: WorldId) -> Result<bool> {
    match storage.load_pending_join(world) {
        Ok(_) => match storage.load_membership_record(world) {
            Ok(record) => {
                verify_membership_signature(&record)?;
                Ok(false)
            }
            Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        },
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn request_historical_replay_proofs(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let now = Instant::now();
    runtime.stale_replay_requests.retain(|_, sent| now.saturating_duration_since(*sent) < STALE_REPLAY_RETRY);
    let mut pending = outbound
        .values()
        .filter(|context| {
            matches!(context, OutboundContext::HistoricalReplayProof { .. } | OutboundContext::StaleReplayProof { .. })
        })
        .count();
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        if storage.stale_publication_pending(world)?
            || storage.crash_retirement_pending(world)?
            || storage.first_contact_publication_started(world)?
            || load_optional_epoch_record(storage, world)?.is_some()
        {
            continue;
        }
        let Ok(membership) = storage.load_membership_record(world) else { continue };
        if !membership.members.iter().any(|member| {
            !member.banned && member.peer_id == identity.peer_id() && member.public_key == identity.public_key()
        }) || authorize_member(storage, world, identity.peer_id()).is_err()
        {
            continue;
        }
        let descriptor = storage.load_world_descriptor(world)?;
        if descriptor.members != membership.members {
            continue;
        }
        request_world_statuses(storage, node, outbound, runtime, &descriptor, identity.peer_id())?;
        let membership_hash = membership.record_hash()?;
        if pending >= MAX_HISTORICAL_REPLAY_WORKERS
            || outbound.values().any(|context| matches!(context, OutboundContext::HistoricalReplayProof { world: existing, .. } if *existing == world))
        {
            continue;
        }
        let pinned = storage.load_first_contact_replay(world)?;
        let minimum = pinned
            .as_ref()
            .and_then(|staged| staged.proof.epochs.last().map(|epoch| epoch.epoch_number))
            .unwrap_or(membership.epoch);
        let newer = runtime
            .authenticated_peers
            .iter()
            .filter_map(|(transport, peer)| {
                if node.application_peer(transport) != Some(*peer)
                    || !descriptor.member(*peer).is_some_and(|member| !member.banned && member.authority_eligible)
                    || runtime.stale_replay_requests.contains_key(&(world, *peer))
                {
                    return None;
                }
                let observed = runtime.peer_status.get(&(world, *peer))?;
                if observed.status.epoch <= minimum
                    || observed.status.latest_snapshot.is_none()
                    || observed.status.compatibility_fingerprint != descriptor.compatibility_fingerprint
                    || now.saturating_duration_since(observed.observed_at) >= STATUS_FRESHNESS
                {
                    return None;
                }
                Some((*transport, *peer, observed.status.epoch))
            })
            .max_by_key(|(_, peer, epoch)| (*epoch, *peer));
        // Genesis first-use normally follows ordinary direct replication.
        // Use replay there only if a newer generation has been observed.
        let candidate = newer.map(|(transport, peer, _)| (transport, peer)).or_else(|| {
            if pinned.is_some()
                || membership.epoch <= swarm_cli::world_genesis::GENESIS_EPOCH
                || runtime.stale_replay_requests.contains_key(&(world, membership.authority_peer_id))
            {
                return None;
            }
            runtime.authenticated_peers.iter().find_map(|(transport, peer)| {
                (*peer == membership.authority_peer_id && node.application_peer(transport) == Some(*peer))
                    .then_some((*transport, *peer))
            })
        });
        let Some((transport, peer)) = candidate else { continue };
        let request = node.send_request(&transport, WireRequest::HistoricalReplayProof { world_id: world })?;
        outbound.insert(request_key(&request), OutboundContext::HistoricalReplayProof { world, peer, membership_hash });
        runtime.stale_replay_requests.insert((world, peer), now);
        pending += 1;
    }
    Ok(())
}

fn verify_and_stage_replay_proof(
    storage: &Storage,
    local: &PeerIdentity,
    world: WorldId,
    authority: PeerId,
    membership_hash: Hash32,
    bytes: &[u8],
) -> Result<()> {
    if bytes.is_empty()
        || bytes.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
        || load_optional_epoch_record(storage, world)?.is_some()
    {
        bail!("historical replay proof is oversized or world is not awaiting historical replay");
    }
    let proof: HistoricalReplayProofV1 = postcard::from_bytes(bytes)?;
    if proof.world_id != world {
        bail!("historical proof references the wrong world");
    }
    verify_and_stage_first_contact_replay(storage, local, authority, membership_hash, proof)
}

/// Select at most one targeted offer per tick, with bounded retry state.
/// Only a local accepted authority may offer its history, and only to an
/// authenticated non-banned member of its exact signed current roster.
fn select_historical_replay_offer(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &SwarmNode,
    runtime: &mut LeaseRuntime,
) -> Result<Option<(WorldId, TransportPeerId, PeerId)>> {
    let now = Instant::now();
    runtime.replay_offers_sent.retain(|_, sent| now.saturating_duration_since(*sent) < STALE_REPLAY_RETRY);
    if runtime.replay_offers_sent.len() >= MAX_TRACKED_REPLAY_OFFERS {
        return Ok(None);
    }
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        let Ok(epoch) = storage.load_epoch_record(world) else { continue };
        if epoch.mode == EpochMode::Solo
            || epoch.epoch_number <= swarm_cli::world_genesis::GENESIS_EPOCH
            || epoch.authority_peer_id != identity.peer_id()
            || epoch.authority_public_key != identity.public_key()
        {
            continue;
        }
        let Ok(membership) = storage.load_membership_record(world) else { continue };
        if verify_membership_signature(&membership).is_err()
            || membership.epoch != epoch.epoch_number
            || membership.authority_peer_id != identity.peer_id()
            || membership.authority_public_key != identity.public_key()
        {
            continue;
        }
        let Ok(descriptor) = storage.load_world_descriptor(world) else { continue };
        if descriptor.members != membership.members {
            continue;
        }
        for (transport, peer) in &runtime.authenticated_peers {
            if *peer == identity.peer_id()
                || node.application_peer(transport) != Some(*peer)
                || authorized_descriptor_member(&descriptor, *peer).is_err()
                || runtime.replay_offers_sent.contains_key(&(world, *peer))
                || runtime.peer_status.get(&(world, *peer)).is_some_and(|observed| {
                    now.saturating_duration_since(observed.observed_at) < STATUS_FRESHNESS
                        && observed.status.epoch >= epoch.epoch_number
                })
            {
                continue;
            }
            runtime.replay_offers_sent.insert((world, *peer), now);
            return Ok(Some((world, *transport, *peer)));
        }
    }
    Ok(None)
}

fn collect_member_replay_proof(
    storage: &Storage,
    signer: &PeerIdentity,
    world: WorldId,
    recipient: PeerId,
) -> Result<(Hash32, Hash32, Vec<u8>)> {
    authorize_member(storage, world, recipient)?;
    let proof = collect_replay_proof(storage, signer, world)?;
    let membership = proof.membership.last().context("missing replay membership")?;
    if !membership.members.iter().any(|member| !member.banned && member.peer_id == recipient) {
        bail!("replay recipient is not in the signed membership");
    }
    Ok((
        membership.record_hash()?,
        proof.epochs.last().context("missing replay epoch")?.record_hash()?,
        postcard::to_allocvec(&proof)?,
    ))
}

/// An offer may come from a successor admitted after our last accepted
/// roster. Never ask it for data until its complete signed history extends
/// our exact existing admission or canonical anchor. No offer creates a world.
fn verify_and_stage_offered_replay(
    storage: &Storage,
    local: &PeerIdentity,
    world: WorldId,
    source: PeerId,
    bytes: &[u8],
) -> Result<()> {
    storage.load_world(world)?;
    if bytes.is_empty()
        || bytes.len() > swarm_protocol::MAX_REPLAY_PROOF_BYTES
        || storage.stale_publication_pending(world)?
        || storage.first_contact_publication_started(world)?
    {
        bail!("historical proof offer is unavailable or publication already started");
    }
    let proof: HistoricalReplayProofV1 = postcard::from_bytes(bytes)?;
    if proof.world_id != world
        || postcard::to_allocvec(&proof)? != bytes
        || !proof.epochs.last().is_some_and(|epoch| epoch.epoch_number > swarm_cli::world_genesis::GENESIS_EPOCH)
    {
        bail!("historical proof offer is not a canonical migrated world envelope");
    }
    let anchor = if storage.crash_retirement_pending(world)? {
        Some(storage.load_staged_stale_replay_proof(world)?.context("missing frozen retirement proof")?.0)
    } else if load_optional_epoch_record(storage, world)?.is_some() {
        Some(storage.stale_replay_anchor(world)?)
    } else {
        None
    };
    if let Some(anchor) = anchor {
        verify_and_stage_stale_replay(storage, local, source, &anchor, proof)
    } else {
        if awaiting_committed_join(storage, world)? {
            bail!("historical proof offer requires an already committed admission");
        }
        let admission = storage.load_membership_record(world)?;
        verify_and_stage_first_contact_replay(storage, local, source, admission.record_hash()?, proof)
    }
}

/// A remote status is an untrusted discovery hint. Request a signed
/// successor envelope only from a connection-authenticated known member;
/// never infer a new epoch or change membership from the status itself.
fn request_stale_replay_proofs(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let now = Instant::now();
    runtime.stale_replay_requests.retain(|_, sent| now.saturating_duration_since(*sent) < STALE_REPLAY_RETRY);
    let mut pending = outbound
        .values()
        .filter(|context| {
            matches!(context, OutboundContext::HistoricalReplayProof { .. } | OutboundContext::StaleReplayProof { .. })
        })
        .count();
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        if storage.stale_publication_pending(world)? {
            continue;
        }
        let pinned_retirement = if storage.crash_retirement_pending(world)? {
            storage.load_staged_stale_replay_proof(world)?
        } else {
            None
        };
        let (epoch, descriptor) = if let Some((anchor, _)) = &pinned_retirement {
            (anchor.epoch.clone(), anchor.descriptor.clone())
        } else {
            let Ok(epoch) = storage.load_epoch_record(world) else { continue };
            let Ok(descriptor) = storage.load_world_descriptor(world) else { continue };
            (epoch, descriptor)
        };
        if epoch.epoch_number == 0 || epoch.mode == EpochMode::Solo {
            continue;
        }
        if !descriptor
            .member(identity.peer_id())
            .is_some_and(|member| !member.banned && member.public_key == identity.public_key())
        {
            continue;
        }
        // Player-only peers also need discovery of a newer authority even
        // though they never enter the hosting recovery election.
        request_world_statuses(storage, node, outbound, runtime, &descriptor, identity.peer_id())?;
        if pending >= MAX_HISTORICAL_REPLAY_WORKERS
            || outbound.values().any(|context| {
                matches!(context,
                    OutboundContext::StaleReplayProof { anchor, .. } if anchor.epoch.world_id == world
                )
            })
        {
            continue;
        }
        let minimum = if let Some((_, proof)) = &pinned_retirement {
            proof.epochs.last().map(|target| target.epoch_number).unwrap_or(epoch.epoch_number)
        } else {
            storage
                .load_staged_stale_replay_proof(world)?
                .and_then(|(_, proof)| proof.epochs.last().map(|target| target.epoch_number))
                .unwrap_or(epoch.epoch_number)
        };
        let candidate = runtime
            .authenticated_peers
            .iter()
            .filter_map(|(transport, peer)| {
                if node.application_peer(transport) != Some(*peer)
                    || !descriptor.member(*peer).is_some_and(|member| !member.banned && member.authority_eligible)
                    || runtime.stale_replay_requests.contains_key(&(world, *peer))
                {
                    return None;
                }
                let observed = runtime.peer_status.get(&(world, *peer))?;
                if observed.status.epoch <= minimum
                    || observed.status.latest_snapshot.is_none()
                    || observed.status.compatibility_fingerprint != descriptor.compatibility_fingerprint
                    || now.saturating_duration_since(observed.observed_at) >= STATUS_FRESHNESS
                {
                    return None;
                }
                Some((*transport, *peer, observed.status.epoch))
            })
            .max_by_key(|(_, peer, generation)| (*generation, *peer));
        let Some((transport, peer, _)) = candidate else { continue };
        let anchor = if let Some((anchor, _)) = pinned_retirement {
            anchor
        } else {
            let Ok(anchor) = storage.stale_replay_anchor(world) else { continue };
            anchor
        };
        if anchor.epoch != epoch {
            continue;
        }
        let request = node.send_request(&transport, WireRequest::HistoricalReplayProof { world_id: world })?;
        outbound.insert(request_key(&request), OutboundContext::StaleReplayProof { peer, anchor: Box::new(anchor) });
        runtime.stale_replay_requests.insert((world, peer), now);
        pending += 1;
    }
    Ok(())
}

/// Request exactly the next checkpoint from the pinned proof. The durable
/// canonical head, not an in-memory cursor, determines restart progress.
/// These decoded references are only request hints; manifest admission and
/// final publication independently verify the entire signed envelope.
fn drive_historical_replay_downloads(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &LeaseRuntime,
) -> Result<Vec<WorldId>> {
    let mut ready = Vec::new();
    let mut pending =
        outbound.values().filter(|context| matches!(context, OutboundContext::HistoricalReplayNext { .. })).count();
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        if storage.stale_publication_pending(world)?
            || storage.crash_retirement_pending(world)?
            || !requires_historical_replay(storage, world)?
        {
            continue;
        }
        let Some(staged) = storage.load_first_contact_replay(world)? else { continue };
        let proof = staged.proof;
        let membership = proof.membership.last().context("staged replay lacks target membership")?;
        if !membership.members.iter().any(|member| {
            !member.banned && member.peer_id == identity.peer_id() && member.public_key == identity.public_key()
        }) {
            continue;
        }
        let membership_hash = membership.record_hash()?;
        if proof.world_id != world
            || proof.checkpoints.is_empty()
            || proof.checkpoints.len() > swarm_protocol::MAX_REPLAY_CHECKPOINTS
        {
            bail!("staged replay target no longer matches committed membership");
        }
        let head = storage.canonical_snapshot_head(world)?.head;
        let index = match head {
            None => 0,
            Some(head) => {
                let position = usize::try_from(head.snapshot_number.checked_sub(1).context("invalid replay head")?)?;
                let expected = proof.checkpoints.get(position).context("replay head outside pinned proof")?;
                if expected.manifest_hash != head.manifest_hash
                    || expected.epoch != head.epoch
                    || expected.sequence != head.sequence
                {
                    bail!("durable replay head differs from pinned checkpoint");
                }
                position + 1
            }
        };
        if index == proof.checkpoints.len() {
            ready.push(world);
            continue;
        }
        if pending >= MAX_HISTORICAL_REPLAY_WORKERS || outbound.values().any(|context| matches!(context, OutboundContext::HistoricalReplayNext { world: existing } if *existing == world)) {
            continue;
        }
        let Some((transport, _)) = runtime.authenticated_peers.iter().find(|(transport, app)| {
            **app == membership.authority_peer_id
                && node.application_peer(transport) == Some(membership.authority_peer_id)
        }) else {
            continue;
        };
        let checkpoint = &proof.checkpoints[index];
        let request = node.send_request(
            transport,
            WireRequest::HistoricalReplayNext {
                world_id: world,
                membership_hash,
                snapshot_number: checkpoint.snapshot_number,
                manifest_hash: checkpoint.manifest_hash,
            },
        )?;
        outbound.insert(request_key(&request), OutboundContext::HistoricalReplayNext { world });
        pending += 1;
    }
    Ok(ready)
}

fn publish_historical_replay(
    storage: &Storage,
    local: &PeerIdentity,
    world: WorldId,
) -> Result<(PeerId, ReplicaAckV1)> {
    let verified = load_staged_replay(storage, world)?.context("staged historical replay proof is missing")?;
    let proof = verified.proof();
    let membership = proof.membership.last().context("missing final historical membership")?;
    if membership.authority_peer_id == local.peer_id()
        || !membership.members.iter().any(|member| {
            !member.banned && member.peer_id == local.peer_id() && member.public_key == local.public_key()
        })
    {
        bail!("first-contact publication is not for the admitted local replica");
    }
    let epoch = proof.epochs.last().context("missing final historical epoch")?;
    let target = proof.checkpoints.last().context("missing final historical checkpoint")?;
    verified.publish(storage)?;
    Ok((
        epoch.authority_peer_id,
        ReplicaAckV1 {
            world_id: world,
            snapshot_number: target.snapshot_number,
            manifest_hash: target.manifest_hash,
            state_root: target.state_root,
            complete: true,
        },
    ))
}

/// Stale replicas request only missing suffix checkpoints. A completed
/// suffix (or interrupted publication intent) is handed to the dedicated
/// fenced publication worker, not the first-contact path.
fn drive_stale_replay_downloads(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &LeaseRuntime,
) -> Result<Vec<WorldId>> {
    let mut ready = Vec::new();
    let mut pending =
        outbound.values().filter(|context| matches!(context, OutboundContext::HistoricalReplayNext { .. })).count();
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        if storage.stale_publication_pending(world)? {
            ready.push(world);
            continue;
        }
        let Some(progress) = storage.stale_replay_progress(world)? else { continue };
        let membership = progress.proof.membership.last().context("stale replay has no target membership")?;
        if !stale_replay_recipient_allowed(storage, identity, &progress.anchor, &progress.proof).unwrap_or(false)
            || membership.authority_peer_id == identity.peer_id()
            || !membership.members.iter().any(|member| {
                !member.banned && member.peer_id == identity.peer_id() && member.public_key == identity.public_key()
            })
        {
            continue;
        }
        let Some(checkpoint) = progress.proof.checkpoints.get(progress.completed) else {
            ready.push(world);
            continue;
        };
        if pending >= MAX_HISTORICAL_REPLAY_WORKERS {
            continue;
        }
        if outbound.values().any(|context| matches!(context, OutboundContext::HistoricalReplayNext { world: existing } if *existing == world)) {
            continue;
        }
        let Some((transport, _)) = runtime.authenticated_peers.iter().find(|(transport, peer)| {
            **peer == membership.authority_peer_id && node.application_peer(transport) == Some(**peer)
        }) else {
            continue;
        };
        let id = node.send_request(
            transport,
            WireRequest::HistoricalReplayNext {
                world_id: world,
                membership_hash: membership.record_hash()?,
                snapshot_number: checkpoint.snapshot_number,
                manifest_hash: checkpoint.manifest_hash,
            },
        )?;
        outbound.insert(request_key(&id), OutboundContext::HistoricalReplayNext { world });
        pending += 1;
    }
    Ok(ready)
}

fn publish_stale_historical_replay(
    storage: &Storage,
    local: &PeerIdentity,
    world: WorldId,
) -> Result<(PeerId, ReplicaAckV1)> {
    let proof = publish_stale_replay(storage, local, world)?;
    let epoch = proof.epochs.last().context("stale replay final epoch missing")?;
    let target = proof.checkpoints.last().context("stale replay final checkpoint missing")?;
    Ok((
        epoch.authority_peer_id,
        ReplicaAckV1 {
            world_id: world,
            snapshot_number: target.snapshot_number,
            manifest_hash: target.manifest_hash,
            state_root: target.state_root,
            complete: true,
        },
    ))
}

fn authorize_stale_manifest(
    storage: &Storage,
    identity: &PeerIdentity,
    source: PeerId,
    membership_hash: Hash32,
    manifest: &SnapshotManifestV1,
) -> Result<StaleReplayDownload> {
    let world = manifest.world_id;
    let (anchor, proof) = storage.load_staged_stale_replay_proof(world)?.context("no pinned stale replay history")?;
    let membership = proof.membership.last().context("missing stale replay membership")?.clone();
    if !stale_replay_recipient_allowed(storage, identity, &anchor, &proof)?
        || membership.authority_peer_id == identity.peer_id()
        || membership.record_hash()? != membership_hash
        || membership.authority_peer_id != source
        || !membership.members.iter().any(|member| {
            !member.banned && member.peer_id == identity.peer_id() && member.public_key == identity.public_key()
        })
    {
        bail!("stale manifest is not bound to the pinned successor membership");
    }
    let verified = verify_replay_proof(proof, &storage.load_world(world)?.genesis, &membership)?;
    verified.verify_manifest(manifest)?;
    Ok(storage.open_stale_replay_download(source, membership_hash, manifest)?)
}

fn authorize_historical_manifest(
    storage: &Storage,
    local: &PeerIdentity,
    application_peer: PeerId,
    membership_hash: Hash32,
    manifest: &SnapshotManifestV1,
) -> Result<()> {
    let world = manifest.world_id;
    if !requires_historical_replay(storage, world)? {
        bail!("historical manifest arrived outside first-contact replay");
    }
    let verified = load_staged_replay(storage, world)?.context("no verified replay proof for manifest")?;
    let target = verified.proof().membership.last().context("missing replay target membership")?;
    if target.record_hash()? != membership_hash
        || target.authority_peer_id != application_peer
        || target.authority_peer_id == local.peer_id()
        || !target.members.iter().any(|member| {
            !member.banned && member.peer_id == local.peer_id() && member.public_key == local.public_key()
        })
        || !storage.load_membership_record(world)?.members.iter().any(|member| {
            !member.banned && member.peer_id == local.peer_id() && member.public_key == local.public_key()
        })
    {
        bail!("historical manifest source is not the exact pinned target authority");
    }
    verified.verify_manifest(manifest)?;
    storage.validate_replica_history(manifest)?;
    Ok(())
}

fn first_contact_target_matches(
    storage: &Storage,
    world: WorldId,
    source: PeerId,
    membership_hash: Hash32,
) -> Result<bool> {
    let Some(staged) = storage.load_first_contact_replay(world)? else { return Ok(false) };
    let target = staged.proof.membership.last().context("missing replay target membership")?;
    Ok(target.authority_peer_id == source && target.record_hash()? == membership_hash)
}

fn push_known_worlds(
    storage: &Storage,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    application_peer: PeerId,
    local_peer: PeerId,
    outbound: &mut HashMap<String, OutboundContext>,
) -> Result<()> {
    for metadata in storage.list_worlds()? {
        let world = metadata.world_id;
        let Ok(descriptor) = storage.load_world_descriptor(world) else { continue };
        let local_is_authority =
            storage.load_epoch_record(world).is_ok_and(|epoch| epoch.authority_peer_id == local_peer);
        if !local_is_authority && !storage.background_seeding_enabled(world)? {
            continue;
        }

        if let Ok(membership) = storage.load_membership_record(world) {
            if let Ok(certificate) = storage.load_membership_certificate(world) {
                if certificate.proposal.proposed.record_hash()? == membership.record_hash()?
                    && proposal_member(&certificate.proposal, application_peer).is_some()
                {
                    let request = membership_commit_request(storage, &certificate, application_peer)?;
                    let id = node.send_request(transport_peer, request)?;
                    outbound.insert(
                        request_key(&id),
                        OutboundContext::MembershipCommit {
                            world,
                            peer: application_peer,
                            sequence: membership.sequence,
                        },
                    );
                    continue;
                }
            }
        }
        if authorized_descriptor_member(&descriptor, application_peer).is_err() {
            continue;
        }
        push_committed_world_payload(storage, node, transport_peer, application_peer, world, outbound, true)?;
    }
    Ok(())
}

fn push_committed_world_payload(
    storage: &Storage,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    application_peer: PeerId,
    world: WorldId,
    outbound: &mut HashMap<String, OutboundContext>,
    include_membership: bool,
) -> Result<()> {
    if node.application_peer(transport_peer) != Some(application_peer)
        || authorize_committed_member(storage, world, application_peer).is_err()
    {
        return Ok(());
    }
    let genesis_bootstrap = genesis_bootstrap_base(storage, world)?.is_some();
    if let Ok(config) = storage.load_world_config(world) {
        node.send_request(transport_peer, WireRequest::WorldConfig(Box::new(config)))?;
    }
    if let Ok(branch) = storage.load_solo_branch(world) {
        node.send_request(transport_peer, WireRequest::SoloBranch(Box::new(branch)))?;
    }
    if !genesis_bootstrap {
        if let Ok(epoch) = storage.load_epoch_record(world) {
            if epoch.mode == EpochMode::Recovery {
                if let Ok(certificate) = storage.load_recovery_certificate(world) {
                    node.send_request(
                        transport_peer,
                        WireRequest::RecoveryEpoch { record: epoch, certificate: Box::new(certificate) },
                    )?;
                }
            } else {
                node.send_request(transport_peer, WireRequest::Epoch(epoch))?;
            }
        }
    }
    if include_membership {
        if let Ok(membership) = storage.load_membership_record(world) {
            node.send_request(transport_peer, WireRequest::Membership(membership))?;
        }
    }
    // Do NOT broadcast a transfer during generic reconnect/bootstrap sync.
    // Even a correctly signed Prepared phase can arrive at the target before
    // the source has replicated its final checkpoint to all active voters or
    // collected their acknowledgements. The staged transfer driver exclusively
    // controls phase delivery and retries (including reconnects).
    if let Ok(sleep) = storage.load_sleep_record(world) {
        node.send_request(transport_peer, WireRequest::Sleep(sleep))?;
    }
    // A newly admitted peer cannot accept an arbitrary latest checkpoint:
    // it must begin at the retained signed genesis base and accept the
    // authority epoch there before the existing lease-driven catch-up.
    // Ask for progress instead of blindly offering the head in this case.
    if genesis_bootstrap {
        if !status_request_pending(outbound, world, application_peer) {
            let id = node.send_request(transport_peer, WireRequest::WorldStatus { world_id: world })?;
            outbound.insert(request_key(&id), OutboundContext::Status { world, peer: application_peer });
        }
    } else if let Some(manifest) = storage.latest_snapshot(world)? {
        verify_snapshot_signature(&manifest)?;
        if !manifest_request_pending(outbound, world, transport_peer) {
            let id = node.send_request(transport_peer, WireRequest::SnapshotManifest(manifest.clone()))?;
            outbound.insert(
                request_key(&id),
                OutboundContext::Manifest {
                    world,
                    transport: *transport_peer,
                    snapshot_number: manifest.snapshot_number,
                    historical_membership: None,
                },
            );
        }
    }
    Ok(())
}

/// Only the original, creator-signed quorum generation has enough locally
/// retained history to bootstrap a previously empty replica this way. Later
/// generations require their historical transition certificates/configs;
/// never infer those from an arbitrary manifest or the current epoch.
fn genesis_bootstrap_base(storage: &Storage, world: WorldId) -> Result<Option<(EpochRecordV1, SnapshotManifestV1)>> {
    let Some(epoch) = load_optional_epoch_record(storage, world)? else { return Ok(None) };
    if epoch.mode != EpochMode::Quorum
        || epoch.epoch_number != crate::world_genesis::GENESIS_EPOCH
        || epoch.fencing_token != 1
        || epoch.previous_epoch_hash.is_some()
    {
        return Ok(None);
    }
    let metadata = storage.load_world(world)?;
    if metadata.genesis.creator_public_key != epoch.authority_public_key
        || peer_id_from_public_key(&metadata.genesis.creator_public_key) != epoch.authority_peer_id
    {
        return Ok(None);
    }
    verify_signature(epoch.authority_peer_id, epoch.authority_public_key, &epoch.signing_bytes()?, &epoch.signature)?;
    let base = match storage.load_snapshot(world, 1) {
        Ok(base) => base,
        Err(StorageError::SnapshotNotFound(_)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    verify_snapshot_signature(&base)?;
    if base.epoch != epoch.epoch_number
        || base.previous_snapshot_hash.is_some()
        || base.authority_peer_id != epoch.authority_peer_id
        || base.authority_public_key != epoch.authority_public_key
        || base.state_root != epoch.base_state_hash
    {
        return Ok(None);
    }
    Ok(Some((epoch, base)))
}

/// Status is an authenticated routing hint, never a replica receipt or an
/// authority vote. A recipient still verifies each manifest and its blobs,
/// persists the exact direct extension, and independently accepts the epoch.
fn drive_genesis_catchup(
    context: &HandlerContext<'_>,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    peer: PeerId,
    status: &WorldStatusV1,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let world = status.world_id;
    let storage = context.storage;
    if status.epoch > crate::world_genesis::GENESIS_EPOCH {
        return drive_ordinary_catchup(context, node, transport_peer, peer, status, outbound, runtime);
    }
    let descriptor = storage.load_world_descriptor(world)?;
    authorize_committed_member(storage, world, peer)?;
    authorize_committed_member(storage, world, context.identity.peer_id())?;
    // Healthy peers already at a later head of the initial generation
    // need no history scan. This is only a no-send optimization; it cannot
    // create a receipt or satisfy a transfer/authority gate.
    if storage.canonical_snapshot_head(world)?.head.is_some_and(|head| {
        head.snapshot_number > 1
            && head.epoch == status.epoch
            && head.sequence == status.sequence
            && status.latest_snapshot == Some(head.manifest_hash)
    }) {
        return Ok(());
    }
    let Some((epoch, base)) = genesis_bootstrap_base(storage, world)? else { return Ok(()) };
    if status.compatibility_fingerprint != descriptor.compatibility_fingerprint
        || (epoch.authority_peer_id != context.identity.peer_id() && !storage.background_seeding_enabled(world)?)
    {
        return Ok(());
    }
    let generation = AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token };
    let now = Instant::now();
    let base_hash = base.manifest_hash()?;
    let membership_hash = storage.load_membership_record(world)?.record_hash()?;
    let has_epoch_ack = runtime.epoch_acks.get(&(world, peer)) == Some(&generation)
        || runtime.lease_acks.get(&(world, peer)).is_some_and(|ack| ack.fresh_for(generation, membership_hash, now));
    let empty =
        status.epoch == 0 && status.sequence == 0 && status.latest_snapshot.is_none() && status.state_hash.is_none();
    let at_base = status.epoch == epoch.epoch_number
        && status.sequence == base.sequence
        && status.latest_snapshot == Some(base_hash)
        && status.state_hash == Some(base.state_root);
    if at_base && !has_epoch_ack {
        // The exact base may already have been finalized before a lost
        // ReplicaAck. Re-send the signed epoch, not a new checkpoint or lease.
        // The receiver's epoch admission still requires its actual local base.
        if !epoch_request_pending(outbound, world, peer, generation) {
            let id = node.send_request(transport_peer, WireRequest::Epoch(epoch))?;
            outbound.insert(request_key(&id), OutboundContext::Epoch { world, peer, generation });
        }
        return Ok(());
    }
    if runtime.replications.contains_key(&(*transport_peer, world))
        || manifest_request_pending(outbound, world, transport_peer)
    {
        return Ok(());
    }
    let manifest = if empty {
        base
    } else {
        if status.epoch != epoch.epoch_number {
            return Ok(());
        }
        let Some(parent_hash) = status.latest_snapshot else { return Ok(()) };
        let head = storage.canonical_snapshot_head(world)?.head;
        if head.is_some_and(|reference| reference.manifest_hash == parent_hash && reference.sequence == status.sequence)
        {
            return Ok(());
        }
        let history = storage.list_snapshots(world)?;
        let Some(parent) = history.iter().find(|candidate| {
            candidate.sequence == status.sequence
                && status.state_hash == Some(candidate.state_root)
                && candidate.manifest_hash().ok() == Some(parent_hash)
                && candidate.epoch == epoch.epoch_number
                && candidate.authority_peer_id == epoch.authority_peer_id
                && candidate.authority_public_key == epoch.authority_public_key
        }) else {
            return Ok(());
        };
        verify_snapshot_signature(parent)?;
        let Some(next) = history.iter().find(|candidate| {
            Some(candidate.snapshot_number) == parent.snapshot_number.checked_add(1)
                && Some(candidate.sequence) == parent.sequence.checked_add(1)
                && candidate.previous_snapshot_hash == Some(parent_hash)
                && candidate.epoch == epoch.epoch_number
                && candidate.authority_peer_id == epoch.authority_peer_id
                && candidate.authority_public_key == epoch.authority_public_key
        }) else {
            return Ok(());
        };
        next.clone()
    };
    verify_snapshot_signature(&manifest)?;
    let hash = manifest.manifest_hash()?;
    if runtime
        .transfer_manifest_requests
        .get(&(world, peer))
        .is_some_and(|(previous, sent)| *previous == hash && now < *sent)
    {
        return Ok(());
    }
    let id = node.send_request(transport_peer, WireRequest::SnapshotManifest(manifest.clone()))?;
    outbound.insert(
        request_key(&id),
        OutboundContext::Manifest {
            world,
            transport: *transport_peer,
            snapshot_number: manifest.snapshot_number,
            historical_membership: None,
        },
    );
    runtime.transfer_manifest_requests.insert((world, peer), (hash, now + TRANSFER_MANIFEST_RETRY));
    Ok(())
}

// Later-generation catch-up never invents a missing base or epoch. Offer
// only a direct signed successor of the exact reported canonical parent.
fn drive_ordinary_catchup(
    context: &HandlerContext<'_>,
    node: &mut SwarmNode,
    transport: &TransportPeerId,
    peer: PeerId,
    status: &WorldStatusV1,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let world = status.world_id;
    let storage = context.storage;
    let local = context.identity.peer_id();
    if !ordinary_replica_upload_allowed(storage, world, local)
        || runtime.replications.contains_key(&(*transport, world))
        || manifest_request_pending(outbound, world, transport)
    {
        return Ok(());
    }
    let (_, epoch) = parallel_replication::scope(storage, world, local)?;
    authorize_committed_member(storage, world, peer)?;
    let descriptor = storage.load_world_descriptor(world)?;
    if status.epoch != epoch.epoch_number || status.compatibility_fingerprint != descriptor.compatibility_fingerprint {
        return Ok(());
    }
    let Some(parent_hash) = status.latest_snapshot else { return Ok(()) };
    if storage.canonical_snapshot_head(world)?.head.is_some_and(|head| head.manifest_hash == parent_hash) {
        return Ok(());
    }
    let history = storage.list_snapshots(world)?;
    let Some(parent) = history.iter().find(|candidate| {
        candidate.sequence == status.sequence
            && status.state_hash == Some(candidate.state_root)
            && candidate.manifest_hash().ok() == Some(parent_hash)
            && candidate.epoch == epoch.epoch_number
            && candidate.authority_peer_id == epoch.authority_peer_id
            && candidate.authority_public_key == epoch.authority_public_key
    }) else {
        return Ok(());
    };
    verify_snapshot_signature(parent)?;
    let Some(next) = history.iter().find(|candidate| {
        Some(candidate.snapshot_number) == parent.snapshot_number.checked_add(1)
            && Some(candidate.sequence) == parent.sequence.checked_add(1)
            && candidate.previous_snapshot_hash == Some(parent_hash)
            && candidate.epoch == epoch.epoch_number
            && candidate.authority_peer_id == epoch.authority_peer_id
            && candidate.authority_public_key == epoch.authority_public_key
    }) else {
        return Ok(());
    };
    verify_snapshot_signature(next)?;
    let hash = next.manifest_hash()?;
    let now = Instant::now();
    if runtime
        .transfer_manifest_requests
        .get(&(world, peer))
        .is_some_and(|(previous, deadline)| *previous == hash && now < *deadline)
    {
        return Ok(());
    }
    let id = node.send_request(transport, WireRequest::SnapshotManifest(next.clone()))?;
    outbound.insert(
        request_key(&id),
        OutboundContext::Manifest {
            world,
            transport: *transport,
            snapshot_number: next.snapshot_number,
            historical_membership: None,
        },
    );
    runtime.transfer_manifest_requests.insert((world, peer), (hash, now + TRANSFER_MANIFEST_RETRY));
    Ok(())
}

fn pin_inbound_manifest(
    storage: &Storage,
    state: &RequestState<'_>,
    manifest: &SnapshotManifestV1,
) -> Result<Option<ActiveReplicationLease>> {
    if state.pending_manifests.get(&manifest.world_id) == Some(manifest)
        && state.leases.inbound_replication_pins.contains_key(&manifest.world_id)
    {
        return Ok(None);
    }
    let hashes = manifest.entries.iter().map(|entry| entry.blob.hash).collect::<Vec<_>>();
    Ok(Some(storage.pin_replication_hashes(manifest.world_id, &hashes)?))
}

fn storage_paused_response() -> WireResponse {
    // Do not reveal another device's free space or local filesystem paths.
    WireResponse::Error {
        code: "STORAGE_PAUSED".into(),
        message: "Receiving device paused payload writes; free space or adjust its local storage quota".into(),
    }
}

fn cache_paused_response() -> WireResponse {
    WireResponse::Error {
        code: "CACHE_PAUSED".into(),
        message: "Ordinary replica payload deferred by local cache policy or controlled pull availability".into(),
    }
}

fn handle_request(
    context: &HandlerContext<'_>,
    node: &mut SwarmNode,
    transport_peer: TransportPeerId,
    application_peer: PeerId,
    request: WireRequest,
    channel: ResponseChannel<WireResponse>,
    state: &mut RequestState<'_>,
) -> Result<()> {
    let identity = context.identity;
    let storage = context.storage;
    if let Some(world_id) = request.membership_world_id() {
        let historical_manifest = matches!(&request, WireRequest::HistoricalReplayManifest { .. });
        let historical_chunk =
            matches!(&request, WireRequest::BlobChunk { .. })
                && state.leases.historical_inbound.get(&world_id).is_some_and(|pending| {
                    pending.transport == transport_peer && pending.authority == application_peer
                });
        if historical_manifest || historical_chunk {
            // Only these data-only match arms can independently authorize
            // the exact pinned successor, including a previously unknown
            // member. They still check signed proof, manifest and cursor.
            if !storage.crash_retirement_pending(world_id)? && awaiting_committed_join(storage, world_id)? {
                bail!("historical data requires committed admission");
            }
        } else {
            if storage.crash_retirement_pending(world_id)? {
                bail!("certified crash retirement fences ordinary world RPCs");
            }
            if let Err(error) = authorize_member(storage, world_id, application_peer) {
                tracing::debug!(world = %world_id, peer = %application_peer, %error, "world RPC access denied");
                // Identical refusal for absent worlds, removed/banned peers
                // and ambiguous local metadata; no existence oracle.
                node.respond(
                    channel,
                    WireResponse::Error {
                        code: "WORLD_ACCESS_DENIED".into(),
                        message: "World access unavailable".into(),
                    },
                )?;
                return Ok(());
            }
            let awaiting_join = awaiting_committed_join(storage, world_id)?;
            let replay_required = requires_historical_replay(storage, world_id)?;
            if matches!(
                &request,
                WireRequest::SnapshotManifest(_)
                    | WireRequest::Epoch(_)
                    | WireRequest::RecoveryEpoch { .. }
                    | WireRequest::WorldConfig(_)
                    | WireRequest::AuthorityTransfer(_)
                    | WireRequest::Sleep(_)
                    | WireRequest::SoloBranch(_)
                    | WireRequest::LeaseGrant(_)
                    | WireRequest::RecoveryBallot(_)
            ) && (awaiting_join || replay_required)
                || awaiting_join
                    && matches!(&request, WireRequest::BlobChunk { .. } | WireRequest::HistoricalReplayManifest { .. })
            {
                node.respond(
                channel,
                WireResponse::Error {
                    code: "HISTORICAL_REPLAY_REQUIRED".into(),
                message: "world requires committed membership and any necessary certified historical replay before live synchronization".into(),
                },
            )?;
                return Ok(());
            }
        }
    }
    match request {
        WireRequest::Ping { nonce } => node.respond(channel, WireResponse::Pong { nonce })?,
        WireRequest::WorldStatus { world_id } => {
            let status = world_status(storage, world_id, identity.peer_id())?;
            node.respond(channel, WireResponse::WorldStatus(status))?;
        }
        WireRequest::HostCapability { world_id } => {
            let recovery_quorum = local_recovery_quorum_without_authority(
                storage,
                world_id,
                identity.peer_id(),
                state.leases,
                state.now,
            )?;
            let capability = host_readiness::local_host_capability(context.paths, storage, world_id, recovery_quorum)?;
            node.respond(channel, WireResponse::HostCapability(capability))?;
        }
        WireRequest::WorldDescriptor { world_id } => {
            let descriptor = storage.load_world_descriptor(world_id).ok();
            node.respond(channel, WireResponse::WorldDescriptor(descriptor))?;
        }
        WireRequest::JoinRequest(request) => {
            let request = *request;
            if application_peer != request.joining_member.peer_id {
                return Err(anyhow!("join request transport identity does not match joining peer"));
            }
            verify_join_request_signature(&request)?;
            verify_invite_signature(&request.invite)?;
            let world = request.world_id;
            let metadata = storage.load_world(world)?;
            if request.invite.genesis.world_id()? != world
                || request.invite.genesis.compatibility_fingerprint != metadata.genesis.compatibility_fingerprint
            {
                return Err(anyhow!("invite does not match local world genesis"));
            }
            let current = storage.load_membership_record(world)?;
            verify_membership_signature(&current)?;
            let epoch = storage.load_epoch_record(world)?;
            verify_signature(
                epoch.authority_peer_id,
                epoch.authority_public_key,
                &epoch.signing_bytes()?,
                &epoch.signature,
            )?;
            if current.authority_peer_id != identity.peer_id() || current.authority_public_key != identity.public_key()
            {
                return Err(anyhow!("only the current local authority may accept a join request"));
            }
            if request.invite.inviter_peer_id != current.authority_peer_id
                || request.invite.inviter_public_key != current.authority_public_key
            {
                return Err(anyhow!("join invite was not issued by the current authority"));
            }
            let descriptor = storage.load_world_descriptor(world)?;
            if descriptor.members != current.members
                || epoch.epoch_number != current.epoch
                || epoch.authority_peer_id != current.authority_peer_id
                || epoch.authority_public_key != current.authority_public_key
            {
                bail!("join requires synchronized signed membership and epoch");
            }
            if current.members.iter().any(|m| m.peer_id == application_peer && m.banned) {
                node.respond(
                    channel,
                    WireResponse::Error {
                        code: "WORLD_ACCESS_DENIED".into(),
                        message: "World access unavailable".into(),
                    },
                )?;
                return Ok(());
            }
            let inviter = descriptor
                .member(request.invite.inviter_peer_id)
                .context("invite signer is not a current world member")?;
            if inviter.banned || inviter.public_key != request.invite.inviter_public_key {
                return Err(anyhow!("invite signer is banned or key does not match current membership"));
            }
            if let Some(member) = descriptor.member(request.joining_member.peer_id) {
                if member.public_key != request.joining_member.public_key || member.banned {
                    return Err(anyhow!("joining peer conflicts with existing membership"));
                }
                node.respond(channel, WireResponse::JoinAccepted { membership_sequence: current.sequence })?;
                push_known_worlds(
                    storage,
                    node,
                    &transport_peer,
                    application_peer,
                    identity.peer_id(),
                    state.outbound,
                )?;
                return Ok(());
            }
            if storage.is_invite_revoked(&request.invite)? {
                warn!(%world, peer = %application_peer, "invite revoked by its issuer");
                node.respond(
                    channel,
                    WireResponse::Error {
                        code: "INVITE_REVOKED".into(),
                        message: "Invitation revoked by issuer".into(),
                    },
                )?;
                return Ok(());
            }
            if crate::invite::validate_invite_expiry(request.invite.expires_unix_ms, unix_millis()?).is_err() {
                node.respond(
                    channel,
                    WireResponse::Error {
                        code: "INVITE_EXPIRED".into(),
                        message: "Invitation expired or invalid lifetime".into(),
                    },
                )?;
                return Ok(());
            }
            if let Some(promise) = load_optional_membership_promise(storage, world)? {
                let proposed_member = promise
                    .proposal
                    .proposed
                    .members
                    .iter()
                    .find(|member| member.peer_id == request.joining_member.peer_id);
                if promise.proposal.previous.record_hash()? == current.record_hash()?
                    && proposed_member == Some(&request.joining_member)
                {
                    let id = node.send_request(
                        &transport_peer,
                        membership_proposal_request(storage, &promise.proposal, application_peer)?,
                    )?;
                    state.outbound.insert(
                        request_key(&id),
                        OutboundContext::MembershipProposal {
                            world,
                            peer: application_peer,
                            proposal_hash: promise.proposal.proposal_hash()?,
                        },
                    );
                    node.respond(
                        channel,
                        WireResponse::JoinAccepted { membership_sequence: promise.proposal.proposed.sequence },
                    )?;
                    return Ok(());
                }
                return Err(anyhow!("another membership transition is already durably prepared"));
            }
            let mut proposed_descriptor = descriptor.clone();
            proposed_descriptor.members.push(request.joining_member.clone());
            proposed_descriptor.normalize();
            let mut next = MembershipRecordV1 {
                protocol_version: current.protocol_version,
                world_id: world,
                epoch: current.epoch,
                sequence: current.sequence.checked_add(1).context("membership sequence counter exhausted")?,
                previous_membership_hash: Some(current.record_hash()?),
                members: proposed_descriptor.members,
                authority_peer_id: identity.peer_id(),
                authority_public_key: identity.public_key(),
                signature: Vec::new(),
            };
            identity.sign_membership(&mut next)?;
            let proposal = MembershipProposalV1 { previous: current, proposed: next };
            validate_membership_proposal_shape(&proposal)?;
            let wire_request = membership_proposal_request(storage, &proposal, application_peer)?;
            let vote = sign_membership_vote(identity, &proposal)?;
            match storage.promise_join_membership_proposal(&proposal, &vote, &request) {
                Ok(MembershipPromiseResult::Accepted | MembershipPromiseResult::Idempotent) => {}
                Ok(MembershipPromiseResult::Rejected) => {
                    return Err(anyhow!("membership proposal conflicts with a durable prepare"))
                }
                Err(error @ (StorageError::InviteRevoked | StorageError::InviteExpired)) => {
                    let code =
                        if matches!(error, StorageError::InviteRevoked) { "INVITE_REVOKED" } else { "INVITE_EXPIRED" };
                    warn!(%world, peer = %application_peer, %error, "fresh join prepare denied");
                    node.respond(channel, WireResponse::Error { code: code.into(), message: error.to_string() })?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
            state.leases.membership_votes.insert((world, identity.peer_id()), vote);
            clear_permit(context.paths, world)?;
            state.leases.permit_heartbeats.remove(&world);
            let id = node.send_request(&transport_peer, wire_request)?;
            state.outbound.insert(
                request_key(&id),
                OutboundContext::MembershipProposal {
                    world,
                    peer: application_peer,
                    proposal_hash: proposal.proposal_hash()?,
                },
            );
            node.respond(channel, WireResponse::JoinAccepted { membership_sequence: proposal.proposed.sequence })?;
        }
        WireRequest::LeaveRequest(request) => {
            let request = *request;
            if application_peer != request.leaving_peer_id {
                return Err(anyhow!("leave request transport identity does not match leaving peer"));
            }
            verify_leave_request_signature(&request)?;
            let current = storage.load_membership_record(request.world_id)?;
            verify_membership_signature(&current)?;
            if current.authority_peer_id != identity.peer_id() || current.authority_public_key != identity.public_key()
            {
                return Err(anyhow!("only the current local authority may accept a leave request"));
            }
            if request.leaving_peer_id == current.authority_peer_id {
                return Err(anyhow!("authority must transfer authority before leaving"));
            }
            if current.record_hash()? != request.membership_hash {
                return Err(anyhow!("leave request references stale membership"));
            }
            let descriptor = storage.load_world_descriptor(request.world_id)?;
            let leaving =
                descriptor.member(request.leaving_peer_id).context("leaving peer is not a current world member")?;
            if leaving.banned || leaving.public_key != request.leaving_public_key {
                return Err(anyhow!("leaving peer key does not match current membership"));
            }
            if let Some(promise) = load_optional_membership_promise(storage, request.world_id)? {
                let absent =
                    promise.proposal.proposed.members.iter().all(|member| member.peer_id != request.leaving_peer_id);
                if promise.proposal.previous.record_hash()? == current.record_hash()? && absent {
                    let id = node.send_request(
                        &transport_peer,
                        WireRequest::MembershipProposal(Box::new(promise.proposal.clone())),
                    )?;
                    state.outbound.insert(
                        request_key(&id),
                        OutboundContext::MembershipProposal {
                            world: request.world_id,
                            peer: application_peer,
                            proposal_hash: promise.proposal.proposal_hash()?,
                        },
                    );
                    node.respond(
                        channel,
                        WireResponse::LeaveAccepted { membership_sequence: promise.proposal.proposed.sequence },
                    )?;
                    return Ok(());
                }
                return Err(anyhow!("another membership transition is already durably prepared"));
            }
            let mut proposed_descriptor = descriptor.clone();
            proposed_descriptor.members.retain(|member| member.peer_id != request.leaving_peer_id);
            proposed_descriptor.normalize();
            let mut next = MembershipRecordV1 {
                protocol_version: current.protocol_version,
                world_id: current.world_id,
                epoch: current.epoch,
                sequence: current.sequence.checked_add(1).context("membership sequence counter exhausted")?,
                previous_membership_hash: Some(current.record_hash()?),
                members: proposed_descriptor.members,
                authority_peer_id: identity.peer_id(),
                authority_public_key: identity.public_key(),
                signature: Vec::new(),
            };
            identity.sign_membership(&mut next)?;
            let proposal = MembershipProposalV1 { previous: current, proposed: next };
            validate_membership_proposal_shape(&proposal)?;
            let vote = sign_membership_vote(identity, &proposal)?;
            match storage.promise_membership_proposal(&proposal, &vote)? {
                MembershipPromiseResult::Accepted | MembershipPromiseResult::Idempotent => {}
                MembershipPromiseResult::Rejected => {
                    return Err(anyhow!("membership proposal conflicts with a durable prepare"))
                }
            }
            state.leases.membership_votes.insert((request.world_id, identity.peer_id()), vote);
            clear_permit(context.paths, request.world_id)?;
            state.leases.permit_heartbeats.remove(&request.world_id);
            let id = node.send_request(&transport_peer, WireRequest::MembershipProposal(Box::new(proposal.clone())))?;
            state.outbound.insert(
                request_key(&id),
                OutboundContext::MembershipProposal {
                    world: request.world_id,
                    peer: application_peer,
                    proposal_hash: proposal.proposal_hash()?,
                },
            );
            node.respond(channel, WireResponse::LeaveAccepted { membership_sequence: proposal.proposed.sequence })?;
        }
        WireRequest::HistoricalReplayNext { world_id, membership_hash, snapshot_number, manifest_hash } => {
            let membership = storage.load_membership_record(world_id)?;
            verify_membership_signature(&membership)?;
            let epoch = storage.load_epoch_record(world_id)?;
            if membership.record_hash()? != membership_hash
                || membership.authority_peer_id != identity.peer_id()
                || membership.authority_public_key != identity.public_key()
                || epoch.authority_peer_id != identity.peer_id()
                || epoch.authority_public_key != identity.public_key()
                || epoch.epoch_number != membership.epoch
                || !membership.members.iter().any(|member| !member.banned && member.peer_id == application_peer)
            {
                bail!("historical checkpoint request no longer matches accepted authority and signed membership");
            }
            if !state.leases.replications.contains_key(&(transport_peer, world_id))
                && !manifest_request_pending(state.outbound, world_id, &transport_peer)
            {
                let manifest = storage.load_snapshot(world_id, snapshot_number)?;
                verify_snapshot_signature(&manifest)?;
                if manifest.manifest_hash()? != manifest_hash || manifest.epoch > epoch.epoch_number {
                    bail!("requested historical checkpoint is not exact canonical history");
                }
                let id = node.send_request(
                    &transport_peer,
                    WireRequest::HistoricalReplayManifest { membership_hash, manifest: Box::new(manifest) },
                )?;
                state.outbound.insert(
                    request_key(&id),
                    OutboundContext::Manifest {
                        world: world_id,
                        transport: transport_peer,
                        snapshot_number,
                        historical_membership: Some(membership_hash),
                    },
                );
            }
            node.respond(channel, WireResponse::HistoricalReplayScheduled)?;
        }
        WireRequest::HistoricalReplayManifest { membership_hash, manifest } => {
            let manifest = *manifest;
            let world = manifest.world_id;
            let manifest_hash = manifest.manifest_hash()?;
            let stale_download = if requires_historical_replay(storage, world)? {
                authorize_historical_manifest(storage, identity, application_peer, membership_hash, &manifest)?;
                None
            } else {
                Some(authorize_stale_manifest(storage, identity, application_peer, membership_hash, &manifest)?)
            };
            // A verified historical negotiation supersedes an ordinary pull
            // only after the independent historical admission gate above.
            state.leases.pulls.cancel(state.outbound, world);
            // A duplicate negotiation may resume partial blob offsets; a
            // conflicting in-flight manifest must never replace the cursor.
            if let Some(prior) = state.pending_manifests.get(&world) {
                if prior != &manifest
                    && state.leases.historical_inbound.get(&world).is_some_and(|pending| {
                        pending.membership_hash == membership_hash && pending.transport == transport_peer
                    })
                {
                    bail!("historical checkpoint overlaps an unfinished negotiation");
                }
            }
            let pins = pin_inbound_manifest(storage, state, &manifest)?;
            let missing = if let Some(download) = &stale_download {
                download
                    .missing_blobs()?
                    .into_iter()
                    .map(|(hash, offset)| BlobResumeV1 { hash, offset })
                    .collect::<Vec<_>>()
            } else {
                let mut missing = Vec::new();
                for descriptor in storage.missing_blobs(&manifest) {
                    if let Some(offset) = storage.resume_historical_blob(world, &descriptor)? {
                        missing.push(BlobResumeV1 { hash: descriptor.hash, offset });
                    }
                }
                missing
            };
            if missing.is_empty() {
                if let Some(download) = &stale_download {
                    download.finalize()?;
                    state.pending_manifests.remove(&world);
                    state.leases.historical_inbound.remove(&world);
                    node.respond(
                        channel,
                        WireResponse::ManifestAccepted { snapshot_number: manifest.snapshot_number, missing },
                    )?;
                    return Ok(());
                }
            }
            if let Some(pins) = pins {
                state.leases.inbound_replication_pins.insert(world, pins);
            }
            state.pending_manifests.insert(world, manifest.clone());
            state.leases.historical_inbound.insert(
                world,
                HistoricalInboundReplica {
                    transport: transport_peer,
                    authority: application_peer,
                    membership_hash,
                    manifest_hash,
                    stale_download,
                },
            );
            node.respond(
                channel,
                WireResponse::ManifestAccepted { snapshot_number: manifest.snapshot_number, missing: missing.clone() },
            )?;
            if missing.is_empty() {
                storage.finalize_replica(&manifest)?;
                state.pending_manifests.remove(&world);
                state.leases.historical_inbound.remove(&world);
            }
        }
        WireRequest::SnapshotManifest(manifest) => {
            authorize_committed_member(storage, manifest.world_id, identity.peer_id())?;

            if state.leases.historical_inbound.contains_key(&manifest.world_id) {
                bail!("ordinary manifest cannot replace an active historical negotiation");
            }
            authorize_manifest(storage, application_peer, &manifest)?;
            let policy = replica_cache::current_policy(storage, manifest.world_id)?;
            if !replica_cache::receive_allowed(policy)? {
                node.respond(channel, cache_paused_response())?;
                return Ok(());
            }
            if state.leases.pulls.active(manifest.world_id) {
                let target = parallel_replication::negotiate(
                    context,
                    node,
                    (transport_peer, application_peer),
                    &manifest,
                    &[],
                    policy,
                    state,
                )?
                .context("active pull negotiation disappeared")?;
                node.respond(channel, WireResponse::ManifestPullAccepted { target })?;
                return Ok(());
            }
            let pins = pin_inbound_manifest(storage, state, &manifest)?;
            let mut missing = Vec::new();
            for descriptor in storage.missing_blobs(&manifest) {
                match storage.resume_historical_blob(manifest.world_id, &descriptor) {
                    Ok(Some(offset)) => missing.push(BlobResumeV1 { hash: descriptor.hash, offset }),
                    Ok(None) => {}
                    Err(ReplicationError::Storage(StorageError::BlobCorrupt(_))) => {
                        // Final verification removed only the corrupt partial.
                        missing.push(BlobResumeV1 { hash: descriptor.hash, offset: 0 });
                    }
                    Err(ReplicationError::Storage(ref error)) if error.is_storage_pressure() => {
                        node.respond(channel, storage_paused_response())?;
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let pull = parallel_replication::negotiate(
                context,
                node,
                (transport_peer, application_peer),
                &manifest,
                &missing,
                policy,
                state,
            )?;
            if policy.requires_controlled_pull() && !missing.is_empty() && pull.is_none() {
                // A remote push cannot enforce a local receive budget before
                // bytes arrive. Never silently fall back under a user limit.
                node.respond(channel, cache_paused_response())?;
                return Ok(());
            }
            if let Some(pins) = pins {
                state.leases.inbound_replication_pins.insert(manifest.world_id, pins);
            }
            state.pending_manifests.insert(manifest.world_id, manifest.clone());
            if let Some(target) = pull {
                node.respond(channel, WireResponse::ManifestPullAccepted { target })?;
                return Ok(());
            }
            node.respond(
                channel,
                WireResponse::ManifestAccepted { snapshot_number: manifest.snapshot_number, missing: missing.clone() },
            )?;
            if missing.is_empty() {
                finalize_and_ack(storage, node, &transport_peer, &manifest)?;
                state.pending_manifests.remove(&manifest.world_id);
            }
        }
        request @ WireRequest::ReplicaBlobRead { .. } => {
            parallel_replication::serve(storage, identity, node, application_peer, request, channel, state)?;
        }
        WireRequest::BlobChunk { world_id, hash, encoding, offset, data, finished } => {
            if state.leases.pulls.active(world_id) {
                bail!("ordinary push cannot overlap receiver-driven replication");
            }
            let manifest =
                state.pending_manifests.get(&world_id).context("blob chunk arrived without a negotiated manifest")?;
            if let Some(pending) = state.leases.historical_inbound.get(&world_id) {
                if pending.transport != transport_peer
                    || pending.authority != application_peer
                    || manifest.manifest_hash()? != pending.manifest_hash
                {
                    bail!("historical chunk does not match the authenticated negotiation");
                }
                if let Some(download) = &pending.stale_download {
                    let descriptor =
                        find_descriptor(manifest, hash).context("blob hash is not referenced by the stale manifest")?;
                    if descriptor.encoding != encoding {
                        bail!("stale replay blob encoding differs from negotiated manifest");
                    }
                    let next_offset = match download.receive_blob_chunk(descriptor, offset, &data, finished) {
                        Ok(offset) => offset,
                        Err(ReplicationError::Storage(StorageError::StoragePressure { .. })) => {
                            node.respond(channel, storage_paused_response())?;
                            return Ok(());
                        }
                        Err(error) => return Err(error.into()),
                    };
                    if finished && download.missing_blobs()?.is_empty() {
                        download.finalize()?;
                        state.leases.historical_inbound.remove(&world_id);
                        state.pending_manifests.remove(&world_id);
                    }
                    node.respond(channel, WireResponse::BlobChunkAccepted { hash, next_offset })?;
                    return Ok(());
                }
            }
            let historical = requires_historical_replay(storage, world_id)?;
            if historical {
                let pending = state
                    .leases
                    .historical_inbound
                    .get(&world_id)
                    .context("historical chunk lacks a verified negotiation")?;
                if pending.transport != transport_peer
                    || pending.authority != application_peer
                    || !first_contact_target_matches(storage, world_id, application_peer, pending.membership_hash)?
                    || manifest.manifest_hash()? != pending.manifest_hash
                {
                    bail!("historical chunk is not bound to the authenticated replay negotiation");
                }
            } else if state.leases.historical_inbound.contains_key(&world_id) {
                bail!("historical chunk arrived after replay publication");
            } else {
                authorize_committed_member(storage, world_id, application_peer)?;
                authorize_committed_member(storage, world_id, identity.peer_id())?;
                authorize_manifest(storage, application_peer, manifest)?;
                let policy = replica_cache::current_policy(storage, world_id)?;
                if !replica_cache::receive_allowed(policy)? || policy.requires_controlled_pull() {
                    // Includes withdrawal or a new rate/window on an old
                    // negotiated push. Retain existing durable partial data.
                    node.respond(channel, cache_paused_response())?;
                    state.pending_manifests.remove(&world_id);
                    return Ok(());
                }
            }
            let descriptor =
                find_descriptor(manifest, hash).context("blob hash is not referenced by negotiated manifest")?;
            if descriptor.encoding != encoding {
                return Err(anyhow!("blob encoding does not match manifest"));
            }
            let next_offset = match storage.receive_blob_chunk(world_id, descriptor, offset, &data, finished) {
                Ok(offset) => offset,
                Err(ReplicationError::Storage(StorageError::StoragePressure { .. })) => {
                    node.respond(channel, storage_paused_response())?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            node.respond(channel, WireResponse::BlobChunkAccepted { hash, next_offset })?;
            if finished && storage.missing_blobs(manifest).is_empty() {
                let manifest = manifest.clone();
                if historical {
                    // Recheck the exact proof after the download and before
                    // publishing the durable checkpoint. No historical ack.
                    let membership_hash = state.leases.historical_inbound[&world_id].membership_hash;
                    authorize_historical_manifest(storage, identity, application_peer, membership_hash, &manifest)?;
                    storage.finalize_replica(&manifest)?;
                    state.leases.historical_inbound.remove(&world_id);
                } else {
                    finalize_and_ack(storage, node, &transport_peer, &manifest)?;
                }
                state.pending_manifests.remove(&world_id);
            }
        }
        WireRequest::MissingBlobs { world_id, snapshot_number, hashes } => {
            authorize_member(storage, world_id, application_peer)?;
            let manifest = storage.load_snapshot(world_id, snapshot_number)?;
            let missing = hashes
                .into_iter()
                .filter_map(|hash| find_descriptor(&manifest, hash))
                .map(|descriptor| BlobResumeV1 { hash: descriptor.hash, offset: 0 })
                .collect();
            node.respond(channel, WireResponse::MissingBlobs(missing))?;
        }
        WireRequest::ReplicaAck(ack) => {
            authorize_member(storage, ack.world_id, application_peer)?;
            if !ack.complete {
                return Err(anyhow!("incomplete replica acknowledgement rejected"));
            }
            let current = storage.latest_snapshot(ack.world_id)?;
            let exact_current = match current.as_ref() {
                Some(manifest) => replica_ack_matches_manifest(&ack, manifest)?,
                None => false,
            };
            // Only a completed replica of the currently signed checkpoint
            // can release transfer staging. An old or unrelated replica ack
            // remains useful for ordinary replication diagnostics but never
            // counts as proof of the final transfer barrier.
            if exact_current {
                state.leases.transfer_replica_acks.insert((ack.world_id, application_peer), ack.manifest_hash);
                // A historical receipt survives a disconnect for display,
                // but the separate transfer gate is still cleared on disconnect.
                state.leases.last_checkpoint_ack.insert(ack.world_id, (application_peer, ack.clone(), state.now));
            }
            // A newly admitted peer may have replicated the original epoch
            // base while the host has already made newer saves. Its exact
            // base receipt can trigger signed epoch delivery but must never
            // count as replication of the current transfer boundary.
            let bootstrap_base =
                if ack.snapshot_number == 1 { genesis_bootstrap_base(storage, ack.world_id)? } else { None };
            let exact_genesis = match bootstrap_base.as_ref() {
                Some((_, base)) => replica_ack_matches_manifest(&ack, base)?,
                None => false,
            };
            if exact_current || exact_genesis {
                if let Some(epoch) = load_optional_epoch_record(storage, ack.world_id)? {
                    let generation =
                        AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token };
                    let current_is_base = exact_current
                        && current.as_ref().is_some_and(|manifest| manifest.state_root == epoch.base_state_hash);
                    let genesis_is_base =
                        exact_genesis && bootstrap_base.as_ref().is_some_and(|(accepted, _)| *accepted == epoch);
                    if epoch.mode != EpochMode::Recovery
                        && epoch.authority_peer_id == identity.peer_id()
                        && epoch.authority_public_key == identity.public_key()
                        && (current_is_base || genesis_is_base)
                        && state.leases.epoch_acks.get(&(ack.world_id, application_peer)) != Some(&generation)
                        && !epoch_request_pending(state.outbound, ack.world_id, application_peer, generation)
                    {
                        let id = node.send_request(&transport_peer, WireRequest::Epoch(epoch))?;
                        state.outbound.insert(
                            request_key(&id),
                            OutboundContext::Epoch { world: ack.world_id, peer: application_peer, generation },
                        );
                    }
                }
            }
            info!(peer = %application_peer, world = %ack.world_id, snapshot = ack.snapshot_number, "replica verified snapshot");
            node.respond(channel, WireResponse::ReplicaAckAccepted)?;
        }
        request @ (WireRequest::MembershipProposal(_) | WireRequest::JoinMembershipProposal(_)) => {
            let proposal = match request {
                WireRequest::MembershipProposal(proposal) => *proposal,
                WireRequest::JoinMembershipProposal(proof) => {
                    let proposal = proof.pending_membership.clone().context("missing join membership proposal")?;
                    accept_join_history(storage, identity, application_peer, &proof, &proposal, false)?;
                    proposal
                }
                _ => unreachable!("matched membership proposal variants"),
            };
            if application_peer != proposal.proposed.authority_peer_id {
                return Err(anyhow!("membership proposal sender is not its signed authority"));
            }
            verify_membership_signature(&proposal.previous)?;
            verify_membership_signature(&proposal.proposed)?;
            validate_membership_proposal_shape(&proposal)?;
            validate_membership_proposal_for_local(storage, identity, &proposal)?;
            let vote = sign_membership_vote(identity, &proposal)?;
            let durable_vote = match storage.promise_membership_proposal(&proposal, &vote)? {
                MembershipPromiseResult::Accepted => vote,
                MembershipPromiseResult::Idempotent => {
                    storage.load_membership_promise(proposal.proposed.world_id)?.vote
                }
                MembershipPromiseResult::Rejected => {
                    return Err(anyhow!("membership proposal conflicts with this peer's durable prepare"))
                }
            };
            clear_permit(context.paths, proposal.proposed.world_id)?;
            state.leases.permit_heartbeats.remove(&proposal.proposed.world_id);
            node.respond(channel, WireResponse::MembershipVote(Box::new(durable_vote)))?;
        }
        request @ (WireRequest::MembershipCommit(_) | WireRequest::JoinMembershipCommit(_)) => {
            let certificate = match request {
                WireRequest::MembershipCommit(certificate) => *certificate,
                WireRequest::JoinMembershipCommit(proof) => {
                    let certificate =
                        proof.membership_certificates.last().cloned().context("missing join membership certificate")?;
                    accept_join_history(storage, identity, application_peer, &proof, &certificate.proposal, true)?;
                    certificate
                }
                _ => unreachable!("matched membership commit variants"),
            };
            let world = certificate.proposal.proposed.world_id;
            if application_peer != certificate.proposal.proposed.authority_peer_id {
                return Err(anyhow!("membership commit sender is not its signed authority"));
            }
            validate_membership_certificate_for_local(storage, identity, &certificate)?;
            storage.save_membership_certificate(&certificate)?;
            apply_membership_certificate(storage, &certificate)?;
            clear_permit(context.paths, world)?;
            state.leases.permit_heartbeats.remove(&world);
            state.leases.membership_votes.retain(|(vote_world, _), _| *vote_world != world);
            node.respond(
                channel,
                WireResponse::MembershipCommitAccepted { sequence: certificate.proposal.proposed.sequence },
            )?;
        }
        WireRequest::Membership(record) => {
            verify_membership_signature(&record)?;
            authorize_member(storage, record.world_id, record.authority_peer_id)?;
            if let Some(epoch) = load_optional_epoch_record(storage, record.world_id)? {
                if record.epoch > epoch.epoch_number {
                    return Err(anyhow!("membership cannot advance before its authority epoch is accepted"));
                }
                if record.epoch == epoch.epoch_number
                    && (record.authority_peer_id != epoch.authority_peer_id
                        || record.authority_public_key != epoch.authority_public_key)
                {
                    return Err(anyhow!("membership authority does not match the accepted epoch"));
                }
            }
            if let Ok(current) = storage.load_membership_record(record.world_id) {
                if record == current {
                    node.respond(channel, WireResponse::MembershipAccepted { sequence: record.sequence })?;
                    return Ok(());
                }
                if record.members != current.members {
                    return Err(anyhow!("membership voter-set changes require a joint membership certificate"));
                }
                if record.previous_membership_hash != Some(current.record_hash()?)
                    || record.sequence
                        != current.sequence.checked_add(1).context("membership sequence counter exhausted")?
                {
                    return Err(anyhow!("same-voter membership record must directly extend the committed membership"));
                }
                if record.epoch < current.epoch {
                    return Err(anyhow!("stale membership record rejected"));
                }
            } else if record.sequence != 1 || record.previous_membership_hash.is_some() {
                return Err(anyhow!("non-genesis membership requires a joint membership certificate"));
            }
            let mut descriptor = storage.load_world_descriptor(record.world_id)?;
            descriptor.members = record.members.clone();
            descriptor.normalize();
            storage.save_membership_record(&record)?;
            storage.save_world_descriptor(&descriptor)?;
            clear_satisfied_pending_membership(storage, &descriptor)?;
            node.respond(channel, WireResponse::MembershipAccepted { sequence: record.sequence })?;
        }
        WireRequest::WorldConfig(config) => {
            let config = *config;
            verify_world_config_signature(&config)?;
            let metadata = storage.load_world(config.world_id)?;
            let descriptor = storage.load_world_descriptor(config.world_id)?;
            let fingerprint = config.compatibility_fingerprint()?;
            if fingerprint != metadata.genesis.compatibility_fingerprint
                || fingerprint != descriptor.compatibility_fingerprint
            {
                return Err(anyhow!("world config compatibility fingerprint does not match canonical genesis"));
            }
            authorize_member(storage, config.world_id, application_peer)?;
            authorize_member(storage, config.world_id, config.authority_peer_id)?;
            if application_peer != config.authority_peer_id {
                return Err(anyhow!("world config must be sent by its signed authority"));
            }
            authorize_world_config_current_authority(storage, application_peer, &config)?;
            storage.save_world_config(&config)?;
            node.respond(channel, WireResponse::WorldConfigAccepted { sequence: config.sequence })?;
        }
        WireRequest::SoloBranch(branch) => {
            let branch = *branch;
            verify_solo_branch_signature(&branch)?;
            authorize_member(storage, branch.world_id, application_peer)?;
            authorize_member(storage, branch.world_id, branch.authority_peer_id)?;
            if application_peer != branch.authority_peer_id {
                return Err(anyhow!("solo branch must be sent by its signed authority"));
            }
            if let Ok(local) = storage.load_solo_branch(branch.world_id) {
                match reconcile_solo_history(&local, &branch)? {
                    SoloReconciliation::Equivalent | SoloReconciliation::KeepLocal => {}
                    SoloReconciliation::AdoptRemote => storage.save_solo_branch(&branch)?,
                    SoloReconciliation::Conflict => {
                        storage.preserve_solo_conflict(&local)?;
                        storage.preserve_solo_conflict(&branch)?;
                        node.respond(
                            channel,
                            WireResponse::Error {
                                code: "SOLO_HISTORY_CONFLICT".into(),
                                message: "independently advanced solo histories were preserved; manual resolution is required".into(),
                            },
                        )?;
                        return Ok(());
                    }
                }
            } else {
                storage.save_solo_branch(&branch)?;
            }
            node.respond(channel, WireResponse::SoloBranchAccepted)?;
        }
        WireRequest::RecoveryBallot(ballot) => {
            let ballot = *ballot;
            ensure_no_competing_authority_during_transfer(storage, ballot.world_id, None)?;
            ensure_no_membership_prepare(storage, ballot.world_id)?;
            if application_peer != ballot.candidate_peer_id {
                return Err(anyhow!("recovery ballot sender is not the signed candidate"));
            }
            verify_recovery_ballot_signature(&ballot)?;
            let descriptor = storage.load_world_descriptor(ballot.world_id)?;
            let candidate =
                descriptor.member(ballot.candidate_peer_id).context("recovery candidate is not a member")?;
            if candidate.banned || !candidate.authority_eligible || candidate.public_key != ballot.candidate_public_key
            {
                return Err(anyhow!(
                    "recovery candidate is not authority eligible or its key does not match membership"
                ));
            }
            let current = storage.load_epoch_record(ballot.world_id)?;
            let expected_generation =
                AuthorityGeneration { epoch: current.epoch_number, fencing_token: current.fencing_token }
                    .checked_next()
                    .context("accepted authority generation is exhausted")?;
            if ballot.base_epoch != current.epoch_number
                || ballot.base_fencing_token != current.fencing_token
                || ballot.target_epoch != expected_generation.epoch
                || ballot.target_fencing_token != expected_generation.fencing_token
            {
                return Err(anyhow!("recovery ballot does not target the next accepted generation"));
            }
            let latest =
                storage.latest_snapshot(ballot.world_id)?.context("recovery ballot has no canonical base snapshot")?;
            storage.verify_snapshot(&latest)?;
            verify_snapshot_signature(&latest)?;
            if latest.manifest_hash()? != ballot.base_snapshot_hash || latest.state_root != ballot.base_state_hash {
                return Err(anyhow!("recovery ballot canonical base does not match the latest verified snapshot"));
            }
            let wake = match launch_guard::load_sleep_record_fail_closed(storage, ballot.world_id)? {
                Some(record) => {
                    validate_sleep_recovery_base(&record, &current, &latest)?;
                    true
                }
                None => false,
            };
            if !wake && state.leases.authenticated_peers.values().any(|peer| *peer == current.authority_peer_id) {
                return Err(anyhow!("cannot vote for recovery while the accepted authority is connected"));
            }
            let generation = AuthorityGeneration { epoch: current.epoch_number, fencing_token: current.fencing_token };
            if !wake && !recovery_window_open(state.leases, ballot.world_id, generation, state.now) {
                return Err(anyhow!("cannot vote for recovery before the accepted authority lease expires"));
            }
            let observed_status = state
                .leases
                .peer_status
                .get(&(ballot.world_id, ballot.candidate_peer_id))
                .filter(|observed| state.now.saturating_duration_since(observed.observed_at) <= STATUS_FRESHNESS)
                .context("recovery candidate is missing fresh authenticated canonical status")?;
            if observed_status.status.world_id != ballot.world_id
                || observed_status.status.epoch != ballot.base_epoch
                || observed_status.status.sequence != latest.sequence
                || observed_status.status.latest_snapshot != Some(ballot.base_snapshot_hash)
                || observed_status.status.state_hash != Some(ballot.base_state_hash)
                || observed_status.status.compatibility_fingerprint != descriptor.compatibility_fingerprint
            {
                return Err(anyhow!("recovery candidate status does not match the exact canonical base"));
            }
            if !observed_host_candidate_ready(
                state.leases,
                ballot.world_id,
                ballot.candidate_peer_id,
                descriptor.compatibility_fingerprint,
                state.now,
            ) {
                return Err(anyhow!("recovery candidate lacks fresh runtime, mod, and conflict-free host capability"));
            }
            let membership = storage.load_membership_record(ballot.world_id)?;
            verify_membership_signature(&membership)?;
            if membership.record_hash()? != ballot.membership_hash {
                return Err(anyhow!("recovery ballot membership hash is stale"));
            }
            let mut vote = RecoveryVoteV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: ballot.world_id,
                ballot_hash: ballot.ballot_hash()?,
                base_epoch: ballot.base_epoch,
                target_epoch: ballot.target_epoch,
                round: ballot.round,
                candidate_peer_id: ballot.candidate_peer_id,
                voter_peer_id: identity.peer_id(),
                voter_public_key: identity.public_key(),
                signature: Vec::new(),
            };
            sign_recovery_vote(identity, &mut vote)?;
            match storage.promise_recovery_ballot_at(&current, &ballot, &vote)? {
                RecoveryPromiseResult::Accepted => node.respond(channel, WireResponse::RecoveryVote(Box::new(vote)))?,
                RecoveryPromiseResult::Idempotent => {
                    let durable = storage.load_recovery_promise(ballot.world_id)?;
                    node.respond(channel, WireResponse::RecoveryVote(Box::new(durable.vote)))?;
                }
                RecoveryPromiseResult::Rejected { highest_round } => node.respond(
                    channel,
                    WireResponse::RecoveryRejected {
                        highest_round,
                        reason: "durable recovery promise rejects stale or conflicting ballot".into(),
                    },
                )?,
            }
        }
        WireRequest::RecoveryEpoch { record, certificate } => {
            let certificate = *certificate;
            ensure_no_competing_authority_during_transfer(storage, record.world_id, None)?;
            ensure_no_membership_prepare(storage, record.world_id)?;
            let current = load_optional_epoch_record(storage, record.world_id)?
                .context("certified recovery requires an accepted predecessor")?;
            {
                if record == current {
                    // A late replica may already have the promoted head
                    // and later joint admission certificates. A retry of
                    // the exact durable proof must never clear a current
                    // sleep or newer fence. Finish only predecessor cleanup.
                    validate_accepted_recovery_replay(storage, application_peer, &record, &certificate)?;
                    if storage.clear_adopted_recovery_promise_at(&record, &certificate, identity)? {
                        info!(epoch = record.epoch_number, "RECOVERY_PROMISE_ADOPTED_FROM_CERTIFICATE");
                    }
                    finish_recovery_retry_sleep_cleanup(storage, &record, &certificate)?;
                    node.respond(
                        channel,
                        WireResponse::EpochAccepted { epoch: record.epoch_number, fencing_token: record.fencing_token },
                    )?;
                    return Ok(());
                }
                let expected_generation =
                    AuthorityGeneration { epoch: current.epoch_number, fencing_token: current.fencing_token }
                        .checked_next()
                        .context("accepted authority generation is exhausted")?;
                if record.epoch_number != expected_generation.epoch
                    || record.fencing_token != expected_generation.fencing_token
                    || record.previous_epoch_hash != Some(epoch_record_hash(&current)?)
                {
                    return Err(anyhow!("certified recovery epoch does not directly extend the accepted epoch"));
                }
            }
            validate_recovery_epoch(storage, application_peer, &record, &certificate)?;
            storage.publish_recovery_epoch_at(&current, &record, &certificate, identity, false)?;
            finish_recovery_retry_sleep_cleanup(storage, &record, &certificate)?;
            clear_world_wake_request(context.paths, record.world_id)?;
            if storage.clear_adopted_recovery_promise_at(&record, &certificate, identity)? {
                info!(epoch = record.epoch_number, "RECOVERY_PROMISE_ADOPTED_FROM_CERTIFICATE");
            }
            state.leases.inbound_leases.remove(&record.world_id);
            node.respond(
                channel,
                WireResponse::EpochAccepted { epoch: record.epoch_number, fencing_token: record.fencing_token },
            )?;
        }
        WireRequest::Epoch(record) => {
            ensure_no_competing_authority_during_transfer(storage, record.world_id, Some(&record))?;
            ensure_no_membership_prepare(storage, record.world_id)?;
            if record.mode == EpochMode::Recovery {
                return Err(anyhow!("recovery epoch requires a durable quorum certificate"));
            }
            authorize_epoch(storage, application_peer, &record)?;
            let current = load_optional_epoch_record(storage, record.world_id)?;
            if let Some(current) = current.as_ref() {
                if &record == current {
                    node.respond(
                        channel,
                        WireResponse::EpochAccepted { epoch: record.epoch_number, fencing_token: record.fencing_token },
                    )?;
                    return Ok(());
                }
                let expected_generation =
                    AuthorityGeneration { epoch: current.epoch_number, fencing_token: current.fencing_token }
                        .checked_next()
                        .context("accepted authority generation is exhausted")?;
                if record.epoch_number != expected_generation.epoch
                    || record.fencing_token != expected_generation.fencing_token
                    || record.previous_epoch_hash != Some(epoch_record_hash(current)?)
                {
                    return Err(anyhow!("epoch and fencing token must advance exactly once from the accepted epoch"));
                }
                validate_non_recovery_epoch_transition(storage, current, &record)?;
            } else if let Some(latest) = storage.latest_snapshot(record.world_id)? {
                if record.epoch_number < latest.epoch || record.fencing_token == 0 {
                    return Err(anyhow!("epoch record is older than the local canonical snapshot"));
                }
            }
            storage.publish_non_recovery_epoch_at(current.as_ref(), &record)?;
            storage.clear_sleep_record(record.world_id)?;
            node.respond(
                channel,
                WireResponse::EpochAccepted { epoch: record.epoch_number, fencing_token: record.fencing_token },
            )?;
        }
        WireRequest::AuthorityTransfer(transfer) => {
            ensure_no_membership_prepare(storage, transfer.world_id)?;
            verify_transfer_signature(&transfer)?;
            authorize_member(storage, transfer.world_id, transfer.signer_peer_id)?;
            authorize_transfer_delivery(&transfer, application_peer)?;
            // Lost acknowledgements are common across reconnects. Exact
            // signed replays of the durable phase are safe to acknowledge,
            // but still require the current canonical base and membership.
            if let Ok(previous) = storage.load_transfer_record(transfer.world_id) {
                if previous == transfer {
                    validate_transfer_shape_without_progression(storage, &transfer)?;
                    node.respond(channel, WireResponse::TransferAccepted)?;
                    return Ok(());
                }
            }
            validate_transfer(storage, &transfer)?;
            storage.save_transfer_record(&transfer)?;
            node.respond(channel, WireResponse::TransferAccepted)?;
        }
        WireRequest::LeaseGrant(lease) => {
            ensure_no_competing_authority_during_transfer(storage, lease.world_id, None)?;
            ensure_no_membership_prepare(storage, lease.world_id)?;
            verify_lease_signature(&lease)?;
            if application_peer != lease.authority_peer_id {
                return Err(anyhow!("lease sender is not the signed authority"));
            }
            authorize_committed_member(storage, lease.world_id, lease.authority_peer_id)?;
            let membership = storage.load_membership_record(lease.world_id)?;
            let descriptor = storage.load_world_descriptor(lease.world_id)?;
            let member = descriptor.member(lease.authority_peer_id).context("lease authority is not a member")?;
            if !member.authority_eligible || member.banned || member.public_key != lease.authority_public_key {
                return Err(anyhow!("lease authority is not eligible or key does not match membership"));
            }
            if lease.lease_duration_ms != AUTHORITY_LEASE_DURATION_MS {
                return Err(anyhow!("lease duration does not match the authority policy"));
            }
            let epoch = storage.load_epoch_record(lease.world_id)?;
            let current_generation =
                AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token };
            let received_generation = AuthorityGeneration { epoch: lease.epoch, fencing_token: lease.fencing_token };
            if received_generation != current_generation {
                return Err(anyhow!("future authority generations require a recovery ballot, not a lease reservation"));
            }
            if lease.authority_peer_id != epoch.authority_peer_id
                || lease.authority_public_key != epoch.authority_public_key
            {
                return Err(anyhow!("lease does not match the accepted authority epoch"));
            }
            let mut response_channel = Some(channel);
            let result =
                storage.with_current_lease_acceptance(&epoch, &membership, &descriptor, identity, || -> Result<()> {
                    let expires_at = Instant::now() + Duration::from_millis(lease.lease_duration_ms);
                    state
                        .leases
                        .inbound_leases
                        .insert(lease.world_id, InboundLease { generation: current_generation, expires_at });
                    state.leases.recovery_not_before.insert(lease.world_id, expires_at + RECOVERY_SETTLE_DELAY);
                    node.respond(
                        response_channel.take().expect("lease acknowledgement channel is consumed once"),
                        WireResponse::LeaseAccepted { epoch: lease.epoch, fencing_token: lease.fencing_token },
                    )?;
                    Ok(())
                });
            if let Err(error) = result {
                // A failed precondition does not extend or shorten an old
                // lease. Do not send a second response if enqueueing failed.
                let Some(channel) = response_channel else { return Err(error) };
                tracing::debug!(world = %lease.world_id, %error, "durable lease state rejected acknowledgement");
                node.respond(
                    channel,
                    WireResponse::Error {
                        code: "LEASE_RECOVERY_FENCED".into(),
                        message: "Durable recovery or authority state prevents authority lease renewal".into(),
                    },
                )?;
            }
        }
        WireRequest::Sleep(record) => {
            ensure_no_competing_authority_during_transfer(storage, record.world_id, None)?;
            ensure_no_membership_prepare(storage, record.world_id)?;
            if application_peer != record.authority_peer_id {
                return Err(anyhow!("sleep sender is not the signed authority"));
            }
            verify_sleep_record_signature(&record)?;
            authorize_member(storage, record.world_id, record.authority_peer_id)?;
            let descriptor = storage.load_world_descriptor(record.world_id)?;
            let member = descriptor.member(record.authority_peer_id).context("sleep authority is not a member")?;
            if member.public_key != record.authority_public_key || !member.authority_eligible || member.banned {
                return Err(anyhow!("sleep authority is not eligible or key does not match membership"));
            }
            let epoch = storage.load_epoch_record(record.world_id)?;
            if record.epoch != epoch.epoch_number
                || record.fencing_token != epoch.fencing_token
                || record.authority_peer_id != epoch.authority_peer_id
            {
                return Err(anyhow!("sleep record does not match the accepted authority generation"));
            }
            let latest =
                storage.latest_snapshot(record.world_id)?.context("cannot sleep a world without a snapshot")?;
            if latest.manifest_hash()? != record.latest_snapshot_hash {
                return Err(anyhow!("sleep record does not reference the exact latest snapshot"));
            }
            storage.save_sleep_record(&record)?;
            node.respond(
                channel,
                WireResponse::SleepAccepted { epoch: record.epoch, fencing_token: record.fencing_token },
            )?;
        }
        WireRequest::DiscoveryFreshnessVote(challenge) => {
            let challenge = *challenge;
            let now = unix_millis()?;
            let nonces = &mut state.leases.live_quorum_vote_nonces;
            nonces.retain(|_, until| *until > now);
            let replay_key = (challenge.world_id, application_peer, challenge.nonce);
            let vote = if nonces.contains_key(&replay_key) || nonces.len() >= MAX_IN_MEMORY_LIVE_QUORUM_VOTES {
                None
            } else {
                match sign_local_live_quorum_vote(storage, identity, application_peer, &challenge, now) {
                    Ok(Some(vote)) => {
                        nonces.insert(replay_key, challenge.expires_unix_ms);
                        Some(Box::new(vote))
                    }
                    Ok(None) => None,
                    Err(error) => {
                        tracing::debug!(world = %challenge.world_id, %error, "canonical live quorum vote refused");
                        None
                    }
                }
            };
            node.respond(channel, WireResponse::DiscoveryFreshnessVote(vote))?;
        }
        WireRequest::HostFabricChallenge { .. } => {
            // This synchronous request dispatcher must NEVER block the
            // SwarmNode event loop waiting for a Fabric IPC challenge.
            // Until the bounded asynchronous supervisor path owns this RPC,
            // explicit absence of a signed proof is the only safe response.
            node.respond(channel, WireResponse::HostFabricAttestation(None))?;
        }
        WireRequest::HistoricalReplayProof { .. } => {
            // The bounded asynchronous worker exclusively serves this RPC.
            node.respond(channel, WireResponse::HistoricalReplayProof(None))?;
        }
        WireRequest::HistoricalReplayOffer { .. } => {
            // No live admission. Only the bounded verification worker can
            // pin an offer; this generic receipt is deliberately opaque.
            node.respond(channel, WireResponse::HistoricalReplayScheduled)?;
        }
        WireRequest::DiscoveryPublic { .. }
        | WireRequest::DiscoveryResolve { .. }
        | WireRequest::FriendPresence { .. }
        | WireRequest::DiscoveryFreshnessContext { .. } => {
            node.respond(
                channel,
                WireResponse::Error {
                    code: "DISCOVERY_ENDPOINT_REQUIRED".into(),
                    message: "discovery requests are handled by the discovery service".into(),
                },
            )?;
        }
        WireRequest::Hello(_) | WireRequest::HelloChallenge { .. } | WireRequest::HelloProof(_) => {
            return Err(anyhow!("application handshake requests are handled by the network authentication layer"));
        }
    }
    Ok(())
}

fn handle_response(
    handler: &HandlerContext<'_>,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    context: Option<OutboundContext>,
    response: WireResponse,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
) -> Result<()> {
    let storage = handler.storage;
    let now = Instant::now();
    match (context, response) {
        (Some(OutboundContext::Join { world, peer, invite_hash, nonce }), WireResponse::Error { code, .. }) => {
            if runtime.authenticated_peers.get(transport_peer) == Some(&peer)
                && node.application_peer(transport_peer) == Some(peer)
            {
                let reason = match code.as_str() {
                    "INVITE_REVOKED" => Some(JoinDenialReason::Revoked),
                    "INVITE_EXPIRED" => Some(JoinDenialReason::Expired),
                    _ => None,
                };
                if let Some(reason) = reason {
                    if let Err(error) = storage.record_pending_join_denial(world, peer, invite_hash, nonce, reason) {
                        warn!(%world, %error, "could not record authenticated invite denial");
                    }
                }
            }
        }
        (
            Some(OutboundContext::Manifest { world, transport, snapshot_number, historical_membership: None }),
            WireResponse::Error { code, message },
        ) if code == "CACHE_PAUSED" => {
            if transport == *transport_peer && private_replication_recipient(storage, node, transport_peer, world) {
                if let Some(peer) = node.application_peer(transport_peer) {
                    let hash = storage.load_snapshot(world, snapshot_number)?.manifest_hash()?;
                    let entry = runtime
                        .transfer_manifest_requests
                        .entry((world, peer))
                        .or_insert((hash, now + CACHE_MANIFEST_RETRY));
                    if entry.0 == hash {
                        entry.1 = now + CACHE_MANIFEST_RETRY;
                    }
                }
                warn!(%world, %code, %message, "receiver cache paused; retrying signed manifest after backoff");
            }
        }
        (
            Some(OutboundContext::Manifest { world, transport, snapshot_number, historical_membership }),
            WireResponse::ManifestPullAccepted { target },
        ) => {
            if historical_membership.is_some()
                || transport != *transport_peer
                || target.world_id != world
                || target.snapshot_number != snapshot_number
                || !node.application_supports(transport_peer, swarm_network::REPLICA_PULL_CAPABILITY)
                || !private_replication_recipient(storage, node, transport_peer, world)
                || storage.load_membership_record(world)?.record_hash()? != target.membership_hash
                || storage.load_epoch_record(world)?.record_hash()? != target.epoch_hash
                || storage.load_snapshot(world, snapshot_number)?.manifest_hash()? != target.manifest_hash
            {
                bail!("invalid receiver-driven replica negotiation");
            }
            // No bytes and no ACK claimed here. Only verified completion
            // can trigger the existing ReplicaAck handling path.
            runtime.replications.remove(&(*transport_peer, world));
        }
        (
            Some(OutboundContext::Manifest { world, transport, snapshot_number, historical_membership }),
            WireResponse::ManifestAccepted { snapshot_number: accepted, missing },
        ) => {
            if accepted != snapshot_number || transport != *transport_peer {
                return Err(anyhow!("manifest response snapshot number mismatch"));
            }
            if !private_replication_recipient(storage, node, transport_peer, world) {
                runtime.replications.remove(&(*transport_peer, world));
                return Ok(());
            }
            if let Some(membership_hash) = historical_membership {
                if !historical_send_is_authorized(storage, node, transport_peer, world, membership_hash) {
                    return Ok(());
                }
            }
            let manifest = storage.load_snapshot(world, snapshot_number)?;
            for resume in &missing {
                let descriptor = find_descriptor(&manifest, resume.hash)
                    .context("peer requested blob not referenced by manifest")?;
                if resume.offset > descriptor.encoded_size {
                    return Err(anyhow!("peer requested blob resume offset beyond encoded size"));
                }
            }

            let key = (*transport_peer, world);
            if missing.is_empty() {
                runtime.replications.remove(&key);
            } else {
                runtime.replications.insert(
                    key,
                    ReplicationState {
                        snapshot_number,
                        historical_membership,
                        pending: missing.into(),
                        in_flight: false,
                        retry_at: None,
                        last_sent_at: None,
                        paced: false,
                    },
                );
                if node.game_traffic_active() {
                    runtime.replications.get_mut(&key).expect("replication state exists").retry_at = Some(now);
                } else {
                    send_next_replication_chunk(handler, node, transport_peer, world, outbound, runtime, now)?;
                }
            }
        }
        (
            Some(OutboundContext::BlobChunk { world, snapshot_number, hash, next_offset, finished }),
            WireResponse::BlobChunkAccepted { hash: accepted_hash, next_offset: accepted_offset },
        ) => {
            let key = (*transport_peer, world);
            if accepted_hash != hash || accepted_offset != next_offset {
                runtime.replications.remove(&key);
                return Err(anyhow!("blob chunk acknowledgement does not match the in-flight chunk"));
            }

            let Some(replication) = runtime.replications.get_mut(&key) else {
                return Ok(());
            };
            if replication.snapshot_number != snapshot_number {
                runtime.replications.remove(&key);
                return Err(anyhow!("blob chunk acknowledgement references a superseded snapshot"));
            }
            let Some(resume) = replication.pending.front_mut() else {
                runtime.replications.remove(&key);
                return Err(anyhow!("blob chunk acknowledgement arrived without pending replication state"));
            };
            if resume.hash != hash || accepted_offset <= resume.offset {
                runtime.replications.remove(&key);
                return Err(anyhow!("blob chunk acknowledgement does not advance the negotiated blob"));
            }

            replication.in_flight = false;
            let sent_at = replication.last_sent_at;
            let paced = replication.paced;
            replication.retry_at = None;
            if finished {
                replication.pending.pop_front();
            } else {
                resume.offset = accepted_offset;
            }
            if let Some(sent) = sent_at {
                runtime.replication_pacer.acknowledge(now.saturating_duration_since(sent), paced);
            }
            if node.game_traffic_active() {
                runtime.replications.get_mut(&key).expect("replication state exists").retry_at = Some(now);
            } else {
                send_next_replication_chunk(handler, node, transport_peer, world, outbound, runtime, now)?;
            }
        }
        (Some(OutboundContext::BlobChunk { world, snapshot_number, .. }), WireResponse::Error { code, message })
            if matches!(code.as_str(), "RATE_LIMITED" | "STORAGE_PAUSED") =>
        {
            let key = (*transport_peer, world);
            if let Some(replication) =
                runtime.replications.get_mut(&key).filter(|replication| replication.snapshot_number == snapshot_number)
            {
                replication.in_flight = false;
                replication.retry_at = Some(now + REPLICATION_RATE_LIMIT_BACKOFF);
                warn!(
                    transport = %transport_peer,
                    %world,
                    snapshot = snapshot_number,
                    %message,
                    %code,
                    "replication paused; retaining exact chunk for bounded retry"
                );
            }
        }
        (Some(OutboundContext::BlobChunk { world, snapshot_number, .. }), WireResponse::Error { code, message }) => {
            runtime.replications.remove(&(*transport_peer, world));
            warn!(
                transport = %transport_peer,
                %world,
                snapshot = snapshot_number,
                %code,
                %message,
                "replication chunk rejected; transfer will renegotiate on the next manifest push"
            );
        }
        (
            Some(OutboundContext::Lease { world, peer, generation, membership_hash, sent_at }),
            WireResponse::LeaseAccepted { epoch, fencing_token },
        ) => {
            validate_generation_response(generation, epoch, fencing_token, "lease")?;
            if runtime.authenticated_peers.get(transport_peer) != Some(&peer)
                || node.application_peer(transport_peer) != Some(peer)
                || authorize_committed_member(storage, world, peer).is_err()
            {
                if runtime.lease_acks.get(&(world, peer)).is_some_and(|ack| {
                    ack.generation == generation && ack.membership_hash == membership_hash && ack.sent_at <= sent_at
                }) {
                    runtime.lease_acks.remove(&(world, peer));
                }
                return Ok(());
            }
            let ack = LeaseAck { generation, membership_hash, sent_at };
            if !ack.fresh_for(generation, membership_hash, Instant::now()) {
                // Do not turn an old response into a new five-second lease.
                // A newer independent acknowledgement, if any, is untouched.
                return Ok(());
            }
            let accepted = storage.load_epoch_record(world)?;
            if accepted.authority_peer_id != handler.identity.peer_id()
                || accepted.authority_public_key != handler.identity.public_key()
                || (accepted.epoch_number, accepted.fencing_token) != (generation.epoch, generation.fencing_token)
                || ensure_recovery_allows_lease(storage, &accepted).is_err()
                || storage.load_membership_record(world)?.record_hash()? != membership_hash
            {
                return Ok(());
            }
            if runtime.lease_acks.get(&(world, peer)).is_some_and(|previous| {
                previous.generation == generation
                    && previous.membership_hash == membership_hash
                    && previous.sent_at > sent_at
            }) {
                return Ok(());
            }
            runtime.lease_acks.insert((world, peer), ack);
            if let Ok(epoch_record) = storage.load_epoch_record(world) {
                if epoch_record.mode != EpochMode::Solo
                    && epoch_record.epoch_number == generation.epoch
                    && epoch_record.fencing_token == generation.fencing_token
                    && runtime.authenticated_peers.get(transport_peer) == Some(&peer)
                    && !runtime.canonical_payload_sent.get(&(world, peer)).is_some_and(|(sent_generation, when)| {
                        *sent_generation == generation && now.saturating_duration_since(*when) < Duration::from_secs(5)
                    })
                {
                    runtime.canonical_payload_sent.insert((world, peer), (generation, now));
                    // A lease acknowledgement proves the recipient accepted
                    // this exact epoch. Retry its canonical metadata after
                    // packet loss, rather than sending recovery metadata once.
                    if let Ok(membership) = storage.load_membership_record(world) {
                        if membership.epoch == generation.epoch
                            && membership.authority_peer_id == epoch_record.authority_peer_id
                        {
                            node.send_request(transport_peer, WireRequest::Membership(membership))?;
                        }
                    }
                    if let Ok(config) = storage.load_world_config(world) {
                        if config.authority_peer_id == epoch_record.authority_peer_id {
                            node.send_request(transport_peer, WireRequest::WorldConfig(Box::new(config)))?;
                        }
                    }
                    // A recipient must receive a direct canonical extension,
                    // never the newest manifest blindly if it missed a save.
                    if !runtime.replications.contains_key(&(*transport_peer, world))
                        && !manifest_request_pending(outbound, world, transport_peer)
                    {
                        if let Some(observed) = runtime.peer_status.get(&(world, peer)) {
                            if observed.status.epoch == generation.epoch
                                && now.saturating_duration_since(observed.observed_at) < STATUS_FRESHNESS
                            {
                                let parent = observed.status.latest_snapshot;
                                let next_sequence = observed.status.sequence.checked_add(1);
                                let next = storage.list_snapshots(world)?.into_iter().find(|manifest| {
                                    manifest.epoch == generation.epoch
                                        && Some(manifest.sequence) == next_sequence
                                        && manifest.previous_snapshot_hash == parent
                                });
                                if let Some(manifest) = next {
                                    verify_snapshot_signature(&manifest)?;
                                    if !runtime.transfer_manifest_requests.get(&(world, peer)).is_some_and(
                                        |(hash, sent)| {
                                            manifest.manifest_hash().is_ok_and(|value| *hash == value) && now < *sent
                                        },
                                    ) {
                                        let hash = manifest.manifest_hash()?;
                                        let id = node.send_request(
                                            transport_peer,
                                            WireRequest::SnapshotManifest(manifest.clone()),
                                        )?;
                                        outbound.insert(
                                            request_key(&id),
                                            OutboundContext::Manifest {
                                                world,
                                                transport: *transport_peer,
                                                snapshot_number: manifest.snapshot_number,
                                                historical_membership: None,
                                            },
                                        );
                                        runtime
                                            .transfer_manifest_requests
                                            .insert((world, peer), (hash, now + TRANSFER_MANIFEST_RETRY));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        (
            Some(OutboundContext::Lease { world, peer, generation, membership_hash, sent_at }),
            WireResponse::Error { code, message },
        ) => {
            if runtime.authenticated_peers.get(transport_peer) == Some(&peer)
                && node.application_peer(transport_peer) == Some(peer)
                && runtime.lease_acks.get(&(world, peer)).is_some_and(|ack| {
                    ack.generation == generation && ack.membership_hash == membership_hash && ack.sent_at <= sent_at
                })
            {
                runtime.lease_acks.remove(&(world, peer));
            }
            warn!(%world, %peer, %code, %message, "peer rejected authority lease");
        }
        (Some(OutboundContext::RecoveryBallot { world, peer, ballot_hash }), WireResponse::RecoveryVote(vote)) => {
            if runtime.authenticated_peers.get(transport_peer) != Some(&peer)
                || node.application_peer(transport_peer) != Some(peer)
            {
                return Ok(());
            }
            let vote = *vote;
            let Some(ballot) = runtime.recovery_ballots.get(&world) else {
                return Ok(());
            };
            if ballot.ballot_hash()? != ballot_hash {
                return Ok(());
            }
            verify_recovery_vote_signature(&vote)?;
            if !vote.matches_ballot(ballot)? || vote.voter_peer_id != peer {
                return Err(anyhow!("recovery vote does not match the active ballot or authenticated peer"));
            }
            runtime.recovery_votes.insert((world, peer), vote);
        }
        (
            Some(OutboundContext::RecoveryBallot { world, peer, ballot_hash }),
            WireResponse::RecoveryRejected { highest_round, reason },
        ) => {
            if runtime.authenticated_peers.get(transport_peer) != Some(&peer)
                || node.application_peer(transport_peer) != Some(peer)
            {
                return Ok(());
            }
            if !runtime
                .recovery_ballots
                .get(&world)
                .is_some_and(|ballot| ballot.ballot_hash().ok() == Some(ballot_hash))
            {
                return Ok(());
            }
            warn!(%world, %peer, %highest_round, %reason, "RECOVERY_BALLOT_ABSTENTION");
            // Even a genuine higher-round promise for another candidate
            // cannot erase this ballot or invalidate other signed votes.
            discard_recovery_vote_for_request(runtime, world, peer, ballot_hash);
        }
        (
            Some(OutboundContext::MembershipProposal { world, peer, proposal_hash }),
            WireResponse::MembershipVote(vote),
        ) => {
            let vote = *vote;
            verify_membership_vote_signature(&vote)?;
            let Some(promise) = load_optional_membership_promise(storage, world)? else {
                // A certificate may have committed and cleared the durable prepare
                // while this response was in flight. Late votes are then stale, not fatal.
                return Ok(());
            };
            if promise.proposal.proposal_hash()? != proposal_hash
                || !vote.matches_proposal(&promise.proposal)?
                || vote.voter_peer_id != peer
            {
                return Err(anyhow!("membership vote does not match the active proposal or authenticated peer"));
            }
            runtime.membership_votes.insert((world, peer), vote);
        }
        (
            Some(OutboundContext::MembershipCommit { world, peer, sequence }),
            WireResponse::MembershipCommitAccepted { sequence: accepted },
        ) => {
            if accepted != sequence {
                return Err(anyhow!("membership commit acknowledgement sequence mismatch"));
            }
            let descriptor = storage.load_world_descriptor(world)?;
            if descriptor.member(peer).is_some_and(|member| !member.banned) {
                push_committed_world_payload(storage, node, transport_peer, peer, world, outbound, false)?;
            }
            info!(world = %world, peer = %peer, sequence, "peer acknowledged committed membership configuration");
        }
        (
            Some(OutboundContext::Epoch { world, peer, generation }),
            WireResponse::EpochAccepted { epoch, fencing_token },
        ) => {
            validate_generation_response(generation, epoch, fencing_token, "epoch")?;
            if runtime.authenticated_peers.get(transport_peer) != Some(&peer)
                || node.application_peer(transport_peer) != Some(peer)
            {
                return Ok(());
            }
            runtime.epoch_acks.insert((world, peer), generation);
            // The base might have been accepted during a sleep/transfer
            // boundary, where no live leases are renewed. Start the next
            // direct extension using only the fresh observed routing hint.
            if generation.epoch == crate::world_genesis::GENESIS_EPOCH {
                if let Some(status) = runtime
                    .peer_status
                    .get(&(world, peer))
                    .filter(|observed| now.saturating_duration_since(observed.observed_at) < STATUS_FRESHNESS)
                    .map(|observed| observed.status.clone())
                {
                    if let Err(error) =
                        drive_genesis_catchup(handler, node, transport_peer, peer, &status, outbound, runtime)
                    {
                        warn!(%world, %peer, %error, "signed genesis continuation deferred");
                    }
                }
            }
        }
        (Some(OutboundContext::Transfer { peer, record }), WireResponse::TransferAccepted) => {
            if runtime.authenticated_peers.get(transport_peer).copied() != Some(peer) {
                return Err(anyhow!("transfer acknowledgement came from a different authenticated member"));
            }
            if !transfer_delivered(&runtime.transfer_acks, peer, &record) {
                if runtime.transfer_acks.len() >= MAX_REMEMBERED_TRANSFER_ACKS {
                    runtime.transfer_acks.remove(0);
                }
                runtime.transfer_acks.push(TransferDeliveryAck { peer, record });
            }
        }
        (Some(OutboundContext::Sleep { peer, record }), WireResponse::SleepAccepted { epoch, fencing_token }) => {
            if runtime.authenticated_peers.get(transport_peer) != Some(&peer)
                || record.epoch != epoch
                || record.fencing_token != fencing_token
                || !matches!(launch_guard::load_sleep_record_fail_closed(storage, record.world_id), Ok(Some(current)) if current == record)
            {
                return Err(anyhow!("sleep acknowledgement is stale or not from its authenticated recipient"));
            }
            runtime.sleep_acks.insert((record.world_id, peer), record);
        }
        (Some(OutboundContext::Status { world, peer }), WireResponse::WorldStatus(Some(status))) => {
            if status.world_id != world {
                return Err(anyhow!("world status response references the wrong world"));
            }
            if runtime.authenticated_peers.get(transport_peer) != Some(&peer)
                || node.application_peer(transport_peer) != Some(peer)
            {
                return Ok(());
            }
            if let Err(error) = drive_genesis_catchup(handler, node, transport_peer, peer, &status, outbound, runtime) {
                warn!(%world, %peer, %error, "signed genesis catch-up deferred");
            }
            runtime.peer_status.insert((world, peer), ObservedStatus { status, observed_at: now });
        }
        (Some(OutboundContext::Status { world, peer }), WireResponse::WorldStatus(None)) => {
            runtime.peer_status.remove(&(world, peer));
        }
        (Some(OutboundContext::HostCapability { world, peer }), WireResponse::HostCapability(Some(capability))) => {
            if capability.world_id != world {
                return Err(anyhow!("host-capability response references the wrong world"));
            }
            runtime.peer_capability.insert((world, peer), ObservedCapability { capability, observed_at: now });
        }
        (Some(OutboundContext::HostCapability { world, peer }), WireResponse::HostCapability(None)) => {
            runtime.peer_capability.remove(&(world, peer));
        }
        (_, WireResponse::Error { code, message }) => warn!(%code, %message, "peer rejected request"),
        _ => {}
    }
    Ok(())
}

fn sign_membership_vote(identity: &PeerIdentity, proposal: &MembershipProposalV1) -> Result<MembershipVoteV1> {
    let mut vote = membership_vote_for(proposal, identity.peer_id(), identity.public_key())?;
    vote.signature = identity.sign(&vote.signing_bytes()?);
    Ok(vote)
}

fn verify_membership_vote_signature(vote: &MembershipVoteV1) -> Result<()> {
    verify_signature(vote.voter_peer_id, vote.voter_public_key, &vote.signing_bytes()?, &vote.signature)?;
    Ok(())
}

fn load_optional_membership_promise(storage: &Storage, world: WorldId) -> Result<Option<DurableMembershipPromiseV1>> {
    match storage.load_membership_promise(world) {
        Ok(promise) => Ok(Some(promise)),
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn ensure_no_membership_prepare(storage: &Storage, world: WorldId) -> Result<()> {
    if load_optional_membership_promise(storage, world)?.is_some() {
        return Err(anyhow!("authority/recovery transition is fenced by a durable membership prepare"));
    }
    Ok(())
}

fn proposal_member(proposal: &MembershipProposalV1, peer: PeerId) -> Option<&swarm_protocol::WorldMemberV1> {
    proposal
        .previous
        .members
        .iter()
        .chain(proposal.proposed.members.iter())
        .find(|member| member.peer_id == peer && !member.banned)
}

fn membership_history_proof(
    storage: &Storage,
    current: MembershipRecordV1,
    pending: Option<MembershipProposalV1>,
) -> Result<DiscoveryMembershipProofV1> {
    let world = current.world_id;
    let proof = DiscoveryMembershipProofV1 {
        protocol_version: PROTOCOL_VERSION,
        world_id: world,
        genesis: storage.load_world(world)?.genesis,
        initial_membership: storage.load_genesis_membership(world)?,
        membership_certificates: storage
            .load_membership_certificate_chain(world)?
            .into_iter()
            .filter(|certificate| certificate.proposal.proposed.sequence <= current.sequence)
            .collect(),
        current_membership: current,
        pending_membership: pending,
    };
    swarm_cli::live_authority::verify_genesis_anchored_membership(&proof)?;
    Ok(proof)
}

fn membership_proposal_request(
    storage: &Storage,
    proposal: &MembershipProposalV1,
    peer: PeerId,
) -> Result<WireRequest> {
    if proposal.previous.members.iter().any(|member| member.peer_id == peer && !member.banned) {
        return Ok(WireRequest::MembershipProposal(Box::new(proposal.clone())));
    }
    let request = WireRequest::JoinMembershipProposal(Box::new(membership_history_proof(
        storage,
        proposal.previous.clone(),
        Some(proposal.clone()),
    )?));
    request.validate_limits()?;
    Ok(request)
}

fn membership_commit_request(
    storage: &Storage,
    certificate: &MembershipCertificateV1,
    peer: PeerId,
) -> Result<WireRequest> {
    if certificate.proposal.previous.members.iter().any(|member| member.peer_id == peer && !member.banned) {
        return Ok(WireRequest::MembershipCommit(Box::new(certificate.clone())));
    }
    let proof = membership_history_proof(storage, certificate.proposal.proposed.clone(), None)?;
    if proof.membership_certificates.last() != Some(certificate) {
        bail!("join certificate does not match the archived canonical history");
    }
    let request = WireRequest::JoinMembershipCommit(Box::new(proof));
    request.validate_limits()?;
    Ok(request)
}

fn validate_pending_join_for_proposal(
    storage: &Storage,
    identity: &PeerIdentity,
    proposal: &MembershipProposalV1,
) -> Result<()> {
    let world = proposal.proposed.world_id;
    let join = storage.load_pending_join(world).context("new member has no locally staged signed invitation")?;
    verify_join_request_signature(&join)?;
    verify_invite_signature(&join.invite)?;
    crate::invite::validate_invite_expiry(join.invite.expires_unix_ms, unix_millis()?)?;
    if join.invite.genesis != storage.load_world(world)?.genesis
        || join.joining_member.peer_id != identity.peer_id()
        || join.joining_member.public_key != identity.public_key()
        || join.joining_member.banned
        || proposal.previous.members.iter().any(|member| member.peer_id == identity.peer_id())
        || proposal.proposed.members.iter().find(|m| m.peer_id == identity.peer_id()) != Some(&join.joining_member)
        || join.invite.inviter_peer_id != proposal.previous.authority_peer_id
        || join.invite.inviter_public_key != proposal.previous.authority_public_key
    {
        bail!("membership proposal does not match the locally staged join");
    }
    Ok(())
}

/// Accept historical evidence ONLY from the authenticated inviter for this
/// exact locally pending membership. Archiving cannot grant voting or game
/// access. The ordinary durable promise and joint-certificate gate follows.
fn accept_join_history(
    storage: &Storage,
    identity: &PeerIdentity,
    sender: PeerId,
    proof: &DiscoveryMembershipProofV1,
    proposal: &MembershipProposalV1,
    committed: bool,
) -> Result<()> {
    if sender != proposal.proposed.authority_peer_id
        || proof.world_id != proposal.proposed.world_id
        || proof.genesis != storage.load_world(proof.world_id)?.genesis
        || (committed && (proof.current_membership != proposal.proposed || proof.pending_membership.is_some()))
        || (!committed
            && (proof.current_membership != proposal.previous || proof.pending_membership.as_ref() != Some(proposal)))
    {
        bail!("join history is not bound to the exact authenticated proposal");
    }
    swarm_cli::live_authority::verify_genesis_anchored_membership(proof)?;
    match storage.load_membership_record(proof.world_id) {
        Ok(current) => {
            // Exact committed replay is idempotent; it cannot replace local
            // signed history or silently adopt a different voter set.
            verify_membership_signature(&current)?;
            if !committed || current != proposal.proposed || membership_history_proof(storage, current, None)? != *proof
            {
                bail!("first-contact proof conflicts with already committed membership");
            }
            Ok(())
        }
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            validate_pending_join_for_proposal(storage, identity, proposal)?;
            if let Some(promise) = load_optional_membership_promise(storage, proof.world_id)? {
                if promise.proposal != *proposal {
                    bail!("join history conflicts with a durable membership prepare");
                }
            }
            storage.archive_join_membership_history(proof)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn validate_membership_proposal_for_local(
    storage: &Storage,
    identity: &PeerIdentity,
    proposal: &MembershipProposalV1,
) -> Result<()> {
    let world = proposal.proposed.world_id;
    let local_member = proposal_member(proposal, identity.peer_id())
        .context("local peer is not an active voter in either membership configuration")?;
    if local_member.public_key != identity.public_key() {
        bail!("local peer key does not match the membership proposal");
    }
    match storage.load_membership_record(world) {
        Ok(current) => {
            verify_membership_signature(&current)?;
            if current.record_hash()? != proposal.previous.record_hash()? {
                bail!("membership proposal does not extend the locally committed configuration");
            }
        }
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            validate_pending_join_for_proposal(storage, identity, proposal)?;
            // An isolated signed proposal is not sufficient first contact.
            // Reconstruct and verify the entire archived genesis lineage.
            membership_history_proof(storage, proposal.previous.clone(), Some(proposal.clone()))?;
            if storage.load_membership_by_hash(world, proposal.previous.record_hash()?)? != proposal.previous {
                bail!("join predecessor is not durably archived");
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn validate_membership_certificate_signatures(certificate: &MembershipCertificateV1) -> Result<()> {
    verify_membership_signature(&certificate.proposal.previous)?;
    verify_membership_signature(&certificate.proposal.proposed)?;
    validate_membership_certificate_shape(certificate)?;
    for vote in &certificate.votes {
        verify_membership_vote_signature(vote)?;
    }
    Ok(())
}

fn validate_membership_certificate_for_local(
    storage: &Storage,
    identity: &PeerIdentity,
    certificate: &MembershipCertificateV1,
) -> Result<()> {
    validate_membership_certificate_signatures(certificate)?;
    let proposal = &certificate.proposal;
    let world = proposal.proposed.world_id;
    match storage.load_membership_record(world) {
        Ok(current) => {
            verify_membership_signature(&current)?;
            if current != proposal.proposed && current.record_hash()? != proposal.previous.record_hash()? {
                bail!("membership certificate does not extend the locally committed configuration");
            }
        }
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            validate_membership_proposal_for_local(storage, identity, proposal)?;
        }
        Err(error) => return Err(error.into()),
    }
    if let Some(promise) = load_optional_membership_promise(storage, world)? {
        if promise.proposal.proposal_hash()? != proposal.proposal_hash()? {
            return Err(anyhow!("membership certificate conflicts with this peer's durable prepare"));
        }
    }
    Ok(())
}

fn clear_satisfied_pending_membership(storage: &Storage, descriptor: &WorldDescriptorV1) -> Result<()> {
    if let Ok(join) = storage.load_pending_join(descriptor.world_id) {
        if descriptor
            .member(join.joining_member.peer_id)
            .is_some_and(|m| m.public_key == join.joining_member.public_key && !m.banned)
        {
            storage.complete_pending_join(descriptor.world_id)?;
        }
    }
    if let Ok(leave) = storage.load_pending_leave(descriptor.world_id) {
        if descriptor.member(leave.leaving_peer_id).is_none() {
            storage.clear_pending_leave(descriptor.world_id)?;
        }
    }
    Ok(())
}

fn apply_membership_certificate(storage: &Storage, certificate: &MembershipCertificateV1) -> Result<()> {
    validate_membership_certificate_signatures(certificate)?;
    let proposal = &certificate.proposal;
    let world = proposal.proposed.world_id;
    if let Ok(current) = storage.load_membership_record(world) {
        if current != proposal.proposed && current.record_hash()? != proposal.previous.record_hash()? {
            return Err(anyhow!("cannot apply membership certificate over an unrelated committed configuration"));
        }
    } else {
        let join = storage
            .load_pending_join(world)
            .context("cannot bootstrap non-genesis membership without a pending join")?;
        if proposal.proposed.members.iter().find(|m| m.peer_id == join.joining_member.peer_id)
            != Some(&join.joining_member)
        {
            return Err(anyhow!("membership certificate does not contain the locally pending join"));
        }
    }
    let mut descriptor = storage.load_world_descriptor(world)?;
    descriptor.members = proposal.proposed.members.clone();
    descriptor.normalize();
    storage.save_membership_record(&proposal.proposed)?;
    storage.save_world_descriptor(&descriptor)?;
    let _ = storage.clear_membership_promise_after_commit(world, proposal.proposed.record_hash()?)?;
    clear_satisfied_pending_membership(storage, &descriptor)?;
    Ok(())
}

fn recover_committed_membership(storage: &Storage, identity: &PeerIdentity, world: WorldId) -> Result<()> {
    let Ok(certificate) = storage.load_membership_certificate(world) else {
        return Ok(());
    };
    if let Ok(current) = storage.load_membership_record(world) {
        verify_membership_signature(&current)?;
        if current == certificate.proposal.proposed {
            // Recover an interruption between the canonical membership write
            // and its descriptor/pending-intent cleanup. Never rewrite a newer generation.
            let descriptor = storage.load_world_descriptor(world)?;
            if descriptor.members != current.members {
                // A newer durable prepare is not a conflict with the
                // already committed predecessor. Repair only the descriptor
                // bound to the current signed record, leaving that prepare intact.
                validate_membership_certificate_signatures(&certificate)?;
                let mut repaired = descriptor;
                repaired.members = current.members.clone();
                repaired.normalize();
                storage.save_world_descriptor(&repaired)?;
            }
            let _ = storage.clear_membership_promise_after_commit(world, current.record_hash()?)?;
            clear_satisfied_pending_membership(storage, &storage.load_world_descriptor(world)?)?;
            return Ok(());
        }
        if (current.epoch, current.sequence)
            > (certificate.proposal.proposed.epoch, certificate.proposal.proposed.sequence)
        {
            // Membership certificates are durable historical evidence. A later same-world
            // membership generation (for example recovery authority promotion) supersedes
            // this certificate and must not be rolled back on every daemon tick.
            return Ok(());
        }
    }
    validate_membership_certificate_for_local(storage, identity, &certificate)?;
    apply_membership_certificate(storage, &certificate)
}

fn membership_proposal_request_pending(
    outbound: &HashMap<String, OutboundContext>,
    world: WorldId,
    peer: PeerId,
    proposal_hash: Hash32,
) -> bool {
    outbound.values().any(|context| {
        matches!(context,
        OutboundContext::MembershipProposal { world: w, peer: p, proposal_hash: h }
        if *w == world && *p == peer && *h == proposal_hash)
    })
}

fn maintain_membership_transition(
    storage: &Storage,
    identity: &PeerIdentity,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    promise: &DurableMembershipPromiseV1,
) -> Result<()> {
    let proposal = &promise.proposal;
    let world = proposal.proposed.world_id;
    if proposal.proposed.authority_peer_id != identity.peer_id()
        || proposal.proposed.authority_public_key != identity.public_key()
    {
        return Ok(());
    }
    let current = storage.load_membership_record(world)?;
    if current == proposal.proposed {
        let _ = storage.clear_membership_promise_after_commit(world, current.record_hash()?)?;
        return Ok(());
    }
    if current.record_hash()? != proposal.previous.record_hash()? {
        return Err(anyhow!("durable membership proposal no longer extends the committed membership"));
    }
    verify_membership_vote_signature(&promise.vote)?;
    runtime.membership_votes.insert((world, identity.peer_id()), promise.vote.clone());
    let proposal_hash = proposal.proposal_hash()?;
    let mut sent = HashSet::new();
    for member in proposal.previous.members.iter().chain(proposal.proposed.members.iter()) {
        if member.banned || member.peer_id == identity.peer_id() || !sent.insert(member.peer_id) {
            continue;
        }
        let Some((transport_peer, _)) =
            runtime.authenticated_peers.iter().find(|(_, application_peer)| **application_peer == member.peer_id)
        else {
            continue;
        };
        if membership_proposal_request_pending(outbound, world, member.peer_id, proposal_hash) {
            continue;
        }
        let request = membership_proposal_request(storage, proposal, member.peer_id)?;
        let id = node.send_request(transport_peer, request)?;
        outbound.insert(
            request_key(&id),
            OutboundContext::MembershipProposal { world, peer: member.peer_id, proposal_hash },
        );
    }
    let votes = runtime
        .membership_votes
        .iter()
        .filter_map(|((w, _), vote)| {
            (*w == world && vote.matches_proposal(proposal).ok() == Some(true)).then_some(vote.clone())
        })
        .collect::<Vec<_>>();
    let certificate = MembershipCertificateV1 { proposal: proposal.clone(), votes };
    match validate_membership_certificate_shape(&certificate) {
        Ok(()) => {}
        Err(
            MembershipConsensusError::OldQuorumUnavailable { .. }
            | MembershipConsensusError::NewQuorumUnavailable { .. },
        ) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    for vote in &certificate.votes {
        verify_membership_vote_signature(vote)?;
    }
    storage.save_membership_certificate(&certificate)?;
    apply_membership_certificate(storage, &certificate)?;
    runtime.membership_votes.retain(|(w, _), _| *w != world);
    let mut notified = HashSet::new();
    for member in certificate.proposal.previous.members.iter().chain(certificate.proposal.proposed.members.iter()) {
        if member.peer_id == identity.peer_id() || !notified.insert(member.peer_id) {
            continue;
        }
        let Some((transport_peer, _)) =
            runtime.authenticated_peers.iter().find(|(_, application_peer)| **application_peer == member.peer_id)
        else {
            continue;
        };
        let request = membership_commit_request(storage, &certificate, member.peer_id)?;
        let id = node.send_request(transport_peer, request)?;
        outbound.insert(
            request_key(&id),
            OutboundContext::MembershipCommit {
                world,
                peer: member.peer_id,
                sequence: certificate.proposal.proposed.sequence,
            },
        );
    }
    info!(world=%world, sequence=certificate.proposal.proposed.sequence, "joint membership configuration committed");
    Ok(())
}

fn validate_generation_response(
    generation: AuthorityGeneration,
    epoch: u64,
    fencing_token: u64,
    kind: &str,
) -> Result<()> {
    if epoch != generation.epoch || fencing_token != generation.fencing_token {
        return Err(anyhow!("{kind} acknowledgement generation mismatch"));
    }
    Ok(())
}

fn authorize_world_config_current_authority(
    storage: &Storage,
    sender: PeerId,
    config: &swarm_protocol::WorldConfigV1,
) -> Result<()> {
    if sender != config.authority_peer_id {
        return Err(anyhow!("world config sender does not match its signed authority"));
    }
    if let Some(epoch) = load_optional_epoch_record(storage, config.world_id)? {
        if config.authority_peer_id != epoch.authority_peer_id
            || config.authority_public_key != epoch.authority_public_key
        {
            return Err(anyhow!("world config is not signed by the current accepted authority"));
        }
    } else {
        let membership = storage.load_membership_record(config.world_id)?;
        verify_membership_signature(&membership)?;
        if config.authority_peer_id != membership.authority_peer_id
            || config.authority_public_key != membership.authority_public_key
        {
            return Err(anyhow!("world config is not signed by the bootstrap authority"));
        }
    }
    Ok(())
}

fn authorize_manifest(storage: &Storage, sender: PeerId, manifest: &SnapshotManifestV1) -> Result<()> {
    storage.load_world(manifest.world_id)?;
    authorize_member(storage, manifest.world_id, sender)?;
    let descriptor = storage.load_world_descriptor(manifest.world_id)?;
    let authority = descriptor
        .member(manifest.authority_peer_id)
        .context("snapshot authority is not an authorized world member")?;
    if authority.banned || !authority.authority_eligible || authority.public_key != manifest.authority_public_key {
        return Err(anyhow!("snapshot authority is not eligible or public key does not match membership"));
    }
    verify_snapshot_signature(manifest)?;
    storage.validate_replica_history(manifest)?;
    if let Some(epoch) = load_optional_epoch_record(storage, manifest.world_id)? {
        if manifest.epoch != epoch.epoch_number
            || manifest.authority_peer_id != epoch.authority_peer_id
            || manifest.authority_public_key != epoch.authority_public_key
        {
            return Err(anyhow!("snapshot does not belong to the accepted authority epoch"));
        }
    }
    Ok(())
}

fn validate_accepted_recovery_replay(
    storage: &Storage,
    sender: PeerId,
    record: &EpochRecordV1,
    certificate: &RecoveryCertificateV1,
) -> Result<()> {
    let world = record.world_id;
    if record.mode != EpochMode::Recovery
        || sender != record.authority_peer_id
        || storage.load_epoch_record(world)? != *record
        || storage.load_recovery_certificate(world)? != *certificate
    {
        bail!("recovery replay does not match the exact accepted durable proof");
    }
    let descriptor = storage.load_world_descriptor(world)?;
    let authority = authorized_descriptor_member(&descriptor, sender)?;
    if !authority.authority_eligible || authority.public_key != record.authority_public_key {
        bail!("recovery replay authority is no longer an eligible canonical member");
    }
    let membership = storage.load_membership_record(world)?;
    if membership.epoch == record.epoch_number {
        // Re-verify the original ballot and the full certified membership
        // chain, including any admissions after the recovery promotion.
        swarm_cli::live_authority::verify_playable_epoch(storage, record)?;
    } else {
        // An acknowledgement lost immediately after epoch publication can
        // still be retried at the unchanged original recovery boundary.
        validate_recovery_epoch(storage, sender, record, certificate)?;
    }
    Ok(())
}

fn finish_recovery_retry_sleep_cleanup(
    storage: &Storage,
    record: &EpochRecordV1,
    certificate: &RecoveryCertificateV1,
) -> Result<bool> {
    let Some(sleep) = launch_guard::load_sleep_record_fail_closed(storage, record.world_id)? else {
        return Ok(false);
    };
    let ballot = &certificate.ballot;
    if sleep.epoch != ballot.base_epoch || sleep.fencing_token != ballot.base_fencing_token {
        return Ok(false);
    }
    let predecessor = storage
        .load_epoch_by_hash(record.world_id, record.previous_epoch_hash.context("recovery predecessor missing")?)?;
    verify_signature(
        predecessor.authority_peer_id,
        predecessor.authority_public_key,
        &predecessor.signing_bytes()?,
        &predecessor.signature,
    )?;
    if predecessor.epoch_number != ballot.base_epoch || predecessor.fencing_token != ballot.base_fencing_token {
        bail!("recovery predecessor does not match certified sleep generation");
    }
    let boundary = storage
        .list_snapshots(record.world_id)?
        .into_iter()
        .find(|manifest| manifest.manifest_hash().is_ok_and(|hash| hash == ballot.base_snapshot_hash))
        .context("certified recovery sleep checkpoint is unavailable")?;
    verify_snapshot_signature(&boundary)?;
    validate_sleep_recovery_base(&sleep, &predecessor, &boundary)?;
    Ok(storage.clear_sleep_record_if_exact(record, &sleep)?)
}

fn validate_recovery_epoch(
    storage: &Storage,
    sender: PeerId,
    record: &EpochRecordV1,
    certificate: &RecoveryCertificateV1,
) -> Result<()> {
    if record.mode != EpochMode::Recovery {
        return Err(anyhow!("recovery certificate attached to a non-recovery epoch"));
    }
    authorize_epoch(storage, sender, record)?;
    let ballot = &certificate.ballot;
    verify_recovery_ballot_signature(ballot)?;
    if ballot.world_id != record.world_id
        || sender != ballot.candidate_peer_id
        || record.authority_peer_id != ballot.candidate_peer_id
        || record.authority_public_key != ballot.candidate_public_key
        || record.epoch_number != ballot.target_epoch
        || record.fencing_token != ballot.target_fencing_token
        || record.base_state_hash != ballot.base_state_hash
    {
        return Err(anyhow!("recovery epoch does not match its signed ballot"));
    }
    let predecessor = storage.load_epoch_by_hash(
        record.world_id,
        record.previous_epoch_hash.context("recovery epoch has no signed predecessor")?,
    )?;
    verify_signature(
        predecessor.authority_peer_id,
        predecessor.authority_public_key,
        &predecessor.signing_bytes()?,
        &predecessor.signature,
    )?;
    if predecessor.epoch_number != ballot.base_epoch || predecessor.fencing_token != ballot.base_fencing_token {
        bail!("recovery certificate does not extend its signed predecessor");
    }
    let latest = storage.latest_snapshot(record.world_id)?.context("recovery epoch has no canonical base snapshot")?;
    storage.verify_snapshot(&latest)?;
    verify_snapshot_signature(&latest)?;
    if latest.manifest_hash()? != ballot.base_snapshot_hash || latest.state_root != ballot.base_state_hash {
        return Err(anyhow!("recovery certificate canonical base does not match local verified history"));
    }
    let membership = storage.load_membership_record(record.world_id)?;
    verify_membership_signature(&membership)?;
    if membership.members != storage.load_world_descriptor(record.world_id)?.members {
        bail!("recovery certificate membership differs from the accepted descriptor");
    }
    validate_recovery_voters(certificate, &membership)
}

fn validate_recovery_voters(certificate: &RecoveryCertificateV1, membership: &MembershipRecordV1) -> Result<()> {
    let ballot = &certificate.ballot;
    if membership.world_id != ballot.world_id
        || membership.epoch != ballot.base_epoch
        || membership.record_hash()? != ballot.membership_hash
        || !membership.members.iter().any(|member| {
            !member.banned
                && member.authority_eligible
                && member.peer_id == ballot.candidate_peer_id
                && member.public_key == ballot.candidate_public_key
        })
    {
        bail!("recovery certificate does not match the signed canonical voter set");
    }
    let canonical_members =
        membership.members.iter().filter(|member| !member.banned).map(|member| member.peer_id).collect::<Vec<_>>();
    validate_recovery_certificate_shape(certificate, &canonical_members)?;
    let mut seen = HashSet::new();
    for vote in &certificate.votes {
        verify_recovery_vote_signature(vote)?;
        if !seen.insert(vote.voter_peer_id)
            || !membership.members.iter().any(|member| {
                !member.banned && member.peer_id == vote.voter_peer_id && member.public_key == vote.voter_public_key
            })
        {
            bail!("recovery certificate contains a duplicate or noncanonical voter");
        }
    }
    Ok(())
}

fn validate_non_recovery_epoch_transition(
    storage: &Storage,
    current: &EpochRecordV1,
    next: &EpochRecordV1,
) -> Result<()> {
    if next.mode == EpochMode::Recovery {
        return Err(anyhow!("recovery transition requires a quorum certificate"));
    }
    if next.authority_peer_id == current.authority_peer_id {
        if next.authority_public_key != current.authority_public_key {
            return Err(anyhow!("same authority peer cannot change its canonical public key"));
        }
        if next.mode == EpochMode::Solo {
            if !solo_mode_allowed(storage, next.world_id)? {
                return Err(anyhow!("solo advancement is disabled by the signed world configuration"));
            }
            let descriptor = storage.load_world_descriptor(next.world_id)?;
            let member_count = descriptor.members.iter().filter(|member| !member.banned).count();
            if member_count > 1 {
                return Err(anyhow!(
                    "multi-member worlds cannot enter writable solo mode without a committed clean relinquishment"
                ));
            }
        }
        return Ok(());
    }

    let transfer = storage
        .load_transfer_record(next.world_id)
        .context("authority change requires a persisted authority transfer")?;
    if transfer.phase != TransferPhase::Committed
        || transfer.from_peer_id != current.authority_peer_id
        || transfer.to_peer_id != next.authority_peer_id
        || transfer.next_epoch != next.epoch_number
        || transfer.next_fencing_token != next.fencing_token
    {
        return Err(anyhow!("epoch authority change does not match the committed transfer"));
    }
    Ok(())
}

fn authorize_epoch(storage: &Storage, sender: PeerId, record: &EpochRecordV1) -> Result<()> {
    record.validate_semantics()?;
    authorize_member(storage, record.world_id, sender)?;
    authorize_member(storage, record.world_id, record.authority_peer_id)?;
    let descriptor = storage.load_world_descriptor(record.world_id)?;
    let authority = descriptor.member(record.authority_peer_id).context("epoch authority is not a member")?;
    if authority.banned || !authority.authority_eligible || authority.public_key != record.authority_public_key {
        return Err(anyhow!("epoch authority is not eligible or key does not match membership"));
    }
    verify_signature(
        record.authority_peer_id,
        record.authority_public_key,
        &record.signing_bytes()?,
        &record.signature,
    )?;
    let latest = storage
        .latest_snapshot(record.world_id)?
        .context("cannot accept an authority epoch without a base snapshot")?;
    if latest.state_root != record.base_state_hash {
        return Err(anyhow!("epoch base state hash does not match the latest verified snapshot"));
    }
    Ok(())
}

fn validate_transfer(storage: &Storage, transfer: &swarm_protocol::AuthorityTransferV1) -> Result<()> {
    validate_transfer_shape_without_progression(storage, transfer)?;
    let previous = match storage.load_transfer_record(transfer.world_id) {
        Ok(previous) => Some(previous),
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(previous) = previous {
        let valid_progression = matches!(
            (previous.phase, transfer.phase),
            (TransferPhase::Prepared, TransferPhase::Accepted) | (TransferPhase::Accepted, TransferPhase::Committed)
        );
        let same_transfer = previous.from_peer_id == transfer.from_peer_id
            && previous.to_peer_id == transfer.to_peer_id
            && previous.base_snapshot_hash == transfer.base_snapshot_hash
            && previous.next_epoch == transfer.next_epoch
            && previous.next_fencing_token == transfer.next_fencing_token;
        if !valid_progression || !same_transfer {
            return Err(anyhow!("authority transfer does not continue the persisted transfer state"));
        }
    } else if transfer.phase != TransferPhase::Prepared {
        return Err(anyhow!("authority transfer must begin in the prepared phase"));
    }
    Ok(())
}

fn validate_transfer_shape_without_progression(
    storage: &Storage,
    transfer: &swarm_protocol::AuthorityTransferV1,
) -> Result<()> {
    let descriptor = storage.load_world_descriptor(transfer.world_id)?;
    let from = descriptor.member(transfer.from_peer_id).context("transfer source is not a world member")?;
    let to = descriptor.member(transfer.to_peer_id).context("transfer target is not a world member")?;
    if from.banned || to.banned || !to.authority_eligible || from.peer_id == to.peer_id {
        return Err(anyhow!("transfer participants are banned or target is not authority eligible"));
    }
    let expected_signer = match transfer.phase {
        TransferPhase::Prepared | TransferPhase::Committed => transfer.from_peer_id,
        TransferPhase::Accepted => transfer.to_peer_id,
    };
    if transfer.signer_peer_id != expected_signer {
        return Err(anyhow!("transfer phase was signed by the wrong participant"));
    }
    let signer = descriptor.member(transfer.signer_peer_id).context("transfer signer is not a member")?;
    if signer.public_key != transfer.signer_public_key {
        return Err(anyhow!("transfer signer key does not match membership"));
    }
    let latest = storage.latest_snapshot(transfer.world_id)?.context("cannot transfer authority without a snapshot")?;
    verify_snapshot_signature(&latest)?;
    if latest.manifest_hash()? != transfer.base_snapshot_hash {
        return Err(anyhow!("transfer does not reference the exact latest snapshot"));
    }
    let epoch = load_optional_epoch_record(storage, transfer.world_id)?
        .context("transfer requires an accepted signed epoch")?;
    verify_signature(epoch.authority_peer_id, epoch.authority_public_key, &epoch.signing_bytes()?, &epoch.signature)?;
    if epoch.authority_peer_id != from.peer_id || epoch.authority_public_key != from.public_key {
        return Err(anyhow!("transfer source does not match accepted canonical authority"));
    }
    let expected = AuthorityGeneration { epoch: epoch.epoch_number, fencing_token: epoch.fencing_token }
        .checked_next()
        .context("accepted authority generation is exhausted")?;
    if transfer.next_epoch != expected.epoch || transfer.next_fencing_token != expected.fencing_token {
        return Err(anyhow!("transfer generation does not advance the accepted epoch exactly once"));
    }
    Ok(())
}

fn authorized_descriptor_member(
    descriptor: &WorldDescriptorV1,
    peer: PeerId,
) -> Result<&swarm_protocol::WorldMemberV1> {
    let member = descriptor.member(peer).context("peer is not an authorized member of this world")?;
    if peer_id_from_public_key(&member.public_key) != peer {
        return Err(anyhow!("world membership public key does not match peer identity"));
    }
    if member.banned {
        return Err(anyhow!("peer is banned from this world"));
    }
    Ok(member)
}

fn authorize_committed_member(storage: &Storage, world: WorldId, peer: PeerId) -> Result<()> {
    let membership = storage.load_membership_record(world)?;
    verify_membership_signature(&membership)?;
    let descriptor = storage.load_world_descriptor(world)?;
    if descriptor.members != membership.members {
        bail!("descriptor and accepted signed membership disagree");
    }
    authorized_descriptor_member(&descriptor, peer)?;
    Ok(())
}

fn authorize_member(storage: &Storage, world: WorldId, peer: PeerId) -> Result<()> {
    // The inviter's descriptor is a routing anchor before committed
    // admission, not permission to serve private snapshots. Outgoing
    // canonical payloads always use authorize_committed_member.
    match storage.load_membership_record(world) {
        Ok(_) => authorize_committed_member(storage, world, peer),
        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            let descriptor = storage.load_world_descriptor(world)?;
            authorized_descriptor_member(&descriptor, peer)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn private_replication_recipient(
    storage: &Storage,
    node: &SwarmNode,
    transport: &TransportPeerId,
    world: WorldId,
) -> bool {
    node.application_peer(transport).is_some_and(|peer| authorize_committed_member(storage, world, peer).is_ok())
}

fn finalize_and_ack(
    storage: &Storage,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    manifest: &SnapshotManifestV1,
) -> Result<()> {
    // Ordinary push and already-present payloads do not pass through
    // the receiver-driven pull timer. Measure only their signed durable
    // finalization, not an estimated transfer duration or network receipt.
    let started = Instant::now();
    let finalized = (|| -> Result<()> {
        verify_snapshot_signature(manifest)?;
        storage.finalize_replica(manifest)?;
        Ok(())
    })();
    support_metrics::observe_result(Metric::ReplicaFinalize, started, &finalized);
    finalized?;
    let ack = ReplicaAckV1 {
        world_id: manifest.world_id,
        snapshot_number: manifest.snapshot_number,
        manifest_hash: manifest.manifest_hash()?,
        state_root: manifest.state_root,
        complete: true,
    };
    node.send_request(transport_peer, WireRequest::ReplicaAck(ack))?;
    Ok(())
}

fn replica_ack_matches_manifest(ack: &ReplicaAckV1, manifest: &SnapshotManifestV1) -> Result<bool> {
    Ok(ack.complete
        && ack.world_id == manifest.world_id
        && ack.snapshot_number == manifest.snapshot_number
        && ack.manifest_hash == manifest.manifest_hash()?
        && ack.state_root == manifest.state_root)
}

fn epoch_record_hash(record: &EpochRecordV1) -> Result<Hash32> {
    Ok(record.record_hash()?)
}

fn world_status(storage: &Storage, world: WorldId, local_peer: PeerId) -> Result<Option<WorldStatusV1>> {
    let Ok(metadata) = storage.load_world(world) else { return Ok(None) };
    if requires_historical_replay(storage, world)? {
        // The data-only head is internal progress, not a usable replica
        // or a candidate for recovery, transfer, or live quorum.
        return Ok(Some(WorldStatusV1 {
            world_id: world,
            epoch: 0,
            sequence: 0,
            latest_snapshot: None,
            state_hash: None,
            compatibility_fingerprint: metadata.genesis.compatibility_fingerprint,
            authority_eligible: false,
        }));
    }
    let latest = storage.latest_snapshot(world)?;
    let eligible = storage
        .load_world_descriptor(world)
        .ok()
        .and_then(|descriptor| descriptor.member(local_peer).cloned())
        .is_some_and(|member| member.authority_eligible && !member.banned);
    let epoch = storage.load_epoch_record(world).ok();
    Ok(Some(WorldStatusV1 {
        world_id: world,
        epoch: epoch
            .as_ref()
            .map_or_else(|| latest.as_ref().map_or(0, |manifest| manifest.epoch), |record| record.epoch_number),
        sequence: latest.as_ref().map_or(0, |manifest| manifest.sequence),
        latest_snapshot: latest.as_ref().map(|manifest| manifest.manifest_hash()).transpose()?,
        state_hash: latest.as_ref().map(|manifest| manifest.state_root),
        compatibility_fingerprint: metadata.genesis.compatibility_fingerprint,
        authority_eligible: eligible,
    }))
}

fn historical_send_is_authorized(
    storage: &Storage,
    node: &SwarmNode,
    transport: &TransportPeerId,
    world: WorldId,
    membership_hash: Hash32,
) -> bool {
    let Some(peer) = node.application_peer(transport) else { return false };
    if authorize_member(storage, world, peer).is_err() {
        return false;
    }
    let Ok(membership) = storage.load_membership_record(world) else { return false };
    let Ok(epoch) = storage.load_epoch_record(world) else { return false };
    membership.record_hash().ok() == Some(membership_hash)
        && verify_membership_signature(&membership).is_ok()
        && membership.members.iter().any(|member| !member.banned && member.peer_id == peer)
        && membership.epoch == epoch.epoch_number
        && membership.authority_peer_id == epoch.authority_peer_id
        && membership.authority_public_key == epoch.authority_public_key
}

fn send_next_replication_chunk(
    context: &HandlerContext<'_>,
    node: &mut SwarmNode,
    transport_peer: &TransportPeerId,
    world: WorldId,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    now: Instant,
) -> Result<()> {
    let storage = context.storage;
    let key = (*transport_peer, world);
    if storage.stale_publication_pending(world)?
        || storage.crash_retirement_pending(world)?
        || !private_replication_recipient(storage, node, transport_peer, world)
    {
        runtime.replications.remove(&key);
        return Ok(());
    }
    loop {
        let Some(replication) = runtime.replications.get(&key) else {
            return Ok(());
        };
        if replication.in_flight || replication.retry_at.is_some_and(|retry_at| retry_at > now) {
            return Ok(());
        }
        if let Some(membership_hash) = replication.historical_membership {
            if !historical_send_is_authorized(storage, node, transport_peer, world, membership_hash) {
                runtime.replications.remove(&key);
                return Ok(());
            }
        } else if !ordinary_replica_upload_allowed(storage, world, context.identity.peer_id()) {
            runtime.replications.remove(&key);
            return Ok(());
        }
        let historical = replication.historical_membership.is_some();
        let snapshot_number = replication.snapshot_number;
        let Some(resume) = replication.pending.front().cloned() else {
            runtime.replications.remove(&key);
            return Ok(());
        };

        let (max_bytes, paced) = match runtime.replication_pacer.plan(now, node.game_traffic_active(), MAX_BLOB_CHUNK) {
            ChunkPlan::Ready { max_bytes, paced } => (max_bytes, paced),
            ChunkPlan::Deferred(deadline) => {
                runtime.replications.get_mut(&key).expect("replication state exists").retry_at = Some(deadline);
                return Ok(());
            }
        };
        // Certified historical replay is a separate protocol. Ordinary
        // local upload windows apply even to the legacy push path.
        let policy = if !historical {
            match replica_cache::current_policy(storage, world)
                .and_then(|policy| Ok((policy, replica_cache::send_allowed(policy)?)))
            {
                Ok((policy, true)) => policy,
                Ok((_, false)) => {
                    runtime.replications.get_mut(&key).expect("replication state exists").retry_at =
                        Some(now + Duration::from_secs(1));
                    return Ok(());
                }
                Err(error) => {
                    warn!(%world, %error, "ordinary upload blocked by unreadable replica policy");
                    runtime.replications.get_mut(&key).expect("replication state exists").retry_at =
                        Some(now + REPLICATION_RATE_LIMIT_BACKOFF);
                    return Ok(());
                }
            }
        } else {
            swarm_storage::replica_policy::ReplicaPolicy::default()
        };
        let max_bytes = runtime.replica_budget.allowance(world, policy, now, max_bytes);
        if max_bytes == 0 {
            runtime.replications.get_mut(&key).expect("replication state exists").retry_at =
                Some(now + Duration::from_millis(50));
            return Ok(());
        }
        let manifest = storage.load_snapshot(world, snapshot_number)?;
        let descriptor = find_descriptor(&manifest, resume.hash)
            .context("pending replication blob is not referenced by its snapshot manifest")?;
        if resume.offset > descriptor.encoded_size {
            runtime.replications.remove(&key);
            return Err(anyhow!("pending replication offset exceeds the encoded blob size"));
        }
        if resume.offset == descriptor.encoded_size {
            runtime.replications.get_mut(&key).expect("replication state exists").pending.pop_front();
            continue;
        }

        let (data, finished) = storage.read_encoded_blob_chunk(world, descriptor, resume.offset, max_bytes)?;
        if !historical {
            if !ordinary_replica_upload_allowed(storage, world, context.identity.peer_id()) {
                runtime.replications.remove(&key);
                return Ok(());
            }
            if !replica_cache::current_policy(storage, world)
                .is_ok_and(|current| current == policy && replica_cache::send_allowed(current).unwrap_or(false))
            {
                runtime.replications.get_mut(&key).expect("replication state exists").retry_at =
                    Some(now + Duration::from_millis(100));
                return Ok(());
            }
        }
        let next_offset = resume.offset.checked_add(data.len() as u64).context("blob replication offset overflow")?;
        let encoded_bytes = data.len();
        let request_id = node.send_request(
            transport_peer,
            WireRequest::BlobChunk {
                world_id: world,
                hash: descriptor.hash,
                encoding: descriptor.encoding,
                offset: resume.offset,
                data,
                finished,
            },
        )?;
        outbound.insert(
            request_key(&request_id),
            OutboundContext::BlobChunk { world, snapshot_number, hash: descriptor.hash, next_offset, finished },
        );
        let replication = runtime.replications.get_mut(&key).expect("replication state exists");
        replication.in_flight = true;
        replication.retry_at = None;
        replication.last_sent_at = Some(now);
        replication.paced = paced;
        runtime.replication_pacer.sent(now, encoded_bytes, paced);
        runtime.replica_budget.charge(world, policy, Instant::now(), encoded_bytes);
        return Ok(());
    }
}

fn ordinary_replica_upload_allowed(storage: &Storage, world: WorldId, local_peer: PeerId) -> bool {
    storage.load_epoch_record(world).is_ok_and(|epoch| epoch.authority_peer_id == local_peer)
        || storage.background_seeding_enabled(world).unwrap_or(false)
}

fn retry_due_replication(
    context: &HandlerContext<'_>,
    node: &mut SwarmNode,
    outbound: &mut HashMap<String, OutboundContext>,
    runtime: &mut LeaseRuntime,
    now: Instant,
) -> Result<()> {
    let mut due = runtime
        .replications
        .iter()
        .filter(|(_, replication)| {
            !replication.in_flight && replication.retry_at.is_some_and(|retry_at| retry_at <= now)
        })
        .map(|((peer, world), replication)| (replication.last_sent_at, *peer, *world))
        .collect::<Vec<_>>();
    // Least-recently-served ready pair first; deterministic tie-break.
    due.sort_unstable();

    for (_, peer, world) in due {
        if runtime.authenticated_peers.contains_key(&peer) {
            send_next_replication_chunk(context, node, &peer, world, outbound, runtime, now)?;
        } else {
            runtime.replications.remove(&(peer, world));
        }
    }
    Ok(())
}

fn find_descriptor(manifest: &SnapshotManifestV1, hash: Hash32) -> Option<&BlobDescriptor> {
    manifest.entries.iter().find(|entry| entry.blob.hash == hash).map(|entry| &entry.blob)
}

fn unix_millis() -> Result<u64> {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH).context("system clock is before Unix epoch")?;
    Ok(duration.as_millis().try_into().unwrap_or(u64::MAX))
}

fn request_key(value: &impl Debug) -> String {
    format!("{value:?}")
}

#[cfg(test)]
mod authorization_matrix_tests {
    use super::*;

    fn member(key: [u8; 32], banned: bool) -> swarm_protocol::WorldMemberV1 {
        swarm_protocol::WorldMemberV1 {
            peer_id: peer_id_from_public_key(&key),
            public_key: key,
            authority_eligible: true,
            banned,
        }
    }

    fn descriptor(members: Vec<swarm_protocol::WorldMemberV1>) -> WorldDescriptorV1 {
        WorldDescriptorV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: WorldId([9; 32]),
            compatibility_fingerprint: Hash32([8; 32]),
            members,
            preferred_replication_factor: 2,
        }
    }

    #[test]
    fn current_member_is_authorized_but_stranger_and_removed_member_are_not() {
        let current = member([1; 32], false);
        let current_peer = current.peer_id;
        let stranger_peer = peer_id_from_public_key(&[2; 32]);
        let current_descriptor = descriptor(vec![current]);
        assert!(authorized_descriptor_member(&current_descriptor, current_peer).is_ok());
        assert!(authorized_descriptor_member(&current_descriptor, stranger_peer).is_err());

        let removed_descriptor = descriptor(Vec::new());
        assert!(authorized_descriptor_member(&removed_descriptor, current_peer).is_err());
    }

    #[test]
    fn banned_and_key_mismatched_members_are_not_authorized() {
        let banned = member([3; 32], true);
        let banned_peer = banned.peer_id;
        assert!(authorized_descriptor_member(&descriptor(vec![banned]), banned_peer).is_err());

        let claimed_peer = peer_id_from_public_key(&[4; 32]);
        let mismatched = swarm_protocol::WorldMemberV1 {
            peer_id: claimed_peer,
            public_key: [5; 32],
            authority_eligible: true,
            banned: false,
        };
        assert!(authorized_descriptor_member(&descriptor(vec![mismatched]), claimed_peer).is_err());
    }
}

#[cfg(test)]
mod live_quorum_vote_context_tests {
    use super::*;
    use swarm_core::{discovery::verify_discovery_freshness_vote, sign_world_config};
    use swarm_protocol::{
        AuthorityPolicyV1, MembershipPolicyV1, RuntimeCompatibilityManifestV1, WorldConfigV1, WorldGenesisV1,
        WorldMemberV1, WorldPresentationV1, WorldVisibilityV1, STORAGE_SCHEMA_VERSION,
    };
    use swarm_storage::{SnapshotContext, WorldMetadataV1};

    #[test]
    fn signed_vote_context_requires_exact_current_digest_and_fresh_authenticated_nonce() {
        let identity = PeerIdentity::from_secret_bytes([37; 32]);
        let world = WorldId([7; 32]);
        let membership = MembershipRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 3,
            sequence: 2,
            previous_membership_hash: Some(Hash32([4; 32])),
            members: vec![WorldMemberV1 {
                peer_id: identity.peer_id(),
                public_key: identity.public_key(),
                authority_eligible: true,
                banned: false,
            }],
            authority_peer_id: identity.peer_id(),
            authority_public_key: identity.public_key(),
            signature: Vec::new(),
        };
        let epoch = EpochRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch_number: 3,
            previous_epoch_hash: Some(Hash32([5; 32])),
            base_state_hash: Hash32([6; 32]),
            authority_peer_id: identity.peer_id(),
            authority_public_key: identity.public_key(),
            mode: EpochMode::Quorum,
            fencing_token: 4,
            reason: "test canonical state".into(),
            signature: Vec::new(),
        };
        let config = WorldConfigV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            sequence: 1,
            previous_config_hash: None,
            compatibility: RuntimeCompatibilityManifestV1 {
                minecraft_version: "1.21.8".into(),
                loader_id: "fabric".into(),
                loader_version: "0.17.2".into(),
                swarmcraft_protocol_version: PROTOCOL_VERSION,
                fabric_adapter_version: "0.5.0".into(),
                required_server_mods: Vec::new(),
                required_client_mods: Vec::new(),
                datapacks: Vec::new(),
            },
            visibility: WorldVisibilityV1::Private,
            authority_policy: AuthorityPolicyV1 { allow_solo_advancement: false, preferred_replication_factor: 2 },
            membership_policy: MembershipPolicyV1::InviteOnly,
            presentation: WorldPresentationV1 {
                name: "quorum test".into(),
                description: String::new(),
                tags: Vec::new(),
                icon_hash: None,
                approximate_region: None,
            },
            authority_peer_id: identity.peer_id(),
            authority_public_key: identity.public_key(),
            signature: Vec::new(),
        };
        let head =
            DiscoveryCanonicalHeadV1 { snapshot_number: 5, manifest_hash: Hash32([10; 32]), epoch: 3, sequence: 5 };
        let membership_hash = membership.record_hash().unwrap();
        let config_hash = config.config_hash().unwrap();
        let digest = canonical_live_quorum_context_hash(world, membership_hash, &epoch, config_hash, &head).unwrap();
        let requester = PeerId([3; 32]);
        let challenge = DiscoveryFreshnessChallengeV1 {
            protocol_version: PROTOCOL_VERSION,
            verifier_peer_id: requester,
            nonce: [9; 32],
            world_id: world,
            announcement_hash: digest,
            membership_sequence: membership.sequence,
            membership_hash,
            pending_membership_proposal_hash: None,
            authority_peer_id: epoch.authority_peer_id,
            authority_epoch: epoch.epoch_number,
            fencing_token: epoch.fencing_token,
            config_sequence: config.sequence,
            config_hash,
            canonical_head: Some(head),
            issued_unix_ms: 1_000,
            expires_unix_ms: 3_000,
        };
        let matches = |candidate: &DiscoveryFreshnessChallengeV1, now| {
            current_live_vote_matches_challenge(
                CurrentLiveVoteContext {
                    membership: &membership,
                    epoch: &epoch,
                    config: &config,
                    head: &head,
                    requester,
                    now_unix_ms: now,
                },
                candidate,
            )
            .unwrap()
        };
        assert!(matches(&challenge, 2_000));
        let mut wrong = challenge.clone();
        wrong.announcement_hash = Hash32([11; 32]);
        assert!(!matches(&wrong, 2_000));
        wrong = challenge.clone();
        wrong.pending_membership_proposal_hash = Some(Hash32([12; 32]));
        assert!(!matches(&wrong, 2_000));
        wrong = challenge.clone();
        wrong.verifier_peer_id = PeerId([13; 32]);
        assert!(!matches(&wrong, 2_000));
        wrong = challenge.clone();
        wrong.canonical_head = None;
        assert!(!matches(&wrong, 2_000));
        wrong = challenge.clone();
        wrong.nonce = [0; 32];
        assert!(!matches(&wrong, 2_000));
        wrong = challenge.clone();
        wrong.expires_unix_ms = 5_000;
        assert!(!matches(&wrong, 2_000));
        wrong = challenge.clone();
        wrong.issued_unix_ms = 2_600;
        assert!(!matches(&wrong, 2_000));
        assert!(!matches(&challenge, 3_000)); // Expired is an explicit denial.
    }

    #[test]
    fn actual_signed_live_vote_requires_canonical_member_and_awake_world() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::open(temp.path()).unwrap();
        let authority = PeerIdentity::from_secret_bytes([41; 32]);
        let requester = PeerIdentity::from_secret_bytes([42; 32]);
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
        let mut member_ids = vec![authority.peer_id(), requester.peer_id()];
        member_ids.sort();
        let genesis = WorldGenesisV1 {
            protocol_version: PROTOCOL_VERSION,
            minecraft_version: "1.21.8".into(),
            fabric_loader_version: "0.17.2".into(),
            compatibility_fingerprint: compatibility.fingerprint().unwrap(),
            creation_nonce: [43; 32],
            creator_public_key: authority.public_key(),
            initial_membership: member_ids,
        };
        let world = genesis.world_id().unwrap();
        storage
            .create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: "live vote acceptance".into(),
                world_id: world,
                genesis,
            })
            .unwrap();
        let mut members = vec![
            WorldMemberV1 {
                peer_id: authority.peer_id(),
                public_key: authority.public_key(),
                authority_eligible: true,
                banned: false,
            },
            WorldMemberV1 {
                peer_id: requester.peer_id(),
                public_key: requester.public_key(),
                authority_eligible: true,
                banned: false,
            },
        ];
        members.sort_by_key(|member| member.peer_id);
        storage
            .save_world_descriptor(&WorldDescriptorV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: world,
                compatibility_fingerprint: compatibility.fingerprint().unwrap(),
                members: members.clone(),
                preferred_replication_factor: 2,
            })
            .unwrap();
        // Epoch 1 must be accepted first; storage refuses to bootstrap an
        // initial membership at a non-genesis epoch without that exact fence.
        let mut epoch = EpochRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch_number: 1,
            previous_epoch_hash: Some(Hash32([5; 32])),
            base_state_hash: Hash32([6; 32]),
            authority_peer_id: authority.peer_id(),
            authority_public_key: authority.public_key(),
            mode: EpochMode::Quorum,
            fencing_token: 1,
            reason: "live vote test".into(),
            signature: Vec::new(),
        };
        epoch.signature = authority.sign(&epoch.signing_bytes().unwrap());
        storage.save_epoch_record(&epoch).unwrap();
        let mut membership = MembershipRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 1,
            sequence: 0,
            previous_membership_hash: None,
            members,
            authority_peer_id: authority.peer_id(),
            authority_public_key: authority.public_key(),
            signature: Vec::new(),
        };
        authority.sign_membership(&mut membership).unwrap();
        storage.save_membership_record(&membership).unwrap();
        let mut config = WorldConfigV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            sequence: 1,
            previous_config_hash: None,
            compatibility,
            visibility: WorldVisibilityV1::Private,
            authority_policy: AuthorityPolicyV1 { allow_solo_advancement: false, preferred_replication_factor: 2 },
            membership_policy: MembershipPolicyV1::InviteOnly,
            presentation: WorldPresentationV1 {
                name: "live vote acceptance".into(),
                description: String::new(),
                tags: Vec::new(),
                icon_hash: None,
                approximate_region: None,
            },
            authority_peer_id: authority.peer_id(),
            authority_public_key: authority.public_key(),
            signature: Vec::new(),
        };
        sign_world_config(&authority, &mut config).unwrap();
        storage.save_world_config(&config).unwrap();
        let seed = temp.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        let mut snapshot = storage
            .snapshot_directory(
                &seed,
                SnapshotContext {
                    world,
                    snapshot_number: 1,
                    epoch: 1,
                    sequence: 1,
                    previous_snapshot_hash: None,
                    authority_peer_id: authority.peer_id(),
                    authority_public_key: authority.public_key(),
                },
            )
            .unwrap();
        authority.sign_snapshot(&mut snapshot).unwrap();
        storage.commit_snapshot(&snapshot).unwrap();
        let head = storage.canonical_snapshot_head(world).unwrap().head.unwrap();
        let canonical = DiscoveryCanonicalHeadV1 {
            snapshot_number: head.snapshot_number,
            manifest_hash: head.manifest_hash,
            epoch: head.epoch,
            sequence: head.sequence,
        };
        let membership_hash = membership.record_hash().unwrap();
        let config_hash = config.config_hash().unwrap();
        let challenge = DiscoveryFreshnessChallengeV1 {
            protocol_version: PROTOCOL_VERSION,
            verifier_peer_id: requester.peer_id(),
            nonce: [8; 32],
            world_id: world,
            announcement_hash: canonical_live_quorum_context_hash(
                world,
                membership_hash,
                &epoch,
                config_hash,
                &canonical,
            )
            .unwrap(),
            membership_sequence: membership.sequence,
            membership_hash,
            pending_membership_proposal_hash: None,
            authority_peer_id: authority.peer_id(),
            authority_epoch: 1,
            fencing_token: 1,
            config_sequence: config.sequence,
            config_hash,
            canonical_head: Some(canonical),
            issued_unix_ms: 1_000,
            expires_unix_ms: 3_000,
        };
        let vote = sign_local_live_quorum_vote(&storage, &authority, requester.peer_id(), &challenge, 2_000)
            .unwrap()
            .expect("current authenticated member must receive an actual signature");
        verify_discovery_freshness_vote(&vote, &challenge).unwrap();
        assert_eq!(vote.voter_peer_id, authority.peer_id());

        let mut wrong = challenge.clone();
        wrong.announcement_hash = Hash32([3; 32]);
        assert!(sign_local_live_quorum_vote(&storage, &authority, requester.peer_id(), &wrong, 2_000)
            .unwrap()
            .is_none());
        assert!(sign_local_live_quorum_vote(&storage, &authority, PeerId([9; 32]), &challenge, 2_000)
            .unwrap()
            .is_none());

        let signed = || sign_local_live_quorum_vote(&storage, &authority, requester.peer_id(), &challenge, 2_000);
        let mut branch = swarm_protocol::SoloBranchV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            base_snapshot_hash: head.manifest_hash,
            base_epoch: 1,
            head_snapshot_hash: head.manifest_hash,
            head_epoch: 1,
            head_sequence: 1,
            state_hash: snapshot.state_root,
            authority_peer_id: authority.peer_id(),
            authority_public_key: authority.public_key(),
            signature: Vec::new(),
        };
        swarm_core::sign_solo_branch(&authority, &mut branch).unwrap();
        storage.save_solo_branch(&branch).unwrap();
        assert!(signed().is_err(), "remote voter must refuse a durable solo branch");
        let branch_path = storage.world_dir(world).join("metadata/solo-branch.postcard");
        std::fs::write(&branch_path, b"corrupt branch").unwrap();
        assert!(signed().is_err(), "remote voter must refuse an unreadable solo branch");
        std::fs::remove_file(branch_path).unwrap();
        assert!(signed().unwrap().is_some());
        let conflict = storage.preserve_solo_conflict(&branch).unwrap();
        assert!(signed().is_err(), "remote voter must refuse unresolved conflict history");
        std::fs::write(&conflict, b"corrupt conflict").unwrap();
        assert!(signed().is_err(), "remote voter must refuse an unreadable conflict ledger");
        std::fs::remove_file(conflict).unwrap();
        assert!(signed().unwrap().is_some());

        let mut reservation = swarm_protocol::AuthorityLeaseGrantV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            epoch: 2,
            fencing_token: 2,
            lease_duration_ms: 5_000,
            authority_peer_id: requester.peer_id(),
            authority_public_key: requester.public_key(),
            nonce: [71; 32],
            signature: Vec::new(),
        };
        requester.sign_lease(&mut reservation).unwrap();
        storage.save_recovery_reservation(&reservation).unwrap();
        assert!(signed().is_err(), "remote voter must refuse a higher recovery reservation");
        let reservation_path = storage.world_dir(world).join("metadata/recovery-reservation.postcard");
        std::fs::remove_file(reservation_path).unwrap();
        assert!(signed().unwrap().is_some());

        let mut sleeping = SleepRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: world,
            latest_snapshot_hash: snapshot.manifest_hash().unwrap(),
            epoch: 1,
            fencing_token: 1,
            authority_peer_id: authority.peer_id(),
            authority_public_key: authority.public_key(),
            signature: Vec::new(),
        };
        authority.sign_sleep_record(&mut sleeping).unwrap();
        storage.save_sleep_record(&sleeping).unwrap();
        assert!(
            sign_local_live_quorum_vote(&storage, &authority, requester.peer_id(), &challenge, 2_000)
                .unwrap()
                .is_none(),
            "sleeping world must never issue a fresh game-route quorum vote"
        );
    }
}

#[cfg(test)]
mod game_route_disabled_tests {
    use super::*;
    use swarm_network::game_route::MinecraftRouteChallengeV1;

    fn offer() -> GameRouteControlRequestV1 {
        GameRouteControlRequestV1::Offer { world_id: WorldId([7; 32]) }
    }

    fn challenge() -> GameRouteControlRequestV1 {
        let mut transport_bytes = vec![0, 32]; // libp2p identity multihash, 32-byte digest
        transport_bytes.extend_from_slice(&[12; 32]);
        let transport = TransportPeerId::from_bytes(&transport_bytes).expect("valid test peer ID");
        GameRouteControlRequestV1::Challenge(Box::new(MinecraftRouteChallengeV1 {
            world_id: WorldId([7; 32]),
            offer_hash: Hash32([8; 32]),
            requester_peer_id: PeerId([9; 32]),
            requester_transport_peer: transport.to_bytes(),
            nonce: [10; 32],
        }))
    }

    #[test]
    fn authenticated_offer_and_challenge_never_route_without_live_proof_provider() {
        for request in [offer(), challenge()] {
            assert!(request.validate().is_ok());
            assert_eq!(
                disabled_game_route_response(&request, true),
                GameRouteControlResponseV1::Refused(GameRouteRefusalV1::QuorumUnavailable)
            );
            assert_eq!(
                disabled_game_route_response(&request, false),
                GameRouteControlResponseV1::Refused(GameRouteRefusalV1::Unauthorized)
            );
        }
    }

    #[test]
    fn malformed_route_control_request_is_never_treated_as_a_valid_offer() {
        let invalid = GameRouteControlRequestV1::Offer { world_id: WorldId::default() };
        assert_eq!(
            disabled_game_route_response(&invalid, true),
            GameRouteControlResponseV1::Refused(GameRouteRefusalV1::ExpiredOrMalformed)
        );
        assert_eq!(
            disabled_game_route_response(&invalid, false),
            GameRouteControlResponseV1::Refused(GameRouteRefusalV1::Unauthorized)
        );
        let mut malformed = challenge();
        if let GameRouteControlRequestV1::Challenge(ref mut value) = malformed {
            value.nonce = [0; 32];
        }
        assert_eq!(
            disabled_game_route_response(&malformed, true),
            GameRouteControlResponseV1::Refused(GameRouteRefusalV1::ExpiredOrMalformed)
        );
    }
}

#[cfg(test)]
mod automatic_transfer_delivery_tests {
    use super::*;

    fn peer(byte: u8) -> PeerId {
        PeerId([byte; 32])
    }

    fn member(byte: u8) -> swarm_protocol::WorldMemberV1 {
        swarm_protocol::WorldMemberV1 {
            peer_id: peer(byte),
            public_key: [byte; 32],
            authority_eligible: true,
            banned: false,
        }
    }

    fn descriptor() -> WorldDescriptorV1 {
        WorldDescriptorV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: WorldId([7; 32]),
            compatibility_fingerprint: Hash32([5; 32]),
            members: vec![member(1), member(2), member(3)],
            preferred_replication_factor: 3,
        }
    }

    fn transfer(phase: TransferPhase) -> AuthorityTransferV1 {
        AuthorityTransferV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: WorldId([7; 32]),
            from_peer_id: peer(1),
            to_peer_id: peer(2),
            base_snapshot_hash: Hash32([11; 32]),
            next_epoch: 2,
            next_fencing_token: 2,
            phase,
            signer_peer_id: if phase == TransferPhase::Accepted { peer(2) } else { peer(1) },
            signer_public_key: if phase == TransferPhase::Accepted { [2; 32] } else { [1; 32] },
            signature: vec![99; 64],
        }
    }

    fn ack(peer_id: PeerId, record: AuthorityTransferV1) -> TransferDeliveryAck {
        TransferDeliveryAck { peer: peer_id, record }
    }

    #[test]
    fn source_never_sends_prepared_or_committed_to_target_before_witness_ack() {
        let descriptor = descriptor();
        for phase in [TransferPhase::Prepared, TransferPhase::Committed] {
            let record = transfer(phase);
            assert_eq!(transfer_recipients(peer(1), &descriptor, &record, &[]), vec![peer(3)]);
            let acknowledged = vec![ack(peer(3), record.clone())];
            assert_eq!(transfer_recipients(peer(1), &descriptor, &record, &acknowledged), vec![peer(2)]);
            assert!(
                transfer_recipients(peer(1), &descriptor, &record, &[ack(peer(2), record.clone())]).contains(&peer(3))
            );
            assert!(transfer_recipients(
                peer(1),
                &descriptor,
                &record,
                &[ack(peer(3), record.clone()), ack(peer(2), record.clone())]
            )
            .is_empty());
        }
    }

    #[test]
    fn accepted_phase_returns_to_source_then_is_relayed_to_witnesses() {
        let descriptor = descriptor();
        let accepted = transfer(TransferPhase::Accepted);
        assert_eq!(transfer_recipients(peer(2), &descriptor, &accepted, &[]), vec![peer(1)]);
        assert_eq!(transfer_recipients(peer(1), &descriptor, &accepted, &[]), vec![peer(3)]);
        assert!(transfer_recipients(peer(3), &descriptor, &accepted, &[]).is_empty());
    }

    #[test]
    fn authenticated_witness_cannot_relay_signed_transfer_phases_out_of_order() {
        for phase in [TransferPhase::Prepared, TransferPhase::Committed] {
            let record = transfer(phase);
            assert!(authorize_transfer_delivery(&record, peer(1)).is_ok());
            assert!(authorize_transfer_delivery(&record, peer(2)).is_err());
            assert!(authorize_transfer_delivery(&record, peer(3)).is_err());
        }
        let accepted = transfer(TransferPhase::Accepted);
        // A target can send its own signed acceptance to the source; the
        // source is the only other authorized relay to the witness set.
        assert!(authorize_transfer_delivery(&accepted, peer(2)).is_ok());
        assert!(authorize_transfer_delivery(&accepted, peer(1)).is_ok());
        assert!(authorize_transfer_delivery(&accepted, peer(3)).is_err());
    }

    #[test]
    fn reconnect_without_phase_acks_still_requires_witness_before_target() {
        let descriptor = descriptor();
        let committed = transfer(TransferPhase::Committed);
        // Restart or disconnect destroys volatile delivery acknowledgments.
        // Reconnect must not treat the previously signed record as its own
        // delivery receipt or skip the last witness.
        let acks_after_reconnect = Vec::new();
        assert_eq!(transfer_recipients(peer(1), &descriptor, &committed, &acks_after_reconnect), vec![peer(3)]);
        let witness_ack = vec![ack(peer(3), committed.clone())];
        assert_eq!(transfer_recipients(peer(1), &descriptor, &committed, &witness_ack), vec![peer(2)]);
    }

    #[test]
    fn phase_ack_is_exact_and_reconnect_requires_redelivery() {
        let prepared = transfer(TransferPhase::Prepared);
        let committed = transfer(TransferPhase::Committed);
        let acks = [ack(peer(3), prepared.clone())];
        assert!(transfer_delivered(&acks, peer(3), &prepared));
        assert!(!transfer_delivered(&acks, peer(2), &prepared));
        assert!(!transfer_delivered(&acks, peer(3), &committed));
        assert_eq!(pending_transfer_witnesses(&descriptor(), &prepared, &acks), Vec::<PeerId>::new());
        assert_eq!(pending_transfer_witnesses(&descriptor(), &committed, &acks), vec![peer(3)]);
        assert_eq!(pending_transfer_witnesses(&descriptor(), &prepared, &[]), vec![peer(3)]);
    }

    #[test]
    fn banned_witness_is_not_in_active_membership_but_unbanned_witness_is_required() {
        let mut descriptor = descriptor();
        assert_eq!(transfer_witnesses(&descriptor, &transfer(TransferPhase::Prepared)), vec![peer(3)]);
        descriptor.members[2].banned = true;
        assert!(transfer_witnesses(&descriptor, &transfer(TransferPhase::Prepared)).is_empty());
    }

    #[test]
    fn transfer_checkpoint_requires_exact_ack_from_each_authenticated_replica() {
        let record = transfer(TransferPhase::Prepared);
        let mut runtime = LeaseRuntime::default();
        assert!(!checkpoint_acknowledged(&runtime, record.world_id, record.base_snapshot_hash, peer(2)));
        runtime.transfer_replica_acks.insert((record.world_id, peer(2)), Hash32([12; 32]));
        assert!(!checkpoint_acknowledged(&runtime, record.world_id, record.base_snapshot_hash, peer(2)));
        runtime.transfer_replica_acks.insert((record.world_id, peer(2)), record.base_snapshot_hash);
        assert!(checkpoint_acknowledged(&runtime, record.world_id, record.base_snapshot_hash, peer(2)));
        assert!(!checkpoint_acknowledged(&runtime, record.world_id, record.base_snapshot_hash, peer(3)));
        let newer = AuthorityTransferV1 { base_snapshot_hash: Hash32([13; 32]), ..record };
        assert!(!checkpoint_acknowledged(&runtime, newer.world_id, newer.base_snapshot_hash, peer(2)));
    }

    #[test]
    fn historical_genesis_receipt_is_not_the_current_checkpoint_receipt() {
        let base = SnapshotManifestV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: WorldId([7; 32]),
            snapshot_number: 1,
            epoch: 1,
            sequence: 1,
            previous_snapshot_hash: None,
            entries: Vec::new(),
            state_root: Hash32([11; 32]),
            authority_peer_id: peer(1),
            authority_public_key: [1; 32],
            signature: Vec::new(),
        };
        let current = SnapshotManifestV1 {
            snapshot_number: 2,
            sequence: 2,
            previous_snapshot_hash: Some(base.manifest_hash().unwrap()),
            state_root: Hash32([12; 32]),
            ..base.clone()
        };
        let receipt = ReplicaAckV1 {
            world_id: base.world_id,
            snapshot_number: base.snapshot_number,
            manifest_hash: base.manifest_hash().unwrap(),
            state_root: base.state_root,
            complete: true,
        };
        assert!(replica_ack_matches_manifest(&receipt, &base).unwrap());
        assert!(!replica_ack_matches_manifest(&receipt, &current).unwrap());
        let wrong_state = ReplicaAckV1 { state_root: current.state_root, ..receipt.clone() };
        assert!(!replica_ack_matches_manifest(&wrong_state, &base).unwrap());
        let incomplete = ReplicaAckV1 { complete: false, ..receipt };
        assert!(!replica_ack_matches_manifest(&incomplete, &base).unwrap());
    }

    fn successor_epoch() -> EpochRecordV1 {
        EpochRecordV1 {
            protocol_version: PROTOCOL_VERSION,
            world_id: WorldId([7; 32]),
            epoch_number: 2,
            previous_epoch_hash: Some(Hash32([4; 32])),
            base_state_hash: Hash32([6; 32]),
            authority_peer_id: peer(2),
            authority_public_key: [2; 32],
            mode: EpochMode::Quorum,
            fencing_token: 2,
            reason: "verified transfer".into(),
            signature: vec![99; 64],
        }
    }

    #[test]
    fn activated_epoch_publication_requires_exact_committed_successor_generation() {
        let epoch = successor_epoch();
        assert!(activated_epoch_matches_transfer(&transfer(TransferPhase::Committed), &epoch, peer(2)));
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Accepted), &epoch, peer(2)));
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Prepared), &epoch, peer(2)));
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Committed), &epoch, peer(1)));
        let mut fenced = epoch.clone();
        fenced.fencing_token += 1;
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Committed), &fenced, peer(2)));
        let mut wrong_world = epoch.clone();
        wrong_world.world_id = WorldId([8; 32]);
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Committed), &wrong_world, peer(2)));
        let mut missing_ancestry = epoch.clone();
        missing_ancestry.previous_epoch_hash = None;
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Committed), &missing_ancestry, peer(2)));
        let mut solo = epoch;
        solo.mode = EpochMode::Solo;
        assert!(!activated_epoch_matches_transfer(&transfer(TransferPhase::Committed), &solo, peer(2)));
    }

    fn old_authority_epoch() -> EpochRecordV1 {
        let mut epoch = successor_epoch();
        epoch.epoch_number = 1;
        epoch.fencing_token = 1;
        epoch.authority_peer_id = peer(1);
        epoch.authority_public_key = [1; 32];
        epoch
    }

    #[test]
    fn staged_transfer_fences_old_lease_and_crash_recovery_at_every_phase() {
        let old = old_authority_epoch();
        for phase in [TransferPhase::Prepared, TransferPhase::Accepted, TransferPhase::Committed] {
            assert!(transfer_fences_epoch(&transfer(phase), &old).unwrap());
        }
    }

    #[test]
    fn transfer_fence_releases_only_on_committed_successor_or_signed_later_generation() {
        let activated = successor_epoch();
        assert!(!transfer_fences_epoch(&transfer(TransferPhase::Committed), &activated).unwrap());
        for phase in [TransferPhase::Prepared, TransferPhase::Accepted] {
            assert!(transfer_fences_epoch(&transfer(phase), &activated).is_err());
        }
        let mut later = activated;
        later.epoch_number += 1;
        later.fencing_token += 1;
        assert!(!transfer_fences_epoch(&transfer(TransferPhase::Committed), &later).unwrap());
        assert!(transfer_fences_epoch(&transfer(TransferPhase::Prepared), &later).is_err());
    }

    #[test]
    fn mismatched_world_source_or_fence_blocks_staged_transfer() {
        let old = old_authority_epoch();
        let mut wrong_world = transfer(TransferPhase::Prepared);
        wrong_world.world_id = WorldId([8; 32]);
        assert!(transfer_fences_epoch(&wrong_world, &old).is_err());
        let mut wrong_source = transfer(TransferPhase::Prepared);
        wrong_source.from_peer_id = peer(3);
        assert!(transfer_fences_epoch(&wrong_source, &old).is_err());
        let mut wrong_fence = transfer(TransferPhase::Prepared);
        wrong_fence.next_fencing_token += 1;
        assert!(transfer_fences_epoch(&wrong_fence, &old).is_err());
        let mut same_authority = transfer(TransferPhase::Prepared);
        same_authority.to_peer_id = peer(1);
        assert!(transfer_fences_epoch(&same_authority, &old).is_err());
    }

    #[test]
    fn inbound_epoch_may_only_finish_an_exact_committed_transfer() {
        let old = old_authority_epoch();
        let mut successor = successor_epoch();
        successor.previous_epoch_hash = Some(epoch_record_hash(&old).unwrap());
        assert!(transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &successor).unwrap());
        for phase in [TransferPhase::Prepared, TransferPhase::Accepted] {
            assert!(!transfer_allows_inbound_epoch(&transfer(phase), &old, &successor).unwrap());
        }
        let mut wrong = successor.clone();
        wrong.authority_peer_id = peer(3);
        assert!(!transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &wrong).unwrap());
        wrong = successor.clone();
        wrong.epoch_number += 1;
        assert!(!transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &wrong).unwrap());
        wrong = successor.clone();
        wrong.fencing_token += 1;
        assert!(!transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &wrong).unwrap());
        wrong = successor.clone();
        wrong.previous_epoch_hash = Some(Hash32([12; 32]));
        assert!(!transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &wrong).unwrap());
        wrong = successor.clone();
        wrong.mode = EpochMode::Recovery;
        assert!(!transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &wrong).unwrap());
        wrong = successor;
        wrong.world_id = WorldId([12; 32]);
        assert!(!transfer_allows_inbound_epoch(&transfer(TransferPhase::Committed), &old, &wrong).unwrap());
    }
}

#[cfg(test)]
#[path = "daemon_protocol_tests.rs"]
mod protocol_acceptance_tests;
