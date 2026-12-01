mod daemon;
mod exclusive_turn_reference;
mod invite;
mod ownerless_authority;
mod ownerless_creation;
mod reference_channel;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::{path::PathBuf, str::FromStr};
use swarm_cli::game_route_api::{call_live_daemon, GameRouteApiOperation, GameRouteApiReply, GameRouteStatusV1};
use swarm_cli::live_runtime_registry::LiveFabricRuntimeRegistry;
use swarm_cli::migration::{self, RuntimeLaunchConfig, TransferPrepareResult};
use swarm_cli::server_mods;
use swarm_cli::{
    host_readiness, hosting_budget,
    support_metrics::{self, Metric},
    world_genesis,
};
use swarm_core::{
    create_world_genesis_with_fingerprint, random_nonce, sign_world_config, verify_membership_signature,
    verify_snapshot_signature, DataPaths, PeerIdentity,
};
use swarm_protocol::{
    AuthorityPolicyV1, EpochMode, InviteV1, JoinRequestV1, LeaveRequestV1, MembershipPolicyV1, MembershipRecordV1,
    PeerId, RuntimeCompatibilityManifestV1, WorldConfigV1, WorldDescriptorV1, WorldId, WorldMemberV1,
    WorldSafetyLevelV1, WorldVisibilityV1, PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION,
};
use swarm_storage::{SnapshotContext, Storage, StorageError, WorldMetadataV1};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "swarmcraft", version, about = "Decentralized persistence for Minecraft worlds")]
struct Cli {
    /// Override the standard OS-local SwarmCraft data directory.
    #[arg(long, global = true, env = "SWARMCRAFT_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Explicit local operational metrics and redacted support report.
    Support {
        #[command(subcommand)]
        command: support_metrics::SupportCommand,
    },
    /// Explicit signed application update delivery; never executes installers.
    Update {
        #[command(subcommand)]
        command: swarm_cli::updates::UpdateCommand,
    },
    /// Check the local profile before a supported upgrade or rollback.
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Initialize local storage and peer identity.
    Init,
    /// Display this device's persistent cryptographic peer identity.
    Identity,
    /// Read the existing transport peer ID (for private relay allowlists).
    TransportId,
    /// Run the authenticated replication coordinator and migration supervisor.
    Daemon {
        #[arg(long, default_value = "/ip4/0.0.0.0/udp/0/quic-v1")]
        listen: String,
        /// Explicit application peer transport hints (not bootstrap infrastructure or Minecraft endpoints).
        /// Every dial still requires connection-bound PeerHello, canonical membership and live quorum.
        #[arg(long = "peer")]
        peer_addrs: Vec<String>,
        /// Run only authenticated replication and voting; never supervise or launch Minecraft.
        #[arg(long)]
        replica_only: bool,
        // Process tests that exercise consensus/permits, not the runtime,
        // must never implicitly spawn a JVM under the real OS account.
        #[cfg(debug_assertions)]
        #[arg(long, hide = true, conflicts_with = "replica_only")]
        test_consensus_only: bool,
    },
    /// Offline ownerless/no-OP creation certificates; cannot create or activate playable worlds.
    Ownerless {
        #[command(subcommand)]
        command: ownerless_creation::OwnerlessCommand,
    },
    /// Isolated signed two-device reference journal; never a playable world or runtime permit.
    ExclusiveTurn {
        #[command(subcommand)]
        command: exclusive_turn_reference::ExclusiveTurnCommand,
    },
    /// Manage replicated worlds.
    World {
        #[command(subcommand)]
        command: WorldCommand,
    },
    /// Deliberate encrypted checkpoint transport; never grants host authority.
    Backup {
        #[command(subcommand)]
        command: BackupCommand,
    },
    /// Create signed world invitations.
    Invite {
        #[command(subcommand)]
        command: InviteCommand,
    },
    /// Manage local contacts without granting or revoking world membership.
    Contact {
        #[command(subcommand)]
        command: ContactCommand,
    },
    /// Display the authorized peers for a world.
    Peers { world: String },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProfileTarget {
    Current,
    #[value(name = "published-0.5.0")]
    Published050,
    #[value(name = "published-0.5.1")]
    Published051,
}

#[derive(Debug, Subcommand)]
enum ProfileCommand {
    /// Read-only compatibility preflight; no recovery or identity creation.
    Check {
        #[arg(long, value_enum, default_value = "current")]
        target: ProfileTarget,
    },
}

#[derive(Debug, Subcommand)]
enum BackupCommand {
    /// Generate a private random 32-byte key file. Keep it separate from the bundle.
    Keygen {
        #[arg(long)]
        destination: PathBuf,
    },
    /// Export one exact verified checkpoint and its signed history to an encrypted file.
    Export {
        world: String,
        #[arg(long)]
        checkpoint: String,
        #[arg(long)]
        acknowledge_conflicts: Option<String>,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        destination: PathBuf,
    },
    /// Verify a completed bundle and restore files outside SwarmCraft storage.
    Import {
        #[arg(long)]
        expected_world: String,
        #[arg(long)]
        expected_checkpoint: String,
        #[arg(long)]
        key_file: PathBuf,
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        confirm_data_only: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ContactCommand {
    /// Add a verified peer ID/public-key pair to the local contact list.
    Add {
        peer: String,
        #[arg(long)]
        public_key: String,
        #[arg(long)]
        label: String,
    },
    /// List local contacts and locally known shared worlds, not live access.
    List,
    /// Forget a local contact by peer ID. Does not alter signed membership.
    Remove { peer: String },
    /// Read local presence settings and contact cards.
    Settings,
    /// Globally show or hide consented presence. Hidden is the default.
    PresenceMode {
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Explicitly grant or withdraw presence sharing for one contact.
    SharePresence {
        peer: String,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Request a fresh nonce-bound presence observation, never infer offline.
    Presence {
        peer: String,
        #[arg(long = "bootstrap")]
        bootstrap: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum InviteCommand {
    /// Create a reusable bearer invitation, valid until expiry while this peer remains current authority.
    Create {
        world: String,
        #[arg(long, default_value_t = 60)]
        expires_minutes: u64,
        #[arg(long = "bootstrap")]
        bootstrap_addrs: Vec<String>,
    },
    /// Inspect a signed invite without printing the bearer token or bootstrap hints.
    Inspect {
        invite: String,
        #[arg(long)]
        json: bool,
    },
    /// Revoke an invite locally as its current issuer, before a durable membership prepare.
    Revoke {
        invite: String,
        #[arg(long)]
        expected_world: Option<String>,
        #[arg(long)]
        expected_invite_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum HostingCommand {
    /// Inspect this device's voluntary hosting preference and current memory eligibility, not a signed authority grant.
    Status {
        world: String,
        #[arg(long)]
        json: bool,
    },
    /// Explicitly select a Java server heap budget; zero withdraws consent and leaves this device player-only.
    Set {
        world: String,
        #[arg(long)]
        heap_mib: u64,
        /// CPU-equivalent limit: 1000 millicores = one logical CPU. Zero only with zero heap.
        #[arg(long)]
        cpu_millicores: Option<u64>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum WorldCommand {
    /// Create a world identity and local durable metadata.
    Create {
        /// Ownerless mode is not playable yet; use the offline ownerless creation workflow.
        #[arg(long)]
        ownerless: bool,
        #[arg(long)]
        name: String,
        #[arg(long)]
        minecraft: String,
        #[arg(long, default_value = "unknown")]
        fabric_loader: String,
        /// Legacy exact compatibility material retained for CLI compatibility. Prefer the canonical manifest shown by `world compatibility`.
        #[arg(long, default_value = "vanilla-fabric")]
        compatibility: String,
        /// Exact third-party Fabric server mods to bind into this world runtime profile.
        #[arg(long = "server-mod")]
        server_mod: Vec<PathBuf>,
        /// private, unlisted, or public.
        #[arg(long, default_value = "private")]
        visibility: String,
        /// Optional broad region disclosed by a signed public/unlisted listing.
        #[arg(long)]
        region: Option<String>,
        /// Optional two/three-letter language code disclosed in the signed listing.
        #[arg(long)]
        language: Option<String>,
    },
    /// Explicitly manage this device's per-world local hosting preference, never world authority.
    Hosting {
        #[command(subcommand)]
        command: HostingCommand,
    },
    /// Stage a signed authority-mediated join request from a scinvite token.
    Join {
        invite: String,
        /// Request host-candidate membership. This never enables hosting, grants a lease or accepts EULA.
        #[arg(long)]
        host_candidate: bool,
    },
    /// Stage a signed authority-mediated leave request without deleting replicated data.
    Leave { world: String },
    /// Stage a joint-quorum retirement of a lost non-authority device.
    RetireDevice {
        world: String,
        peer: String,
        #[arg(long)]
        expected_membership: String,
        #[arg(long)]
        expected_epoch: u64,
        #[arg(long)]
        expected_fence: u64,
        #[arg(long)]
        expected_checkpoint: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Review the verified local signed governance history; never grants administration rights.
    Governance { world: String },
    /// Inspect or explicitly pause/resume this device's discovery publication; no signed visibility change.
    DiscoveryListing {
        world: String,
        #[arg(long)]
        paused: Option<bool>,
    },
    /// List locally known worlds.
    List,
    /// Show local world and snapshot status.
    Status { world: String },
    /// Configure the local Minecraft/Fabric runtime used by recovery, transfer, and wake orchestration.
    RuntimeConfigure {
        world: String,
        #[arg(long, default_value = "java")]
        java: PathBuf,
        #[arg(long)]
        server_jar: PathBuf,
        #[arg(long)]
        mod_jar: PathBuf,
        #[arg(long)]
        accept_eula: bool,
        #[arg(long)]
        game_endpoint: Option<String>,
    },
    /// Show machine-readable migration/runtime state for Desktop or operators.
    MigrationStatus {
        world: String,
        #[arg(long)]
        json: bool,
    },
    /// Select the ONE active local Minecraft gateway world. This reserves a
    /// stable loopback port; it does not assert that any host is ready.
    GameRouteSelect { world: String },
    /// Ask the LIVE daemon for a freshly verified signed route, never a
    /// persisted migration Ready or configured Minecraft endpoint.
    GameRouteStatus {
        world: String,
        #[arg(long)]
        json: bool,
    },
    /// Show the authoritative backend answer to whether this device may safely shut down.
    HostReadiness {
        world: String,
        #[arg(long)]
        json: bool,
    },
    /// Request a safe stop. Success is reported only after the Fabric save barrier, final checkpoint and durable sleep record complete.
    Stop { world: String },
    /// Preserve a definitely stopped, unconfirmed runtime without changing signed history. Requires player-only preference.
    ArchiveUnconfirmedRuntime {
        world: String,
        #[arg(long)]
        confirm_unconfirmed_data: bool,
        #[arg(long)]
        json: bool,
    },
    /// Request a safe wake of a sleeping world. Multi-member wake requires a sleep-bound surviving quorum transition.
    Wake { world: String },
    /// Request a final checkpoint and prepare a manual authority transfer.
    TransferPrepare { world: String, to: String },
    /// Request a daemon-driven transfer for the exact displayed source epoch.
    TransferStart { world: String, to: String, source_epoch: u64 },
    /// Read durable local handoff progress; never grants shutdown or game access.
    TransferStatus { world: String },
    /// Export the locally durable signed transfer token.
    TransferExport { world: String },
    /// Accept a prepared transfer as its target and print the accepted token.
    TransferAccept { world: String, token: String },
    /// Commit an accepted transfer as the current authority and print the committed token.
    TransferCommit { world: String, token: String },
    /// Activate a committed transfer as the target and print the signed successor epoch token.
    TransferActivate { world: String, token: String },
    /// Observe the signed successor epoch on another quorum peer.
    TransferObserve { world: String, token: String },
    /// Inspect the canonical execution compatibility manifest and authority eligibility.
    Compatibility { world: String },
    /// Inspect local third-party server mods against the canonical world runtime profile.
    ModsStatus {
        world: String,
        #[arg(long)]
        json: bool,
    },
    /// Add the exact locally supplied JAR for a canonical server-mod requirement.
    ModsAdd { world: String, jar: PathBuf },
    /// Remove a locally installed third-party server mod by Fabric mod ID.
    ModsRemove { world: String, mod_id: String },
    /// Print the persistent per-world third-party server mods directory.
    ModsPath { world: String },
    /// Enable or disable background replica seeding while Minecraft is off.
    Seed { world: String, enabled: bool },
    /// Replace this device's ordinary replica follow/window/rate policy.
    /// Defaults preserve existing automatic replication; UTC window is optional.
    ReplicaPolicy {
        world: String,
        #[arg(long, action = clap::ArgAction::Set, required = true)]
        follow: bool,
        /// Give this world's pulls a bounded preference over other worlds.
        #[arg(long)]
        hot: bool,
        /// Daily UTC window, HH:MM-HH:MM (start inclusive, end exclusive).
        #[arg(long)]
        utc_window: Option<String>,
        #[arg(long)]
        max_kib_per_second: Option<u32>,
    },
    /// Inspect local replica policy, quota and checkpoint (not remote durability).
    ReplicaStatus { world: String },
    /// List preserved conflicting solo-history branches requiring manual resolution.
    Conflicts { world: String },
    /// Create and commit a signed snapshot from a quiescent directory.
    Snapshot {
        world: String,
        source: PathBuf,
        #[arg(long, default_value_t = 0)]
        epoch: u64,
        #[arg(long, default_value_t = 0)]
        sequence: u64,
    },
    /// List committed snapshots.
    Snapshots { world: String },
    /// Inspect local payload quota, actual disk headroom, and recovery guidance.
    StorageStatus { world: String },
    /// Set a local world storage admission policy, not a signed world configuration.
    StoragePolicy {
        world: String,
        #[arg(long, conflicts_with = "unlimited", required_unless_present = "unlimited")]
        max_world_bytes: Option<u64>,
        #[arg(long, conflicts_with = "max_world_bytes")]
        unlimited: bool,
        #[arg(long, default_value_t = swarm_storage::space::DEFAULT_FREE_RESERVE_BYTES)]
        reserve_free_bytes: u64,
    },
    /// Reclaim unreferenced complete blobs only; preserve every committed checkpoint.
    StorageCleanup {
        world: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Verify blob hashes, state root, and authority signature for one or all snapshots.
    Verify {
        world: String,
        #[arg(long)]
        snapshot: Option<u64>,
    },
    /// Restore a selected snapshot into a normal Minecraft world folder.
    Recover { world: String, snapshot: u64, destination: PathBuf },
    /// Export the newest valid snapshot as a normal Minecraft world folder.
    Export { world: String, destination: PathBuf },
    /// Review locally retained signed checkpoints and conflicting branch evidence.
    RecoveryReview { world: String },
    /// Export one exact certified checkpoint to a fresh directory outside the data root.
    RecoveryExport {
        world: String,
        #[arg(long)]
        checkpoint: String,
        #[arg(long)]
        acknowledge_conflicts: Option<String>,
        #[arg(long)]
        destination: PathBuf,
    },
    /// Export a signed solo branch's evidence, or its exact local head files if available.
    ConflictExport {
        world: String,
        #[arg(long)]
        branch: String,
        #[arg(long)]
        acknowledge_conflicts: String,
        #[arg(long)]
        evidence_only: bool,
        #[arg(long)]
        destination: PathBuf,
    },
    /// Create a separate private world from the exact locally verified checkpoint, without recovering original authority.
    RecoverCopy {
        world: String,
        /// Exact checkpoint manifest hash from recovery review.
        #[arg(long)]
        checkpoint: String,
        /// Exact reviewed conflict-set digest; the original remains fenced.
        #[arg(long)]
        acknowledge_conflicts: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// Confirm that this creates a new world ID and cannot restore the original world.
        #[arg(long)]
        confirm_new_identity: bool,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(swarm_cli::exclusive_turn_process_probe::fabric::WORKER_ARGUMENT))
    {
        // Not a public runtime launcher. The worker only runs in a mapped
        // PID-1, loopback-only namespace behind the parent's start gate.
        anyhow::ensure!(std::env::args_os().count() == 2, "invalid isolated Fabric worker invocation");
        return swarm_cli::exclusive_turn_process_probe::fabric::worker_entry();
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        // stdout is the CLI result stream (including strict JSON consumed by
        // native Desktop IPC). Diagnostic warnings must never corrupt it.
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let paths = match cli.data_dir {
        Some(root) => DataPaths::from_root(root),
        None => DataPaths::discover()?,
    };
    // Keygen and data-only backup import must not even open the
    // recipient's existing canonical store (opening can resume transactions).
    let command = match cli.command {
        Command::Support { command } => return support_metrics::run(&paths, command),
        Command::Ownerless { command } => return ownerless_creation::run(&paths, command),
        Command::ExclusiveTurn { command } => return exclusive_turn_reference::run(&paths, command),
        Command::World { command: WorldCommand::Create { ownerless: true, .. } } => {
            bail!("ownerless runtime activation is not supported; use swarmcraft ownerless draft/inspect/approve/assemble/verify. No world created");
        }

        Command::Update { command } => {
            let metric = match &command {
                swarm_cli::updates::UpdateCommand::Check { .. } => Some(Metric::UpdateCheck),
                swarm_cli::updates::UpdateCommand::Stage { .. } => Some(Metric::UpdateStage),
                _ => None,
            };
            return if let Some(metric) = metric {
                support_metrics::measure(&paths, metric, || swarm_cli::updates::run(&paths, command))
            } else {
                swarm_cli::updates::run(&paths, command)
            };
        }
        Command::Backup { command } => {
            let metric = match &command {
                BackupCommand::Export { .. } => Some(Metric::BackupExport),
                BackupCommand::Import { .. } => Some(Metric::BackupImport),
                _ => None,
            };
            return if let Some(metric) = metric {
                support_metrics::measure(&paths, metric, || handle_backup(command, &paths))
            } else {
                handle_backup(command, &paths)
            };
        }
        Command::Profile { command: ProfileCommand::Check { target } } => {
            let report = match target {
                ProfileTarget::Current => swarm_storage::profile::inspect(&paths.root)?,
                ProfileTarget::Published050 | ProfileTarget::Published051 => {
                    swarm_storage::profile::check_historical_target(&paths.root)?
                }
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }

        other => other,
    };
    let storage = if matches!(&command, Command::Daemon { .. } | Command::Init) {
        support_metrics::measure(&paths, Metric::StorageOpen, || Storage::open(paths.root.clone()))?
    } else {
        Storage::open(paths.root.clone())?
    };

    match command {
        Command::Init => {
            paths.ensure()?;
            let identity = PeerIdentity::load_or_create(&paths)?;
            println!("SwarmCraft initialized");
            println!("Data: {}", paths.root.display());
            println!("Peer ID: {}", identity.peer_id());
            println!("Protocol: {}", PROTOCOL_VERSION);
            println!("Storage schema: {}", STORAGE_SCHEMA_VERSION);
        }
        Command::Identity => {
            let identity = PeerIdentity::load_or_create(&paths)?;
            println!("Peer ID: {}", identity.peer_id());
            println!("Public key: {}", hex_string(&identity.public_key()));
        }
        Command::TransportId => {
            println!("{}", swarm_network::read_transport_peer_id(&paths.transport_key())?);
        }
        Command::Daemon {
            listen,
            peer_addrs,
            replica_only,
            #[cfg(debug_assertions)]
            test_consensus_only,
        } => {
            #[cfg(debug_assertions)]
            let supervise_runtime = !replica_only && !test_consensus_only;
            #[cfg(not(debug_assertions))]
            let supervise_runtime = !replica_only;
            #[cfg(debug_assertions)]
            if test_consensus_only {
                info!("consensus-only test daemon: runtime supervisor disabled; no Minecraft qualification");
            }
            // The profile lives for the entire daemon, across all worlds in
            // this data root. It does not synthesize consent or change roles.
            let _replica_profile = if replica_only {
                let profile = hosting_budget::begin_replica_only(&paths)?;
                for metadata in storage.list_worlds()? {
                    swarm_cli::authority_permit::clear_permit(&paths, metadata.world_id)?;
                    host_readiness::invalidate_runtime_verification(&paths, metadata.world_id)?;
                    host_readiness::invalidate_cached_readiness(&paths, metadata.world_id)?;
                }
                info!("replica-only profile: authenticated storage/voting enabled; Minecraft hosting disabled");
                Some(profile)
            } else {
                None
            };
            invite::configure_connectivity_snapshot(&paths);
            support_metrics::start_background(&paths);
            let runtime = tokio::runtime::Runtime::new()?;
            support_metrics::measure(&paths, Metric::DaemonExit, || {
                runtime.block_on(async {
                    let live_runtime_registry = LiveFabricRuntimeRegistry::default();
                    let supervisor = supervise_runtime
                        .then(|| tokio::spawn(migration::supervise(paths.clone(), live_runtime_registry.clone())));
                    let result = daemon::run(&paths, &storage, &listen, &peer_addrs, live_runtime_registry).await;
                    if let Some(supervisor) = supervisor {
                        supervisor.abort();
                    }
                    result
                })
            })?;
        }
        Command::World { command } => {
            let metric = match &command {
                WorldCommand::Verify { .. } => Some(Metric::CheckpointVerify),
                WorldCommand::Recover { .. }
                | WorldCommand::Export { .. }
                | WorldCommand::RecoveryExport { .. }
                | WorldCommand::RecoverCopy { .. } => Some(Metric::CheckpointRestore),
                WorldCommand::ConflictExport { .. } => Some(Metric::ConflictExport),
                WorldCommand::Snapshot { .. } => Some(Metric::CheckpointPublication),
                WorldCommand::DiscoveryListing { paused: Some(_), .. } => Some(Metric::DiscoveryPreference),
                _ => None,
            };
            if let Some(metric) = metric {
                support_metrics::measure(&paths, metric, || handle_world(command, &paths, &storage))?;
            } else {
                handle_world(command, &paths, &storage)?;
            }
        }
        Command::Support { .. } => unreachable!("support reports never open canonical storage"),
        Command::Ownerless { .. } => unreachable!("ownerless creation never opens canonical storage"),
        Command::ExclusiveTurn { .. } => unreachable!("exclusive-turn reference never opens canonical storage"),
        Command::Update { .. } => unreachable!("updates never open canonical storage"),
        Command::Profile { .. } => unreachable!("profile checks are handled before storage opens"),
        Command::Backup { .. } => unreachable!("backup commands are handled before canonical storage opens"),
        Command::Invite { command } => handle_invite(command, &paths, &storage)?,
        Command::Contact { command } => match command {
            ContactCommand::Add { peer, public_key, label } => {
                let contact = swarm_cli::discovery::add_friend(&paths, &peer, &public_key, &label)?;
                println!("{}", serde_json::to_string_pretty(&contact)?);
            }
            ContactCommand::List => {
                println!("{}", serde_json::to_string_pretty(&swarm_cli::discovery::list_friends(&paths)?)?);
            }
            ContactCommand::Remove { peer } => {
                let removed = swarm_cli::discovery::remove_friend(&paths, &peer)?;
                println!("{}", serde_json::json!({"removed": removed, "world_membership_changed": false}));
            }
            ContactCommand::Settings => {
                println!("{}", serde_json::to_string_pretty(&swarm_cli::discovery::friend_settings(&paths)?)?);
            }
            ContactCommand::PresenceMode { enabled } => {
                swarm_cli::discovery::set_friend_presence_enabled(&paths, enabled)?;
                println!("{}", serde_json::to_string_pretty(&swarm_cli::discovery::friend_settings(&paths)?)?);
            }
            ContactCommand::SharePresence { peer, enabled } => {
                swarm_cli::discovery::set_friend_presence_sharing(&paths, &peer, enabled)?;
                println!("{}", serde_json::to_string_pretty(&swarm_cli::discovery::friend_settings(&paths)?)?);
            }
            ContactCommand::Presence { peer, bootstrap } => {
                let peer = peer.parse().context("invalid friend peer ID")?;
                let report = tokio::runtime::Runtime::new()?
                    .block_on(swarm_cli::discovery::friend_presence(&paths, peer, &bootstrap))?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        },
        Command::Peers { world } => show_peers(parse_world(&world)?, &storage)?,
    }
    Ok(())
}

fn handle_backup(command: BackupCommand, paths: &DataPaths) -> Result<()> {
    use swarm_cli::checkpoint_backup::{self, BackupExportRequest, BackupImportRequest};
    match command {
        BackupCommand::Keygen { destination } => {
            let key_file = checkpoint_backup::generate_key(paths, &destination)?;
            println!("{}", serde_json::json!({"key_file": key_file, "keep_separate_from_bundle": true}));
        }
        BackupCommand::Export { world, checkpoint, acknowledge_conflicts, key_file, destination } => {
            let result = checkpoint_backup::export(
                paths,
                &BackupExportRequest {
                    world: parse_world(&world)?,
                    checkpoint: checkpoint.parse()?,
                    acknowledged_conflicts: acknowledge_conflicts.map(|hash| hash.parse()).transpose()?,
                    key_file: &key_file,
                    destination: &destination,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        BackupCommand::Import {
            expected_world,
            expected_checkpoint,
            key_file,
            bundle,
            destination,
            confirm_data_only,
        } => {
            let result = checkpoint_backup::import(
                paths,
                &BackupImportRequest {
                    expected_world: parse_world(&expected_world)?,
                    expected_checkpoint: expected_checkpoint.parse()?,
                    key_file: &key_file,
                    bundle: &bundle,
                    destination: &destination,
                    confirm_data_only,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
    }
    Ok(())
}

fn handle_world(command: WorldCommand, paths: &DataPaths, storage: &Storage) -> Result<()> {
    match command {
        WorldCommand::Create {
            ownerless,
            name,
            minecraft,
            fabric_loader,
            compatibility,
            server_mod,
            visibility,
            region,
            language,
        } => {
            anyhow::ensure!(!ownerless, "ownerless runtime activation is unsupported");
            let visibility = parse_visibility(&visibility)?;
            let presentation = swarm_protocol::new_listing_presentation(
                name.clone(),
                visibility,
                region.as_deref(),
                language.as_deref(),
            )
            .map_err(anyhow::Error::msg)?;
            let identity = PeerIdentity::load_or_create(paths)?;
            // The legacy compatibility text is retained only as a CLI compatibility input.
            // It is not a physical server-mod requirement and must never make a clean world
            // appear to be missing a fictional JAR.
            let _legacy_compatibility = compatibility;
            let required_server_mods = server_mods::requirements_from_jars(&server_mod)?;
            let manifest = RuntimeCompatibilityManifestV1 {
                minecraft_version: minecraft.clone(),
                loader_id: "fabric".into(),
                loader_version: fabric_loader.clone(),
                swarmcraft_protocol_version: PROTOCOL_VERSION,
                fabric_adapter_version: env!("CARGO_PKG_VERSION").into(),
                required_server_mods,
                required_client_mods: Vec::new(),
                datapacks: Vec::new(),
            };
            let fingerprint = manifest.fingerprint()?;
            let (world_id, genesis) =
                create_world_genesis_with_fingerprint(&identity, minecraft, fabric_loader, fingerprint)?;
            storage.create_world(&WorldMetadataV1 {
                storage_schema_version: STORAGE_SCHEMA_VERSION,
                display_name: name.clone(),
                world_id,
                genesis: genesis.clone(),
            })?;
            let descriptor = WorldDescriptorV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id,
                compatibility_fingerprint: genesis.compatibility_fingerprint,
                members: vec![local_member(&identity)],
                preferred_replication_factor: 2,
            };
            storage.save_world_descriptor(&descriptor)?;
            // Seed an initial empty canonical snapshot. The shared authority runtime restores this
            // empty directory and Minecraft creates the actual world on first launch; from then on
            // all state is checkpointed through the normal canonical snapshot path.
            let initial_source = paths.root.join("initial-world").join(world_id.to_hex());
            std::fs::create_dir_all(&initial_source)?;
            let mut initial_snapshot = storage.snapshot_directory(
                &initial_source,
                swarm_storage::SnapshotContext {
                    world: world_id,
                    snapshot_number: 1,
                    epoch: world_genesis::GENESIS_EPOCH,
                    sequence: 1,
                    previous_snapshot_hash: None,
                    authority_peer_id: identity.peer_id(),
                    authority_public_key: identity.public_key(),
                },
            )?;
            identity.sign_snapshot(&mut initial_snapshot)?;
            storage.commit_snapshot(&initial_snapshot)?;
            let _ = std::fs::remove_dir_all(&initial_source);
            world_genesis::establish_initial_epoch(storage, &identity, &initial_snapshot)?;

            let mut membership = MembershipRecordV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id,
                epoch: world_genesis::GENESIS_EPOCH,
                sequence: 0,
                previous_membership_hash: None,
                members: descriptor.members.clone(),
                authority_peer_id: identity.peer_id(),
                authority_public_key: identity.public_key(),
                signature: Vec::new(),
            };
            identity.sign_membership(&mut membership)?;
            storage.save_membership_record(&membership)?;
            let mut config = WorldConfigV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id,
                sequence: 1,
                previous_config_hash: None,
                compatibility: manifest,
                visibility,
                authority_policy: AuthorityPolicyV1 {
                    allow_solo_advancement: true,
                    preferred_replication_factor: descriptor.preferred_replication_factor,
                },
                membership_policy: MembershipPolicyV1::InviteOnly,
                presentation,
                authority_peer_id: identity.peer_id(),
                authority_public_key: identity.public_key(),
                signature: Vec::new(),
            };
            sign_world_config(&identity, &mut config)?;
            storage.save_world_config(&config)?;

            for source in &server_mod {
                server_mods::add_local_mod(paths, world_id, &config.compatibility, source)?;
            }
            println!("Created world: {name}");
            println!("World ID: {world_id}");
        }
        WorldCommand::Join { invite: value, host_candidate } => {
            let invite = invite::decode(&value)?;
            let identity = PeerIdentity::load_or_create(paths)?;
            match storage.load_world(invite.world_id) {
                Ok(metadata) => {
                    if metadata.genesis != invite.genesis {
                        bail!("invite conflicts with the existing local world genesis");
                    }
                    match storage.load_membership_record(invite.world_id) {
                        Ok(committed) => {
                            verify_membership_signature(&committed)?;
                            if committed.members.iter().any(|member| {
                                member.peer_id == identity.peer_id()
                                    && member.public_key == identity.public_key()
                                    && !member.banned
                            }) {
                                println!("Already a signed member of: {}", invite.display_name);
                                println!("World ID: {}", invite.world_id);
                                return Ok(());
                            }
                            bail!("existing local membership must be resolved before rejoining; no signed records were changed");
                        }
                        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                    match storage.load_pending_join(invite.world_id) {
                        Ok(pending) => {
                            if pending.invite == invite
                                && pending.joining_member.peer_id == identity.peer_id()
                                && pending.joining_member.public_key == identity.public_key()
                                && pending.joining_member.authority_eligible == host_candidate
                            {
                                println!("Join request already staged for: {}", invite.display_name);
                                println!("World ID: {}", invite.world_id);
                                return Ok(());
                            }
                            swarm_core::lifecycle::verify_join_request_signature(&pending)?;
                            swarm_core::verify_invite_signature(&pending.invite)?;
                            let mut replacement = JoinRequestV1 {
                                protocol_version: PROTOCOL_VERSION,
                                world_id: invite.world_id,
                                invite: invite.clone(),
                                joining_member: if host_candidate {
                                    local_member(&identity)
                                } else {
                                    local_storage_member(&identity)
                                },
                                nonce: random_nonce(),
                                signature: Vec::new(),
                            };
                            identity.sign_join_request(&mut replacement)?;
                            storage.replace_denied_pending_join(&pending, &replacement).context(
                                "a pending request can only refresh an expired/denied invitation for the same issuer and signed membership role; no durable membership decision may exist"
                            )?;
                            println!("Join request refreshed for: {}", invite.display_name);
                            println!("World ID: {}", invite.world_id);
                            println!("Waiting for signed membership approval.");
                            return Ok(());
                        }
                        Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(StorageError::WorldNotFound(_)) => storage.create_world(&WorldMetadataV1 {
                    storage_schema_version: STORAGE_SCHEMA_VERSION,
                    display_name: invite.display_name.clone(),
                    world_id: invite.world_id,
                    genesis: invite.genesis.clone(),
                })?,
                Err(error) => return Err(error.into()),
            }
            let descriptor = WorldDescriptorV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: invite.world_id,
                compatibility_fingerprint: invite.genesis.compatibility_fingerprint,
                members: vec![WorldMemberV1 {
                    peer_id: invite.inviter_peer_id,
                    public_key: invite.inviter_public_key,
                    authority_eligible: true,
                    banned: false,
                }],
                preferred_replication_factor: 2,
            };
            storage.save_world_descriptor(&descriptor)?;
            let mut request = JoinRequestV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: invite.world_id,
                invite: invite.clone(),
                joining_member: if host_candidate { local_member(&identity) } else { local_storage_member(&identity) },
                nonce: random_nonce(),
                signature: Vec::new(),
            };
            identity.sign_join_request(&mut request)?;
            storage.save_pending_join(&request)?;
            println!("Join request staged for: {}", invite.display_name);
            println!("World ID: {}", invite.world_id);
            println!("Run `swarmcraft daemon` to contact the authority and complete membership.");
            if !invite.bootstrap_addrs.is_empty() {
                println!("Bootstrap addresses: {}", invite.bootstrap_addrs.join(", "));
            }
        }
        WorldCommand::Leave { world } => {
            let world = parse_world(&world)?;
            let identity = PeerIdentity::load_or_create(paths)?;
            let descriptor = storage.load_world_descriptor(world)?;
            let local = descriptor.member(identity.peer_id()).context("this peer is not an authorized world member")?;
            if local.banned || local.public_key != identity.public_key() {
                bail!("local identity does not match canonical membership");
            }
            let membership = storage.load_membership_record(world)?;
            verify_membership_signature(&membership)?;
            if membership.authority_peer_id == identity.peer_id() {
                bail!("the current authority must transfer authority before leaving");
            }
            let mut request = LeaveRequestV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: world,
                membership_hash: membership.record_hash()?,
                leaving_peer_id: identity.peer_id(),
                leaving_public_key: identity.public_key(),
                nonce: random_nonce(),
                signature: Vec::new(),
            };
            identity.sign_leave_request(&mut request)?;
            storage.save_pending_leave(&request)?;
            println!("Leave request staged for {world}; replicated snapshots remain on disk.");
            println!("Run `swarmcraft daemon` to have the current authority commit the membership change.");
        }
        WorldCommand::List => {
            let worlds = storage.list_worlds()?;
            if worlds.is_empty() {
                println!("No local worlds.");
            }
            for world in worlds {
                let snapshots = storage.list_snapshots(world.world_id)?.len();
                println!("{}  {}  snapshots={}", world.world_id, world.display_name, snapshots);
            }
        }
        WorldCommand::RetireDevice {
            world,
            peer,
            expected_membership,
            expected_epoch,
            expected_fence,
            expected_checkpoint,
            confirm,
        } => {
            if !confirm {
                bail!("retirement requires --confirm; the retired identity cannot rejoin through a V1 invitation");
            }
            let world = parse_world(&world)?;
            let identity = PeerIdentity::load_existing(paths)?;
            let result = swarm_cli::device_retirement::stage_device_retirement(
                storage,
                &identity,
                swarm_cli::device_retirement::RetirementRequest {
                    world,
                    peer: peer.parse().context("invalid device peer ID")?,
                    membership_hash: expected_membership.parse().context("invalid membership hash")?,
                    epoch: expected_epoch,
                    fencing_token: expected_fence,
                    checkpoint_hash: expected_checkpoint.parse().context("invalid checkpoint hash")?,
                },
            )?;
            println!("Retirement staged; NOT committed");
            println!("Proposal: {}", result.proposal_hash()?);
            println!("Device: {}", result.retired_device().context("invalid retirement shape")?);
            println!(
                "The daemon must obtain both old and new signed voter majorities. No authority or save was changed."
            );
        }
        WorldCommand::Governance { world } => {
            let world = parse_world(&world)?;
            let identity = PeerIdentity::load_existing(paths)?;
            let review = swarm_cli::historical_authority::review_world_governance(storage, &identity, world)?;
            println!("{}", serde_json::to_string_pretty(&review)?);
        }
        WorldCommand::DiscoveryListing { world, paused } => {
            let world = parse_world(&world)?;
            storage.load_world(world)?;
            if let Some(paused) = paused {
                storage.set_discovery_listing_paused(world, paused)?;
            }
            let signed_visibility = match storage.load_world_config(world) {
                Ok(config)
                    if config.world_id == world && swarm_core::verify_world_config_signature(&config).is_ok() =>
                {
                    match config.visibility {
                        WorldVisibilityV1::Private => "private",
                        WorldVisibilityV1::Unlisted => "unlisted",
                        WorldVisibilityV1::Public => "public",
                    }
                }
                _ => "unknown",
            };
            println!(
                "{}",
                serde_json::json!({
                    "world_id": world.to_string(),
                    "locally_paused": storage.discovery_listing_paused(world)?,
                    "signed_visibility": signed_visibility,
                    "signed_visibility_changed": false,
                    "world_membership_changed": false,
                })
            );
        }
        WorldCommand::Status { world } => {
            let world = parse_world(&world)?;
            let metadata = storage.load_world(world)?;
            let latest = storage.latest_snapshot(world)?;
            println!("World: {}", metadata.display_name);
            println!("World ID: {world}");
            println!("Minecraft: {}", metadata.genesis.minecraft_version);
            println!("Fabric loader: {}", metadata.genesis.fabric_loader_version);
            println!("Compatibility: {}", metadata.genesis.compatibility_fingerprint);
            if let Ok(config) = storage.load_world_config(world) {
                if swarm_core::verify_world_config_signature(&config).is_ok() {
                    println!("Visibility: {:?}", config.visibility);
                    println!("Compatibility manifest: {}", config.compatibility_fingerprint()?);
                } else {
                    println!("Visibility: unknown (configuration signature not verified)");
                }
            } else {
                println!("Visibility: unknown (configuration not synchronized)");
            }
            if let Ok(descriptor) = storage.load_world_descriptor(world) {
                println!("Authorized peers: {}", descriptor.members.len());
                println!("Preferred replicas: {}", descriptor.preferred_replication_factor);
            }
            match storage.load_pending_join(world) {
                Ok(request) => {
                    let committed = storage.load_membership_record(world).is_ok_and(|membership| {
                        verify_membership_signature(&membership).is_ok()
                            && membership
                                .members
                                .iter()
                                .any(|member| member == &request.joining_member && !member.banned)
                    });
                    if committed {
                        println!("Membership: committed admission; local synchronization pending");
                    } else if let Some(reason) = storage.pending_join_denial(&request)? {
                        use swarm_storage::world::JoinDenialReason;
                        println!(
                            "Membership: pending; issuer reported {}",
                            match reason {
                                JoinDenialReason::Revoked => "invitation revoked",
                                JoinDenialReason::Expired => "invitation expired",
                            }
                        );
                    } else if invite::validate_invite_expiry(request.invite.expires_unix_ms, invite::unix_time_ms()?)
                        .is_err()
                    {
                        println!("Membership: pending; invitation expired, no new admission can begin");
                    } else {
                        println!("Membership: pending; waiting for signed membership approval");
                    }
                }
                Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let conflict = !storage.list_solo_conflicts(world)?.is_empty();
            let solo = storage.load_epoch_record(world).is_ok_and(|epoch| epoch.mode == EpochMode::Solo)
                || storage.load_solo_branch(world).is_ok();
            let safety = if conflict {
                WorldSafetyLevelV1::Conflict
            } else if solo {
                WorldSafetyLevelV1::SoloUnreplicated
            } else {
                WorldSafetyLevelV1::Canonical
            };
            println!("Safety: {:?}", safety);
            print_local_member_roles(storage, paths, world);
            if let Ok(membership) = storage.load_membership_record(world) {
                if verify_membership_signature(&membership).is_ok() {
                    println!("Signed membership hash: {}", membership.record_hash()?);
                    println!("Retired/banned identities: {}", membership.members.iter().filter(|m| m.banned).count());
                } else {
                    println!("Signed membership hash: Not verified");
                }
            }
            if let Ok(epoch) = storage.load_epoch_record(world) {
                if swarm_core::verify_signature(
                    epoch.authority_peer_id,
                    epoch.authority_public_key,
                    &epoch.signing_bytes()?,
                    &epoch.signature,
                )
                .is_ok()
                {
                    println!("Signed authority epoch: {}", epoch.epoch_number);
                    println!("Signed authority fence: {}", epoch.fencing_token);
                } else {
                    println!("Signed authority epoch: Not verified");
                    println!("Signed authority fence: Not verified");
                }
            }
            match storage.load_membership_promise(world) {
                Ok(promise) => {
                    if let Some(peer) = promise.proposal.retired_device() {
                        println!("Device retirement: Pending joint quorum for {peer}");
                    }
                }
                Err(StorageError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => println!("Device retirement: Not verified (unreadable membership prepare)"),
            }

            println!("Background seeding: {}", storage.background_seeding_enabled(world)?);
            if let Ok(status) = migration::load_migration_status(paths, world) {
                println!("Migration: {:?}", status.phase);
                println!("Runtime ready: {}", status.runtime_ready);
                if let Some(endpoint) = status.game_endpoint {
                    println!("Game endpoint: {endpoint}");
                }
                if let Some(reason) = status.failure_reason {
                    println!("Migration failure: {reason}");
                }
            }
            match latest {
                Some(snapshot) => {
                    println!("Latest snapshot: {}", snapshot.snapshot_number);
                    let checkpoint = host_readiness::CheckpointProgress::from_manifest(&snapshot)?;
                    println!("Checkpoint manifest: {}", checkpoint.manifest_hash);
                    if let Some(bytes) = checkpoint.logical_bytes {
                        println!("Checkpoint bytes: {bytes}");
                    }
                    println!("Epoch: {}", snapshot.epoch);
                    println!("Sequence: {}", snapshot.sequence);
                    println!("State root: {}", snapshot.state_root);
                    println!("Authority: {}", snapshot.authority_peer_id);
                }
                None => println!("Latest snapshot: none"),
            }
        }
        WorldCommand::RuntimeConfigure { world, java, server_jar, mod_jar, accept_eula, game_endpoint } => {
            let world = parse_world(&world)?;
            storage.load_world(world)?;
            if !accept_eula {
                bail!("runtime configuration requires explicit --accept-eula after reviewing Mojang's EULA");
            }
            migration::save_runtime_config(
                paths,
                world,
                &RuntimeLaunchConfig { java, server_jar, mod_jar, accept_eula, game_endpoint },
            )?;
            println!("Runtime orchestration configured for {world}.");
            println!("Recovery and committed transfer launches will now be supervised by `swarmcraft daemon`.");
        }
        WorldCommand::MigrationStatus { world, json } => {
            let world = parse_world(&world)?;
            let status = migration::load_migration_status(paths, world)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("World: {}", status.world_id);
                println!("Authority: {}", status.authority_peer_id.as_deref().unwrap_or("unknown"));
                println!("Epoch: {}", status.epoch.map_or_else(|| "unknown".into(), |value| value.to_string()));
                println!(
                    "Fencing token: {}",
                    status.fencing_token.map_or_else(|| "unknown".into(), |value| value.to_string())
                );
                println!("Phase: {:?}", status.phase);
                println!("Runtime ready: {}", status.runtime_ready);
                println!("Game endpoint: {}", status.game_endpoint.as_deref().unwrap_or("unpublished"));
                if let Some(reason) = status.failure_reason {
                    println!("Failure: {reason}");
                }
            }
        }
        WorldCommand::GameRouteSelect { world } => {
            let world = parse_world(&world)?;
            let runtime = tokio::runtime::Runtime::new()?;
            match runtime.block_on(call_live_daemon(paths, GameRouteApiOperation::Select, world))? {
                GameRouteApiReply::Selected => {
                    println!("Local gateway selected for {world}; live route is not yet verified.")
                }
                _ => bail!("live daemon cannot safely select the requested game gateway"),
            }
        }
        WorldCommand::GameRouteStatus { world, json } => {
            let world = parse_world(&world)?;
            let runtime = tokio::runtime::Runtime::new()?;
            let status = match runtime.block_on(call_live_daemon(paths, GameRouteApiOperation::Status, world))? {
                GameRouteApiReply::Status { value } => *value,
                _ => GameRouteStatusV1::unavailable(world),
            };
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else if status.route_verified {
                println!("Fresh signed Minecraft route: {}", status.local_gateway.as_deref().unwrap_or("unavailable"));
            } else {
                println!("Minecraft route unavailable for {world}; no cached fallback is permitted.");
                if let Some(reason) = status.diagnostic {
                    println!("Connection diagnostic: {}", serde_json::to_value(reason)?.as_str().unwrap_or("unknown"));
                }
            }
        }
        WorldCommand::Hosting { command } => match command {
            HostingCommand::Status { world, json } => {
                let world = parse_world(&world)?;
                storage.load_world(world)?;
                let readiness = hosting_budget::contribution_readiness(paths, world)?;
                print_local_hosting_readiness(&readiness, json)?;
            }
            HostingCommand::Set { world, heap_mib, cpu_millicores, json } => {
                let world = parse_world(&world)?;
                storage.load_world(world)?;
                let consent = hosting_budget::set_contribution_with_cpu(paths, world, heap_mib, cpu_millicores)?;
                let readiness = hosting_budget::contribution_readiness(paths, world)?;
                if !json {
                    println!(
                        "Local preference persisted: {} MiB Java heap (revision {})",
                        consent.heap_mib, consent.revision
                    );
                    if heap_mib == 0 {
                        println!("Player-only selected. Any active server must complete a separate safe save, stop, or fenced transfer.");
                    }
                }
                print_local_hosting_readiness(&readiness, json)?;
            }
        },
        WorldCommand::HostReadiness { world, json } => {
            let world = parse_world(&world)?;
            storage.load_world(world)?;
            let report = match host_readiness::load_host_readiness_report(paths, world) {
                Ok(report) => report,
                Err(error) => {
                    let identity = PeerIdentity::load_or_create(paths)?;
                    host_readiness::unknown_report(
                        world,
                        identity.peer_id(),
                        storage.load_epoch_record(world).ok().map(|epoch| epoch.authority_peer_id),
                        format!("Host-readiness service has not produced a fresh report yet: {error}"),
                    )
                }
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("Shutdown safety: {:?}", report.state);
                println!("Safe to shut down: {}", report.safe_to_shutdown);
                println!("{}", report.detail);
                if let Some(successor) = report.successor_peer_id {
                    println!("Automatic successor: {successor}");
                } else if let Some(candidate) = report.handoff_candidate_peer_id {
                    println!("Transfer-first candidate: {candidate}");
                }
            }
        }
        WorldCommand::Stop { world } => {
            let world = parse_world(&world)?;
            migration::request_world_stop(paths, storage, world)?;
            println!("Safe stop requested for {world}; wait for migration status to become sleeping before treating shutdown as complete.");
        }
        WorldCommand::ArchiveUnconfirmedRuntime { world, confirm_unconfirmed_data, json } => {
            let result =
                migration::archive_unconfirmed_runtime(paths, storage, parse_world(&world)?, confirm_unconfirmed_data)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("Unconfirmed runtime preserved at {}", result.archive_path.display());
                println!("Separate-world import source: {}", result.world_save_path.display());
                println!("No canonical checkpoint or hosting consent was changed. Use the original world's verified history or explicitly import a copy as a new world.");
            }
        }
        WorldCommand::Wake { world } => {
            let world = parse_world(&world)?;
            migration::request_world_wake(paths, storage, world)?;
            println!("Wake requested for {world}.");
            println!(
                "The migration supervisor will launch only after a safe accepted authority generation is available."
            );
        }
        WorldCommand::TransferPrepare { world, to } => {
            let world = parse_world(&world)?;
            let target = PeerId::from_str(&to).with_context(|| format!("invalid peer ID: {to}"))?;
            match migration::prepare_manual_transfer(paths, storage, world, target)? {
                TransferPrepareResult::CheckpointRequested => {
                    println!("Transfer checkpoint requested.");
                    println!("After the runtime stops, run `swarmcraft world transfer-export {world}` to obtain the prepared token.");
                }
                TransferPrepareResult::Prepared(token) => println!("{token}"),
            }
        }
        WorldCommand::TransferStart { world, to, source_epoch } => {
            let world = parse_world(&world)?;
            let target = PeerId::from_str(&to).with_context(|| format!("invalid peer ID: {to}"))?;
            println!(
                "{}",
                serde_json::to_string(&migration::request_automatic_transfer(
                    paths,
                    storage,
                    world,
                    target,
                    source_epoch
                )?)?
            );
        }
        WorldCommand::TransferStatus { world } => {
            println!(
                "{}",
                serde_json::to_string(&migration::transfer_progress(paths, storage, parse_world(&world)?)?)?
            );
        }
        WorldCommand::TransferExport { world } => {
            println!("{}", migration::export_transfer(storage, parse_world(&world)?)?);
        }
        WorldCommand::TransferAccept { world, token } => {
            println!("{}", migration::accept_manual_transfer(paths, storage, parse_world(&world)?, &token)?);
        }
        WorldCommand::TransferCommit { world, token } => {
            println!("{}", migration::commit_manual_transfer(paths, storage, parse_world(&world)?, &token)?);
        }
        WorldCommand::TransferActivate { world, token } => {
            let world = parse_world(&world)?;
            let epoch = migration::activate_manual_transfer(paths, storage, world, &token)?;
            println!("{epoch}");
            println!("Distribute this signed epoch token to a quorum of peers with `swarmcraft world transfer-observe {world} <token>`.");
        }
        WorldCommand::TransferObserve { world, token } => {
            let world = parse_world(&world)?;
            migration::observe_manual_transfer_epoch(paths, storage, world, &token)?;
            println!("Accepted manual authority epoch for {world}.");
        }
        WorldCommand::Compatibility { world } => {
            let world = parse_world(&world)?;
            let metadata = storage.load_world(world)?;
            match storage.load_world_config(world) {
                Ok(config) => {
                    let fingerprint = config.compatibility_fingerprint()?;
                    let mod_readiness = server_mods::evaluate_world_mods(paths, world, &config.compatibility)?;
                    println!("Compatibility fingerprint: {fingerprint}");
                    println!("Minecraft: {}", config.compatibility.minecraft_version);
                    println!("Loader: {} {}", config.compatibility.loader_id, config.compatibility.loader_version);
                    println!("Fabric adapter: {}", config.compatibility.fabric_adapter_version);
                    println!("Server mods: {}", config.compatibility.required_server_mods.len());
                    println!("Client mods: {}", config.compatibility.required_client_mods.len());
                    println!("Datapacks: {}", config.compatibility.datapacks.len());
                    println!("Genesis match: {}", fingerprint == metadata.genesis.compatibility_fingerprint);
                    println!("Server mods ready: {}", mod_readiness.ready);
                    let identity = PeerIdentity::load_or_create(paths)?;
                    let eligible = storage
                        .load_world_descriptor(world)
                        .ok()
                        .and_then(|descriptor| descriptor.member(identity.peer_id()).cloned())
                        .is_some_and(|member| member.authority_eligible && !member.banned);
                    if eligible && fingerprint == metadata.genesis.compatibility_fingerprint && mod_readiness.ready {
                        println!("Authority eligibility: Compatible");
                    } else if !mod_readiness.ready {
                        println!("Authority eligibility: Replica only: server mods missing or incompatible");
                    } else {
                        println!("Authority eligibility: Replica only: not authority eligible");
                    }
                }
                Err(_) => {
                    println!("Compatibility manifest: not yet synchronized");
                    println!("Authority eligibility: Replica only: not authority eligible");
                }
            }
        }
        WorldCommand::ModsStatus { world, json } => {
            let world = parse_world(&world)?;
            let config =
                storage.load_world_config(world).context("canonical runtime profile is not yet synchronized")?;
            let status = server_mods::evaluate_world_mods(paths, world, &config.compatibility)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("Server mods directory: {}", status.mods_dir.display());
                println!("Ready: {}", status.ready);
                println!("Canonical requirements: {}", status.required.len());
                for required in &status.required {
                    println!(
                        "required {} {} {} {:?}",
                        required.mod_id, required.version, required.artifact_hash, required.component_kind
                    );
                }
                for installed in &status.installed {
                    println!(
                        "installed {} {} {} {:?}",
                        installed.mod_id, installed.version, installed.artifact_hash, installed.environment
                    );
                }
                for issue in &status.issues {
                    println!("issue {:?}: {}", issue.kind, issue.message);
                }
            }
        }
        WorldCommand::ModsAdd { world, jar } => {
            let world = parse_world(&world)?;
            let compatibility = swarm_cli::provider_runtime::verified_compatibility(storage, world)?;
            let installed = server_mods::add_local_mod(paths, world, &compatibility, &jar)?;
            println!(
                "Installed {} {} with artifact hash {}",
                installed.mod_id, installed.version, installed.artifact_hash
            );
        }
        WorldCommand::ModsRemove { world, mod_id } => {
            let world = parse_world(&world)?;
            storage.load_world(world)?;
            let removed = server_mods::remove_local_mod(paths, world, &mod_id)?;
            if removed.is_empty() {
                println!("No local server mod with id {mod_id} was installed.");
            } else {
                println!("Removed {} from local server mods.", removed[0].display());
            }
        }
        WorldCommand::ModsPath { world } => {
            let world = parse_world(&world)?;
            storage.load_world(world)?;
            println!("{}", server_mods::mods_dir(paths, world).display());
        }
        WorldCommand::Seed { world, enabled } => {
            let world = parse_world(&world)?;
            storage.set_background_seeding(world, enabled)?;
            println!("Background seeding: {}", if enabled { "enabled" } else { "disabled" });
        }
        WorldCommand::ReplicaPolicy { world, follow, hot, utc_window, max_kib_per_second } => {
            use swarm_storage::replica_policy::{ReplicaPolicy, UtcWindow};
            let world = parse_world(&world)?;
            let utc_window = utc_window
                .map(|value| -> Result<UtcWindow> {
                    let (start, end) = value.split_once('-').context("expected UTC HH:MM-HH:MM")?;
                    Ok(UtcWindow {
                        start_minute: swarm_cli::replica_cache::parse_utc_minute(start)?,
                        end_minute: swarm_cli::replica_cache::parse_utc_minute(end)?,
                    })
                })
                .transpose()?;
            let policy = ReplicaPolicy { follow, hot, utc_window, max_kib_per_second };
            storage.set_world_replica_policy(world, policy)?;
            println!("{}", serde_json::to_string_pretty(&policy)?);
        }
        WorldCommand::ReplicaStatus { world } => {
            let world = parse_world(&world)?;
            let policy = storage.world_replica_policy(world)?;
            let metadata = storage.load_world(world)?;
            let descriptor = storage.load_world_descriptor(world).ok();
            let head = storage.canonical_snapshot_head(world)?;
            let local_verified = head.head.is_some_and(|reference| {
                storage.load_snapshot(world, reference.snapshot_number).is_ok_and(|manifest| {
                    manifest.manifest_hash().ok() == Some(reference.manifest_hash)
                        && verify_snapshot_signature(&manifest).is_ok()
                        && storage.verify_snapshot(&manifest).is_ok()
                })
            });
            let coverage = (|| -> Option<host_readiness::ReplicaCoverage> {
                let report = host_readiness::load_host_readiness_report(paths, world).ok()?;
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
                if u128::from(report.generated_unix_ms) > now {
                    return None;
                }
                let checkpoint = report.checkpoint?;
                let reference = head.head?;
                if checkpoint.snapshot_number != reference.snapshot_number
                    || checkpoint.manifest_hash != reference.manifest_hash.to_string()
                {
                    return None;
                }
                let coverage = checkpoint.replica_coverage?;
                if storage.load_membership_record(world).ok()?.record_hash().ok()?.to_string()
                    != coverage.membership_hash
                    || storage.load_epoch_record(world).ok()?.record_hash().ok()?.to_string() != coverage.epoch_hash
                {
                    return None;
                }
                Some(coverage)
            })();
            let observed_copies =
                coverage.as_ref().map(|value| usize::from(local_verified) + value.connected_exact_receipt_peers.len());
            let observed_copy_deficit = coverage
                .as_ref()
                .zip(observed_copies)
                .map(|(value, copies)| usize::from(value.preferred_total_copies).saturating_sub(copies));
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "world_id": metadata.world_id.to_string(),
                    "policy": policy,
                    "ordinary_receive_allowed_now": swarm_cli::replica_cache::receive_allowed(policy)?,
                    "ordinary_send_window_open_now": swarm_cli::replica_cache::send_allowed(policy)?,
                    "background_seeding_enabled": storage.background_seeding_enabled(world)?,
                    "storage": storage.world_storage_status(world)?,
                    "local_canonical_head": head.head,
                    "local_head_payload_and_signature_verified": local_verified,
                    "preferred_replication_factor": descriptor.map(|value| value.preferred_replication_factor),
                    "observed_replica_coverage": coverage,
                    "observed_copy_count": observed_copies,
                    "observed_copy_deficit": observed_copy_deficit,
                    "remote_recoverability": "receipt/status observations only; not proof of future availability or hosting permission"
                }))?
            );
        }
        WorldCommand::Conflicts { world } => {
            let world = parse_world(&world)?;
            let conflicts = storage.list_solo_conflicts(world)?;
            if conflicts.is_empty() {
                println!("Solo history conflicts: none");
            } else {
                println!("Solo history conflicts: {}", conflicts.len());
                for branch in conflicts {
                    println!(
                        "{} writer={} epoch={} seq={} state={}",
                        branch.branch_hash()?,
                        branch.authority_peer_id,
                        branch.head_epoch,
                        branch.head_sequence,
                        branch.state_hash
                    );
                }
                println!(
                    "No automatic Minecraft world merge is attempted; preserve both branches until manually resolved."
                );
            }
        }
        WorldCommand::Snapshot { world, source, epoch, sequence } => {
            let world = parse_world(&world)?;
            storage.load_world(world)?;
            let identity = PeerIdentity::load_or_create(paths)?;
            let number = storage.next_snapshot_number(world)?;
            let previous = storage.latest_snapshot(world)?;
            let previous_hash = previous.as_ref().map(|m| m.manifest_hash()).transpose()?;
            info!(world = %world, snapshot = number, source = %source.display(), "building snapshot");
            let mut manifest = storage.snapshot_directory(
                &source,
                SnapshotContext {
                    world,
                    snapshot_number: number,
                    epoch,
                    sequence,
                    previous_snapshot_hash: previous_hash,
                    authority_peer_id: identity.peer_id(),
                    authority_public_key: identity.public_key(),
                },
            )?;
            identity.sign_snapshot(&mut manifest)?;
            storage.commit_snapshot(&manifest)?;
            println!("Committed snapshot #{}", manifest.snapshot_number);
            println!("State root: {}", manifest.state_root);
            println!("Files: {}", manifest.entries.len());
        }
        WorldCommand::StorageStatus { world } => {
            let world = parse_world(&world)?;
            println!("{}", serde_json::to_string_pretty(&storage.world_storage_status(world)?)?);
        }
        WorldCommand::StoragePolicy { world, max_world_bytes, unlimited, reserve_free_bytes } => {
            let world = parse_world(&world)?;
            let policy = swarm_storage::WorldStoragePolicy {
                max_world_bytes: if unlimited { None } else { max_world_bytes },
                reserve_free_bytes,
            };
            storage.set_world_storage_policy(world, policy)?;
            println!("{}", serde_json::to_string_pretty(&storage.world_storage_status(world)?)?);
        }
        WorldCommand::StorageCleanup { world, confirm } => {
            let world = parse_world(&world)?;
            if !confirm {
                bail!("storage cleanup requires --confirm; only unreferenced complete blobs are eligible");
            }
            storage.load_world(world)?;
            let latest =
                storage.latest_snapshot(world)?.context("no committed recoverable checkpoint; cleanup refused")?;
            verify_snapshot_signature(&latest)?;
            storage.verify_snapshot(&latest)?;
            let report = storage.garbage_collect_blobs(world)?;
            println!(
                "{}",
                serde_json::json!({
                    "world_id": world.to_string(),
                    "removed_blobs": report.removed_blobs,
                    "reclaimed_bytes": report.reclaimed_bytes,
                    "removed_snapshots": report.removed_snapshots,
                    "retention": "preserve_all_committed_checkpoints",
                    "storage": storage.world_storage_status(world)?,
                })
            );
        }
        WorldCommand::Snapshots { world } => {
            let world = parse_world(&world)?;
            for snapshot in storage.list_snapshots(world)? {
                println!(
                    "#{} epoch={} seq={} files={} root={}",
                    snapshot.snapshot_number,
                    snapshot.epoch,
                    snapshot.sequence,
                    snapshot.entries.len(),
                    snapshot.state_root
                );
            }
        }
        WorldCommand::Verify { world, snapshot } => {
            let world = parse_world(&world)?;
            let snapshots = match snapshot {
                Some(number) => vec![storage.load_snapshot(world, number)?],
                None => storage.list_snapshots(world)?,
            };
            if snapshots.is_empty() {
                bail!("world has no committed snapshots");
            }
            let mut previous_hash = None;
            for manifest in snapshots {
                if snapshot.is_none() && manifest.previous_snapshot_hash != previous_hash {
                    bail!("snapshot #{} does not link to the previous committed manifest", manifest.snapshot_number);
                }
                storage.verify_snapshot(&manifest)?;
                verify_snapshot_signature(&manifest)?;
                previous_hash = Some(manifest.manifest_hash()?);
                println!("OK snapshot #{} {}", manifest.snapshot_number, manifest.state_root);
                println!("Verified checkpoint: {}", previous_hash.context("verified manifest hash missing")?);
            }
        }
        WorldCommand::Recover { world, snapshot, destination } => {
            let world = parse_world(&world)?;
            let manifest = storage.load_snapshot(world, snapshot)?;
            storage.verify_snapshot(&manifest)?;
            verify_snapshot_signature(&manifest)?;
            ensure_empty_or_missing(storage.root(), &destination)?;
            storage.restore_snapshot(&manifest, &destination)?;
            println!("Recovered snapshot #{} to {}", snapshot, destination.display());
        }
        WorldCommand::Export { world, destination } => {
            let world = parse_world(&world)?;
            let manifest = storage.latest_snapshot(world)?.context("world has no committed snapshots")?;
            storage.verify_snapshot(&manifest)?;
            verify_snapshot_signature(&manifest)?;
            ensure_empty_or_missing(storage.root(), &destination)?;
            storage.restore_snapshot(&manifest, &destination)?;
            println!("Exported snapshot #{} to {}", manifest.snapshot_number, destination.display());
        }
        WorldCommand::RecoveryReview { world } => {
            let identity = PeerIdentity::load_or_create(paths)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&swarm_cli::recovery_review::review(
                    storage,
                    &identity,
                    parse_world(&world)?,
                )?)?
            );
        }
        WorldCommand::RecoveryExport { world, checkpoint, acknowledge_conflicts, destination } => {
            let identity = PeerIdentity::load_or_create(paths)?;
            let receipt = swarm_cli::recovery_review::export_checkpoint(
                storage,
                &identity,
                parse_world(&world)?,
                checkpoint.parse()?,
                acknowledge_conflicts.map(|value| value.parse()).transpose()?,
                &destination,
            )?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        WorldCommand::ConflictExport { world, branch, acknowledge_conflicts, evidence_only, destination } => {
            let identity = PeerIdentity::load_or_create(paths)?;
            let receipt = swarm_cli::recovery_review::export_conflict(
                storage,
                &identity,
                parse_world(&world)?,
                branch.parse()?,
                acknowledge_conflicts.parse()?,
                evidence_only,
                &destination,
            )?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
        }
        WorldCommand::RecoverCopy { world, checkpoint, acknowledge_conflicts, name, confirm_new_identity, json } => {
            let result = swarm_cli::world_import::recover_copy(
                paths,
                &swarm_cli::world_import::RecoverCopyRequest {
                    source_world: parse_world(&world)?,
                    expected_checkpoint: checkpoint.parse().context("invalid exact recovery checkpoint hash")?,
                    acknowledged_conflicts: acknowledge_conflicts.map(|value| value.parse()).transpose()?,
                    name,
                    confirm_new_identity,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                println!("Original world: {}", result.source_world_id);
                println!(
                    "Verified source checkpoint #{}: {}",
                    result.source_snapshot_number, result.source_snapshot_hash
                );
                println!("Recovered world: {}", result.display_name);
                println!("New world ID: {}", result.world_id);
                println!("This private copy does not recover original authority or inherit hosting consent.");
            }
        }
    }
    Ok(())
}

fn handle_invite(command: InviteCommand, paths: &DataPaths, storage: &Storage) -> Result<()> {
    match command {
        InviteCommand::Create { world, expires_minutes, bootstrap_addrs } => {
            let world = parse_world(&world)?;
            let metadata = storage.load_world(world)?;
            let descriptor = storage.load_world_descriptor(world)?;
            let membership = storage.load_membership_record(world)?;
            verify_membership_signature(&membership)?;
            let identity = PeerIdentity::load_or_create(paths)?;
            let member =
                descriptor.member(identity.peer_id()).context("this peer is not an authorized member of the world")?;
            if member.banned || member.public_key != identity.public_key() {
                bail!("this peer is banned or its key does not match membership");
            }
            if membership.authority_peer_id != identity.peer_id()
                || membership.authority_public_key != identity.public_key()
            {
                bail!("only the current authority may create join invitations");
            }
            let bootstrap_addrs = invite::resolve_bootstrap_addrs(paths, bootstrap_addrs)?;
            let expires_unix_ms = invite::expiry_from_minutes(invite::unix_time_ms()?, expires_minutes)?;
            let mut invite = InviteV1 {
                protocol_version: PROTOCOL_VERSION,
                world_id: world,
                display_name: metadata.display_name,
                genesis: metadata.genesis,
                inviter_peer_id: identity.peer_id(),
                inviter_public_key: identity.public_key(),
                bootstrap_addrs,
                expires_unix_ms,
                nonce: random_nonce(),
                signature: Vec::new(),
            };
            identity.sign_invite(&mut invite)?;
            println!("{}", invite::encode(&invite)?);
        }
        InviteCommand::Inspect { invite: value, json } => {
            let grant = invite::decode_verified(&value)?;
            let identity = PeerIdentity::load_or_create(paths)?;
            let locally_issued =
                grant.inviter_peer_id == identity.peer_id() && grant.inviter_public_key == identity.public_key();
            let status = if locally_issued && storage.is_invite_revoked(&grant)? {
                "revoked"
            } else if invite::validate_invite_expiry(grant.expires_unix_ms, invite::unix_time_ms()?).is_err() {
                "expired"
            } else {
                "lifetime_valid"
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "invite_id": grant.record_hash()?.to_string(),
                        "world_id": grant.world_id.to_string(),
                        "issuer_peer_id": grant.inviter_peer_id.to_string(),
                        "expires_unix_ms": grant.expires_unix_ms,
                        "locally_issued": locally_issued,
                        "reuse": "reusable",
                        "status": status,
                    })
                );
            } else {
                println!("Invite ID: {}", grant.record_hash()?);
                println!("World: {}", grant.world_id);
                println!("Issuer: {}", grant.inviter_peer_id);
                println!("Expires (Unix milliseconds): {}", grant.expires_unix_ms);
                println!("Reuse: reusable bearer grant");
                println!(
                    "Status: {}",
                    match status {
                        "revoked" => "revoked by this issuer",
                        "expired" => "expired or invalid lifetime",
                        _ =>
                            "lifetime valid; current authority, revocation and membership approval checked at admission",
                    }
                );
            }
        }
        InviteCommand::Revoke { invite: value, expected_world, expected_invite_id, json } => {
            let grant = invite::decode_verified(&value)?;
            if let Some(world) = expected_world {
                if parse_world(&world)? != grant.world_id {
                    bail!("selected world does not match the signed invitation");
                }
            }
            if let Some(hash) = expected_invite_id {
                let hash: swarm_protocol::Hash32 = hash.parse().context("invalid selected invite ID")?;
                if hash != grant.record_hash()? {
                    bail!("selected invitation does not match the signed grant");
                }
            }
            let identity = PeerIdentity::load_or_create(paths)?;
            if grant.inviter_peer_id != identity.peer_id() || grant.inviter_public_key != identity.public_key() {
                bail!("only the issuing identity can revoke its invitation");
            }
            let membership = storage.load_membership_record(grant.world_id)?;
            verify_membership_signature(&membership)?;
            let epoch = storage.load_epoch_record(grant.world_id)?;
            swarm_core::verify_signature(
                epoch.authority_peer_id,
                epoch.authority_public_key,
                &epoch.signing_bytes()?,
                &epoch.signature,
            )?;
            let created = storage.revoke_invite(&grant)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "invite_id": grant.record_hash()?.to_string(),
                        "world_id": grant.world_id.to_string(),
                        "revoked": true,
                        "newly_revoked": created,
                    })
                );
            } else {
                println!("Invite {} {}", grant.record_hash()?, if created { "revoked" } else { "already revoked" });
                println!(
                    "Existing committed members retain membership; revocation prevents new admission preparations."
                );
            }
        }
    }
    Ok(())
}

/// User-facing role facts are read-only and separate from hosting memory,
/// live route proofs, and actual authority mutations.
fn print_local_member_roles(storage: &Storage, paths: &DataPaths, world: WorldId) {
    use swarm_cli::member_roles::{inspect_v1_roles, LocalMembershipRole};
    let roles = PeerIdentity::load_existing(paths)
        .map_err(anyhow::Error::from)
        .and_then(|identity| inspect_v1_roles(storage, &identity, world));
    match roles {
        Ok(role) => {
            let membership = match role.membership {
                LocalMembershipRole::Active => "Accepted signed member",
                LocalMembershipRole::NotMember => "Not an accepted member",
                LocalMembershipRole::Banned => "Banned member",
                LocalMembershipRole::Synchronizing => "Synchronizing membership",
            };
            let label = |allowed| if allowed { "Member role" } else { "Not granted" };
            println!("Local member role: {membership}");
            println!("Local player role: {}", label(role.player_member));
            println!("Local replica role: {}", label(role.replica_member));
            println!("Local voter role: {}", label(role.voter_member));
            println!(
                "Local host candidate: {}",
                if role.host_candidate { "Eligible by signed membership" } else { "Not granted" }
            );
            println!(
                "Local administration: {}",
                if role.locally_accepted_authority {
                    "Locally accepted authority; live proof still required"
                } else {
                    "No independent V1 administrator grant"
                }
            );
            println!(
                "Local membership transition: {}",
                if role.membership_transition_pending {
                    "Pending; joint checks apply"
                } else {
                    "No local pending transition observed"
                }
            );
        }
        Err(_) => {
            for field in [
                "Local member role",
                "Local player role",
                "Local replica role",
                "Local voter role",
                "Local host candidate",
                "Local administration",
                "Local membership transition",
            ] {
                println!("{field}: Not verified");
            }
        }
    }
    match swarm_cli::hosting_budget::load_consent(paths, world) {
        Ok(Some(consent)) if consent.enabled => {
            println!("Local hosting consent: {} MiB opted in (not authority)", consent.heap_mib)
        }
        Ok(_) => println!("Local hosting consent: Player only (0 MiB)"),
        Err(_) => println!("Local hosting consent: Not verified"),
    }
}
fn show_peers(world: WorldId, storage: &Storage) -> Result<()> {
    let descriptor = storage.load_world_descriptor(world)?;
    if descriptor.members.is_empty() {
        println!("No authorized peers.");
        return Ok(());
    }
    for member in descriptor.members {
        println!("{} authority_eligible={} banned={}", member.peer_id, member.authority_eligible, member.banned);
    }
    Ok(())
}

fn local_member(identity: &PeerIdentity) -> WorldMemberV1 {
    WorldMemberV1 {
        peer_id: identity.peer_id(),
        public_key: identity.public_key(),
        authority_eligible: true,
        banned: false,
    }
}

fn local_storage_member(identity: &PeerIdentity) -> WorldMemberV1 {
    WorldMemberV1 {
        peer_id: identity.peer_id(),
        public_key: identity.public_key(),
        authority_eligible: false,
        banned: false,
    }
}

fn parse_visibility(value: &str) -> Result<WorldVisibilityV1> {
    match value.to_ascii_lowercase().as_str() {
        "private" => Ok(WorldVisibilityV1::Private),
        "unlisted" => Ok(WorldVisibilityV1::Unlisted),
        "public" => Ok(WorldVisibilityV1::Public),
        _ => bail!("visibility must be private, unlisted, or public"),
    }
}

fn print_local_hosting_readiness(readiness: &hosting_budget::ContributionReadiness, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(readiness)?);
        return Ok(());
    }
    println!("World: {}", readiness.world_id);
    if readiness.consented {
        println!("Local device preference: opt-in, Java heap {} MiB", readiness.selected_heap_mib);
    } else {
        println!("Local device preference: Player only (0 MiB)");
    }
    println!("Requested CPU limit (millicores): {:?}", readiness.selected_cpu_millicores);
    println!("Measured effective CPU capacity (millicores): {:?}", readiness.cpu_capacity_millicores);
    println!("CPU enforcement: {:?}", readiness.process_cpu);
    println!("Current resource preflight eligible: {}", readiness.may_host_now);
    println!("Current reason: {}", readiness.reason);
    let physical = readiness.physical_mib.map_or_else(|| "unknown".to_string(), |mib| mib.to_string());
    let available = readiness.available_mib.map_or_else(|| "unknown".to_string(), |mib| mib.to_string());
    println!("Physical memory: {physical} MiB");
    println!("Available memory: {available} MiB");
    println!("Estimated native JVM overhead: {} MiB", readiness.estimated_native_overhead_mib);
    println!("OS headroom: {} MiB", readiness.os_headroom_mib);
    println!("Minecraft client headroom: {} MiB", readiness.client_headroom_mib);
    println!("Daemon headroom: {} MiB", readiness.daemon_headroom_mib);
    match &readiness.process_memory {
        swarm_cli::host_memory_cap::ProcessMemoryReport::HeapOnly {} => println!("Process memory: heap-only; whole-JVM RSS is not hard-capped"),
        swarm_cli::host_memory_cap::ProcessMemoryReport::LinuxCgroupConfigured { limit_mib } => println!("Process memory: Linux cgroup charge limit configured ({limit_mib} MiB), not yet active"),
        swarm_cli::host_memory_cap::ProcessMemoryReport::LinuxCgroupActive { limit_mib, current_bytes, peak_bytes } => println!("Process memory: Linux cgroup charge limit {limit_mib} MiB; current {current_bytes} bytes; peak {peak_bytes:?} bytes"),
        swarm_cli::host_memory_cap::ProcessMemoryReport::Unavailable { detail } => println!("Process memory enforcement unavailable: {detail}"),
    }
    println!("Hard process RSS cap guaranteed: {}", readiness.hard_process_memory_cap_guaranteed);
    println!("Consent alone does not grant signed world policy, quorum authority, or a running Minecraft server.");
    Ok(())
}

fn parse_world(value: &str) -> Result<WorldId> {
    WorldId::from_str(value).with_context(|| format!("invalid world ID: {value}"))
}

fn ensure_empty_or_missing(root: &std::path::Path, path: &std::path::Path) -> Result<()> {
    use std::path::{Component, Path};
    if path.components().any(|component| component == Component::ParentDir) {
        bail!("export destination must not contain parent-directory traversal");
    }
    let mut ancestor = path;
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                if ancestor == path && metadata.file_type().is_symlink() {
                    bail!("export destination cannot be a symbolic link");
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if ancestor.canonicalize()?.starts_with(root.canonicalize()?) {
        bail!("export destination must be outside the original SwarmCraft data root");
    }
    if path.exists() {
        let mut entries =
            std::fs::read_dir(path).with_context(|| format!("cannot inspect destination {}", path.display()))?;
        if entries.next().is_some() {
            bail!("destination must be empty or missing: {}", path.display());
        }
    }
    Ok(())
}

fn hex_string(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
