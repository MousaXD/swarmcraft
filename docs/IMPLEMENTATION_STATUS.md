# SwarmCraft 0.5.1 Implementation Status

This document describes implemented source versus product/field acceptance.
The [execution tracker](SABATHON_FULL_EXECUTION_TRACKER.md) and
[issue reconciliation](SABATHON_ISSUE_RECONCILIATION.md) identify exact
integration evidence. The published 0.5.1 preview is the older pinned main
snapshot; new branch features are not claimed as released. See the
[installation guidance](../README.md#install-the-published-technical-preview).

Application version and wire protocol version are separate concepts. SwarmCraft 0.5.1 still uses protocol version 1 unless a protocol-breaking change explicitly requires otherwise.

## Executive summary

SwarmCraft is an **advanced technical preview**, not merely an architecture prototype and not yet a seamless consumer product.

The repository implements the difficult control-plane and runtime foundations:

- cryptographic peer/world identity;
- signed world configuration and membership;
- content-addressed snapshot storage and verification;
- authenticated libp2p/QUIC networking;
- snapshot replication and resumable transfer;
- authority leases, fencing and quorum-backed crash recovery;
- durable recovery ballots;
- explicit solo history and conflict preservation;
- Fabric lifecycle/save integration;
- backend-managed Java/Minecraft/Fabric runtime setup;
- explicit EULA handling and deterministic server-mod readiness;
- shared authority-migration/runtime orchestration;
- existing-world import;
- backend Host Readiness;
- a player-facing Tauri desktop shell;
- cross-platform CI and installer packaging.

Safe authority recovery is connected to successor Minecraft runtime
orchestration. Integration adds an authenticated loopback gateway and
verified manual reconnect, daemon-driven staged transfer, parallel
replica pulls/cache policies, and signed public discovery and consent-gated
presence. These have scoped local evidence; the full real three-device
gameplay and automatic client reconnect remain unverified or absent.

One important safety limitation is intentional: a two-voter world cannot automatically recover after one voter disappears because the survivor lacks majority quorum. Multi-member wake is supported only when a surviving canonical quorum can prove the exact durable sleep boundary; it never falls back to first-click or one-of-two authority.

---

## Implemented

### Identity, protocol and storage

- Rust workspace with focused protocol, core, storage, networking, consensus, IPC and CLI/runtime crates.
- Protocol version 1 and storage schema version 1.
- Durable Ed25519 peer identity.
- `PeerId = BLAKE3(public_key)`.
- Deterministic cryptographic `WorldId`.
- Canonical signed world configuration and presentation metadata.
- Signed membership records and authority eligibility.
- Content-addressed BLAKE3 blob descriptors.
- Zstandard-compressed blob storage.
- Deterministic snapshot manifests and state roots.
- Streaming snapshot creation/verification paths for large data.
- Crash-conscious temporary-write, fsync and rename persistence paths.
- Signed snapshot manifests, verification and corruption detection.
- Snapshot restore, recovery and normal-world export.
- Publication ownership pins bind in-progress blob publication to the owning transaction rather than only to a blob hash.
- Replica verification bounds decompression by the signed declared uncompressed size.
- GC coordination covers normal local publication as well as replication publication, with crash-stale lock handling and deterministic race regression coverage.

### Peer networking and replication

- libp2p runtime with TCP/Noise/Yamux and QUIC support.
- Authenticated signed application peer handshake on top of transport identity.
- Persisted transport identity across hard peer restarts.
- Replacement connections can supersede stale libp2p connections without losing application authentication.
- LAN mDNS discovery.
- Kademlia address/discovery support.
- Bootstrap peer configuration.
- AutoNAT state.
- DCUtR hole-punch support.
- Relay client/reservation and relay dialing support.
- Structured connectivity diagnostics backed by **current active paths**, not sticky historical-success booleans.
- Bootstrap/relay infrastructure is classified separately from application reachability.
- Bounded wire message sizes for high-risk request classes.
- Snapshot manifest negotiation.
- Missing-blob negotiation.
- Chunked blob transfer with resume offsets.
- Resume state is content-addressed and can continue from a different replica holding the same blob.
- Replica acknowledgements.
- Live join followed by immediate snapshot replication without requiring a reconnect.
- Fourth-peer reconstruction from surviving replicas is covered by a permanent acceptance gate.
- Corrupt replica data is rejected, and poisoned partial blobs are discarded so a clean retry can proceed from another replica.
- A permanent impaired-network gate proves reconnect/resume behavior under latency variation, packet loss and bandwidth shaping.
- The local release-gate multi-gigabyte QUIC soak (historically path-scoped and weekly/manual in hosted CI) defaults to 2 GiB, repeatedly hard-restarts the sender, deliberately loses acknowledgements, re-authenticates the durable peer identity and resumes from the receiver's committed offset.

### Authority, recovery and safety

- Deterministic authority candidate ranking.
- Signed authority leases.
- Monotonic epochs and fencing tokens.
- Stale/future authority generation rejection.
- Quorum-aware runtime permits for Minecraft authority.
- Automatic detection of missing authority peers.
- Quorum-backed recovery election.
- Durable signed recovery ballots and votes.
- Persisted recovery certificates.
- Exact durable candidate/ballot/certificate resumption after restart; later rounds cannot change a promised candidate or canonical base. Arbitrary abandoned-value reconciliation is not implemented. Durable next-generation votes also fence predecessor lease renewal. See [Authority recovery](AUTHORITY_RECOVERY.md).
- Recovery epoch replication.
- Stale returning peers cannot continue writing with an old authority generation.
- Three-daemon hard-kill recovery is a permanent process-level acceptance gate.
- Two-member crash recovery intentionally returns `BlockedByQuorum` when one of two voters disappears; no one-of-two recovery shortcut exists.
- Sleeping multi-member worlds can wake through a quorum-backed recovery generation bound to the signed sleep record and exact sleeping snapshot; stale sleep generations and wrong snapshots fail closed.

### Solo history

- Signed per-world policy for allowing solo advancement.
- Explicit solo epochs.
- Durable solo branch ancestry/head records.
- Solo branch refresh as snapshots advance.
- Reconciliation when compatible history returns.
- Explicit conflict preservation for independently advanced solo branches.
- No unsafe automatic semantic merge of divergent Minecraft worlds.

### Minecraft/Fabric integration

- Fabric mod project and CI build.
- Loopback-only local IPC bridge.
- Runtime authentication token for IPC.
- Minecraft/Fabric/world compatibility reporting.
- Save barrier request/response.
- Graceful shutdown barrier.
- Snapshot restore into a runtime world directory.
- Fabric bridge injection into the runtime mods directory.
- Minecraft server process launch.
- Final signed snapshot commit after successful shutdown.
- Durable sleep record.
- Authority permit watchdog that terminates a multi-member server when a live permit is lost.
- Safe Stop World reports success only after the save/checkpoint/shutdown barrier, process exit, canonical snapshot publication and durable sleep state.
- Corrupt/unreadable sleep state fails closed in direct host launch, standby and migration/runtime supervision.

### Managed runtime installation

- Backend-owned `swarmcraft-runtime` sidecar for status, plan, install, repair, verify and managed launch.
- Managed compatible Java resolution rather than relying on an inherited build JVM.
- Official Mojang/Fabric metadata resolution and artifact hashing.
- Fabric API preparation.
- SwarmCraft Fabric bridge resolution with exact version and checksum verification.
- Published previews use their commit-pinned release for the bridge JAR and checksum. Other builds prefer `vX.Y.Z`, with a legacy `main-latest` fallback for the exact requested JAR and checksum.
- OS-backed runtime install locking so crashed setup processes do not permanently wedge a world while concurrent live installers remain excluded.
- Rollback-safe artifact replacement.
- Explicit Minecraft server EULA acceptance; no implicit or automatic acceptance.
- Durable machine-local `RuntimeLaunchConfig` used by normal hosting and automatic migration.
- Runtime proof is not considered Host Ready until the exact configured runtime completes authenticated Fabric compatibility/readiness verification.

### Server-mod readiness

- Canonical third-party server-mod requirements bind exact mod ID, version, side/environment and artifact hash into world compatibility.
- Local JAR inspection reads Fabric metadata without executing mod code.
- Missing, wrong-version, wrong-hash, duplicate/conflicting, invalid or client-only required mods block readiness.
- Machine-local user-mod bytes remain separate from signed world history.
- Deleting/replacing a previously verified mod invalidates readiness rather than inheriting stale green proof.
- Arbitrary third-party mod bytes are **not** silently downloaded or redistributed. Integration can explicitly acquire authorized exact server artifacts from configured providers or request a verified manually supplied JAR. Actual client artifact setup remains a manual handoff.

### Migration orchestration and backend manual transfer

- Automatic authority recovery, the backend manual-transfer protocol and supported wake paths share Rust migration/runtime orchestration rather than inventing separate runtime-launch implementations.
- The successor restores the canonical snapshot, prepares its configured runtime, launches Minecraft, verifies Fabric readiness and publishes the running endpoint.
- Migration status is exposed to Desktop as structured phases.
- The backend manual-transfer protocol has signed generation-scoped prepare/export/accept/commit/activate/observe stages.
- A migration successor that lacks valid runtime/mod/sleep prerequisites blocks rather than launching an unsafe host.
- The signed staged Desktop wizard is wired. Integration adds `start_automatic_transfer` / `transfer_progress` and daemon-driven exchange with exact canonical and consent checks. The separately authenticated local gateway provides verified manual reconnect; its Ready state is not game login proof.

### Host Readiness

- `swarmcraft world host-readiness <world> --json` exposes the backend decision used by Desktop.
- A green successor must be a current reachable eligible member with the exact canonical snapshot/state, verified runtime, verified required mods, no conflict and a recovery quorum that survives without the current authority.
- Stale historical reachability is not reused as a green decision.
- Two-member Alice/Bob shutdown safety is fail-closed when Bob would be left without quorum; explicit backend handoff remains separate from crash recovery.
- Runtime or mod mutation after verification invalidates readiness.

### Existing-world import

- Typed Rust import path plus packaged `swarmcraft-import` sidecar.
- Desktop exposes **Import existing world** as a normal player flow.
- Import validates exact compatibility metadata and explicit third-party mod requirements.
- Source world bytes remain unchanged.
- Canonical state is assembled and verified in hidden staging, then published atomically.
- Failed/interrupted imports do not expose a visible half-world and can be retried safely.
- EULA state, Java/runtime binaries and `RuntimeLaunchConfig` are deliberately not imported.
- Imported worlds return to the normal Runtime Wizard + Play flow.

### Desktop application

- Tauri 2 desktop shell.
- Four bundled SwarmCraft sidecars: `swarmcraft`, `swarmcraft-host`, `swarmcraft-runtime`, `swarmcraft-import`.
- World list and selected-world detail UI.
- Create world flow.
- Existing-world import flow.
- Signed invite creation.
- Signed invite join flow.
- Leave request flow.
- Runtime Wizard for backend-managed setup and explicit EULA handling.
- Play/host flow with authority-eligibility checks.
- Migration status presentation and backend-validated wake capability handling.
- Graceful sleep/stop controls.
- Background seeding toggle.
- Backend-derived Host Readiness display.
- Runtime/server-mod remediation UI.
- World safety display.
- Compatibility display.
- Preserved-conflict inspection.
- Peer/membership inspection.
- Snapshot verification, export and recovery controls.
- Replication daemon controls and structured connectivity diagnostics.

### CI and packaging

The [local-first policy](CI_LOCAL_FIRST.md) supersedes the automatic
hosted validation matrix. The checks below describe required evidence and
historical coverage, not a claim that every check ran on the latest SHA.
Only approved final native/release/certification workflows may be dispatched.

- Linux, Windows and macOS Rust build/test coverage.
- Formatting and strict Clippy gates.
- RustSec dependency audit against the committed lockfile.
- Process-level acceptance tests for:
  - hard peer restart with stable transport identity, re-authentication and authenticated request recovery;
  - hostile network input and handshake hardening;
  - fourth-peer snapshot reconstruction from surviving replicas, including missing/corrupt-source fallback and cross-replica resume;
  - publication ownership, replica verification, GC/retention races and storage failure injection;
  - existing-world import;
  - direct, standby and migration corrupt-sleep fail-closed behavior;
  - Host Readiness negative states and two-member quorum behavior;
  - live join and immediate replication;
  - host lifecycle and final sleep snapshot;
  - migration orchestration and runtime setup failure hardening;
  - three-daemon hard-kill authority recovery;
  - recovery successor disappearing before epoch promotion;
  - solo-history acceptance and divergence detection.
- Dedicated QUIC impairment gate with latency variation, packet loss, bandwidth limiting, repeated hard restarts and lost-ack resume recovery.
- Multi-gigabyte interrupted QUIC soak is a local release requirement; historical hosted PR/main/weekly profiles are superseded by the local-first policy.
- Fabric server-mod build plus embedded Fabric API verification.
- Native Desktop package targets are Linux `.deb`, Windows NSIS, macOS ARM64 `.dmg`, and macOS x86_64 `.dmg`; AppImage is a production-channel gate, not an asset in the observed pinned preview.
- Commit-pinned development snapshots with verified draft uploads before publication.
- Tagged production release workflow requires versioned Fabric artifacts, checksums, Windows Authenticode and Apple Developer ID/notarization credentials; no unsigned production fallback.
- Main and tagged Desktop packaging stage the same four required runtime sidecars.

---

## Partially implemented

These areas contain real code but do **not** yet satisfy the full product/roadmap exit criteria.

### Seamless automatic host migration

The distributed control plane can elect and fence a new authority, and the shared migration path can automatically start the successor's configured Minecraft runtime after a safe authority transition.

Still incomplete:

- universally directing/reconnecting Minecraft clients to the new running authority without manual coordination;
- broader repeated real-Minecraft crash/migration campaigns across multiple physical devices and network conditions.

The remaining product gap is therefore client continuity and field evidence, not basic successor runtime startup.

### Manual authority transfer

The backend has signed transfer stages and shares runtime orchestration with automatic recovery.

Implemented:

- the full signed transfer protocol (prepare, export, accept, commit, activate, observe) wired through the Tauri command/capability layer with fail-closed capability gating;
- a Desktop Transfer host wizard with source/target role detection, ineligible/banned peer filtering, and Host Readiness-guided target recommendation;
- a Minecraft checkpoint wait before prepared tokens are exposed to either participant;
- integrated daemon-driven exchange, generation-fenced handoff and fresh manual reconnect through the local signed route.

Still incomplete:

- automatic client reconnect and independent real-client transfer acceptance across adverse networks.

### World sleep/wake

Durable signed sleep records support both safe single-member wake and quorum-backed multi-member wake.

For a multi-member world, wake intent is bound to the signed sleep generation and exact sleeping snapshot. A candidate must remain authority-eligible and collect the normal canonical majority through the durable recovery ballot/certificate machinery before a new fenced generation is promoted. The process-level three-daemon recovery acceptance test proves that the selected woken authority obtains the only live permit, restores the exact sleeping lineage, launches the configured runtime path, and clears durable sleep state. If a surviving quorum is unavailable, wake remains fail-closed.

### Snapshot swarm breadth

The roadmap-shaped fourth-peer reconstruction scenario is automated: a source replica can disappear, surviving replicas can have asymmetric availability, corrupt data is rejected, a partial transfer can resume from a different replica, and the new peer restores the exact verified world.

Publication ownership, GC coordination and retention races now have stronger correctness gates. Remaining maturity work can still include:

- broader field and long-churn qualification of the integration branch’s authenticated parallel scheduler and bounded local replica cache;
- longer retention/GC soak campaigns under sustained churn;
- broader hardware/disk-failure profiles beyond deterministic failure injection.

### NAT traversal and internet usability

The code supports AutoNAT, DCUtR, direct-first dialing and relays, with current-path structured diagnostics.

This must **not** be described as universally proven NAT traversal. Representative field testing across real home routers, symmetric NAT, CGNAT, mobile hotspots, firewall policies, blocked UDP and independent-ISP IPv6 networks remains pending. See [NETWORK_VALIDATION.md](NETWORK_VALIDATION.md).

### Desktop product experience

The desktop application now owns the normal managed Runtime Wizard path, import, Host Readiness and migration presentation rather than requiring ordinary users to manually assemble Java/Minecraft/Fabric paths.

Technical-preview friction remains around:

- explicit EULA acceptance, which is intentionally required;
- manually supplying restricted/unavailable third-party JARs or verifying the client's exact compatible mods;
- automatic client reconnection after migration;
- public/friend discovery deployment and broader first-run/installed platform qualification (signed lobby and consent-gated local presence are implemented on integration).

---

## Not implemented yet

- Seamless automatic Minecraft client reconnection/redirection after authority migration.
- Production deployment of public directory services and global social discovery; bounded signed lobby and opt-in device-local friend presence exist on integration.
- Arbitrary automatic third-party mod redistribution (authorized verified server-provider acquisition is implemented on integration).
- Production operation-level journal, incremental region/chunk or erasure-coded canonical recovery; isolated research prototypes are not active storage formats.
- Production-grade metrics/telemetry infrastructure.
- Universal production signing/notarization setup for every release environment.
- Comprehensive real-world NAT/carrier certification.
- Distributed region/tick simulation.
- Bedrock Edition support.

---

## Roadmap phase assessment

The roadmap is intentionally aspirational and phases have not landed in a perfectly linear order.

| Phase | Current assessment | Notes |
| --- | --- | --- |
| 0 — Research/protocol skeleton | Complete for preview | Core identity, storage, signed state and deterministic protocol machinery are established. |
| 1 — Peer networking | Complete for preview | Authenticated networking, durable reconnect, resume semantics and impaired multi-GiB transfer are gated; representative NAT/carrier certification is tracked in Phase 9. |
| 2 — Snapshot swarm | Mostly complete | Fourth-peer reconstruction, corruption rejection, cross-replica resume and GC safety are gated; integration adds authenticated parallel pulls and cache policies; long-duration field maturity remains. |
| 3 — Minecraft save integration | Complete for preview | Fabric IPC, restore, save/shutdown barrier and final snapshot flow are implemented and tested. |
| 4 — Manual host migration | Mostly complete | Signed stages and daemon-driven Desktop transfer exist on integration; real-device and automatic client reconnection acceptance remain. |
| 5 — Automatic host migration | Runtime and manual gateway implemented; field partial | Recovery/fencing, successor runtime and verified manual reconnect exist on integration; actual independent gameplay and automatic reconnect remain. |
| 6 — World sleep/wake | Complete for preview | Durable signed sleep plus sleep-record-bound quorum wake are implemented; unavailable quorum remains fail-closed. |
| 7 — Solo mode | Complete for preview | Explicit solo history, reconciliation and divergence preservation are implemented/tested. |
| 8 — Better replication | Partial | Background replicas, resume and source fallback exist; incremental/journal/erasure-code work remains. |
| 9 — NAT/public usability | Partial | Protocol support and diagnostics exist; representative field certification does not. |
| 10 — UX | Advanced preview | Managed runtime, reviewed import, readiness, transfer/wake, verified manual reconnect, signed lobby/presence and opt-in redacted history exist on integration; native/client/field qualification remains. |
| 11 — Production hardening | Partial/strong preview | CI, fuzz smoke, failure injection and process recovery are strong; longer campaigns, signing and field validation remain. |
| 12 — Distributed simulation | Not implemented | Deliberately future research. |

---

## Current MVP boundary

The crash-recovery demo must use a topology that can genuinely retain majority quorum. A representative target is:

1. Alice hosts a world;
2. Bob and Carol hold verified replicas;
3. Alice's authority process is hard-killed;
4. Bob safely wins authority with a surviving quorum;
5. Bob automatically restores/prepares/launches the correct Minecraft runtime;
6. players reconnect and continue from the accepted state;
7. stale Alice later returns and synchronizes without being able to overwrite canonical history;
8. the world can later sleep and a supported peer can restore it without the original creator.

The repository now proves the storage/replication, recovery/fencing, successor-runtime and sleep-record-bound quorum-wake portions of that sequence and separately proves the real clean-machine Minecraft setup/launch/stop/restart path. Integration supports a verified manual reconnect in step 6; the complete real three-machine sequence remains unverified and seamless automatic client reconnect remains separate.

An Alice/Bob-only crash test is **not** a valid positive automatic-failover target: after Alice disappears, Bob alone is one of two voters and must remain `BlockedByQuorum`.

---

## Claim discipline

When describing SwarmCraft externally:

Safe claims:

- authenticated decentralized world replication is implemented;
- peer reconnect/resume behavior is permanently tested under synthetic impairment and multi-gigabyte transfer;
- signed snapshots and world history are implemented;
- quorum-backed authority recovery and fencing are implemented;
- automatic successor Minecraft runtime orchestration after a safe authority transition is implemented;
- managed Java/Minecraft/Fabric setup with explicit EULA acceptance is implemented;
- deterministic server-mod readiness and existing-world import are implemented;
- safe stop/sleep and corrupt-sleep fail-closed behavior are implemented;
- sleep-record-bound quorum wake for multi-member worlds is implemented for supported surviving-quorum topologies;
- solo-history conflict preservation is implemented;
- Fabric save/lifecycle integration is implemented;
- a Tauri desktop technical preview and cross-platform installers exist.

Claims to avoid for now:

- "host migration is seamless";
- "the integrated Desktop handoff has passed all real independent-device field scenarios";
- "players automatically reconnect after any host crash";
- "two-player worlds can always fail over after either player crashes";
- "multi-member sleeping worlds use first-click automatic wake";
- "works behind every NAT without configuration";
- "production ready";
- "public decentralized lobby is deployed and globally complete";
- "arbitrary third-party or client mods install automatically";
- "Minecraft simulation itself is distributed across peers".

Those distinctions are deliberate. SwarmCraft should under-claim rather than blur protocol capability into product completeness.
