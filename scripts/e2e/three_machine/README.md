# Three real machines — SwarmCraft field certification

**Agent 05 / issue #85. Current verdict: BLOCKED.** This is a reproducible,
fail-closed field-test harness, not a claim that a real three-player run passed.
For the sabathon's authenticated localhost game gateway and reconnect gate,
also follow [SABATHON_DESKTOP_FIELD_RUNBOOK.md](SABATHON_DESKTOP_FIELD_RUNBOOK.md).
The verifier requires a fresh native `world game-route-status` proof at each
playable checkpoint and a stable per-player localhost port through handoff;
an unavailable daemon adapter explicitly blocks certification.
Do not close #85 or add this job to mandatory release gates without the complete
evidence and independent review.

## Scope and prerequisites

SwarmCraft's existing single-runner player journey and synthetic three-daemon
recovery tests are useful regressions, but do not certify three genuine Minecraft
clients on independent networks. This harness checks three **independently
installed Debian packages**, distinct remote machine identities, distinct
observed WAN egress, live signed backend state, verified canonical snapshots,
accepted recovery epoch/fencing, and a guarded authority process crash.
Every subsequent stage is bound to the **same machine fingerprint recorded
in preflight** and the **same authenticated peer identity** observed in the
accepted checkpoint; switching hosts or players between stages fails closed.
Every capture also rehashes the same installed Desktop and four sidecars
before and after probing. All five hashes must match the pinned preflight.

Prerequisites: #82/#83 packaged startup acceptance, #84 actual enforced
hosting consent (Bob opt-in; Carol 0 GB), and #87 genuine Tauri/Svelte desktop.
Provision three different Linux machines with real graphical desktops, real
Minecraft clients, legitimate logins, compatible Fabric/Java installations,
and three **separate external networks**. Cloud VMs on three WAN IPs do not
by themselves prove representative home NAT/CGNAT/mobile connectivity.

Use the exact same .deb artifact produced from the candidate integrated SHA;
retain its trustworthy build CI URL and SHA-256. Install that package using
the actual OS package manager on each machine. Verify the installed Tauri
binary and CLI sidecar locations and adjust the private config accordingly.
Use a new SwarmCraft data profile and independently initialize through each
installed GUI, never by cloning another machine's data.

Verify SSH host keys out of band. SSH must use pinned known_hosts and key-only
BatchMode. Keep a private copy of config.example.json **outside the repo**.
Fill exact 40-hex commit, 64-hex package SHA, random 32-byte hex fingerprint
salt, SSH destinations and absolute package/binary/CLI/data paths. Do not
publish the config or salt. The probe pseudonymizes peer IDs, machine IDs
and public egress addresses; it never exposes invitation strings or raw CLI
logs.

## Optional exact-package provisioning and bounded cleanup

A dedicated test operator can install the same source-provenance-linked .deb
on all three hosts with the optional script below. Before doing so, provision
the dedicated /opt/swarmcraft-e2e/ directory on each host as writable by the
authorized SSH operator and allow noninteractive sudo for the exact dpkg
install action. It does **not** configure identities, modify signed worlds,
download Minecraft, or approve the EULA.

```bash
python3 scripts/e2e/three_machine/ops.py provision --config "$CONFIG" \
  --deb /private/build/candidate.deb --output "$OUT" \
  --confirm INSTALL-THREE-REAL-TEST-MACHINES
```

The remote preflight reads the Debian `Package` and `Version` control
fields separately, matching `dpkg-deb`'s actual single-field format. Querying
both fields in one command produces labeled lines and is not equivalent;
negative tests reject those ambiguous/multiline values.

The preflight also requires an empty, successful `dpkg --verify` result for
the installed package. Missing, modified or unverifiable dpkg-owned files
block the test. In addition, preflight streams the pinned Debian payload
using `dpkg-deb --fsys-tarfile` and GNU `timeout`, without extracting or
executing archive members. It compares SHA-256 of the Desktop binary and
four exact sibling sidecars to the corresponding installed regular
executables. A clean package database for another build of the same version
is insufficient. All three preflight manifests must match and each stage
must retain those hashes; older receipts without this binding require a new
preflight/run. This is executable-byte evidence, not full package content,
remote attestation or gameplay proof. An independent reviewer must still
check build provenance, package SHA-256 and real-player evidence.

The command fails if the local or remote SHA differs from the expected
candidate package. If one host fails, provision.json records which earlier
hosts were installed; it deliberately does not attempt unsafe uninstall
rollbacks. The field operator starts genuine native GUI and Minecraft clients
in each machine's logged-in desktop session.

After the test and evidence review, staged .deb files can be deleted with
a second **explicit** confirmation. The installed application, players,
canonical worlds and game data are never removed by this script:

```bash
python3 scripts/e2e/three_machine/ops.py cleanup-stage \
  --config "$CONFIG" --output "$OUT" \
  --confirm DELETE-ONLY-STAGED-E2E-DEBS
```

Remote capture additionally records SHA-256 digests and sizes for a bounded
set of log files under each test data profile's logs directory. Full sensitive
log contents remain local for secure operator inspection; they are not
published in the sanitized JSON.

### Explicit Alice crash authorization

After the accepted three-peer checkpoint and surviving-quorum checks, the
operator on **Alice's actual Linux machine** must approve the exact signed
world that will be crashed. Do **not** perform this on a personal save/profile.
The configured data profile must end in `swarmcraft-e2e` and be owned by
the same non-root user running SwarmCraft. The marker must be a newly created
0600 regular file, not a link; the injector never creates it.

Run locally on Alice (replace values with the genuine Alice profile and
64-hex world ID):

```bash
DATA_DIR=/home/e2e/.local/share/swarmcraft-e2e
WORLD_ID=REPLACE_WITH_REAL_64_HEX_WORLD_ID
python3 - "$DATA_DIR" "$WORLD_ID" <<'PY'
import os, re, sys
from pathlib import Path
root = Path(sys.argv[1])
world = sys.argv[2].lower()
assert root.name == "swarmcraft-e2e" and not root.is_symlink()
assert re.fullmatch(r"[0-9a-f]{64}", world)
assert root.is_dir() and root.stat().st_uid == os.geteuid()
marker = root / ".swarmcraft-e2e-crash-approval"
fd = os.open(marker, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
with os.fdopen(fd, "w", encoding="ascii") as stream:
    stream.write("SWARMCRAFT_E2E_CRASH\n" + world + "\n")
PY
```

Review Alice's live GUI/daemon/server PIDs, her disposable data profile,
the world ID, and Bob's signed successor readiness **before** the next crash
command. Without this explicit marker, `run.py crash` fails closed without
opening any target process PID. Remove the marker after the test; never
re-use it for a different world or another player's personal profile.

## Running the scenario

Run from repository root. Set CONFIG to your private config path, OUT to a
private directory, WORLD_ID to the actual signed 64-hex world ID, and PIDS
to a private JSON file of current, genuinely observed process IDs:

    {"alice":{"desktop":1234,"client":1235,"server":1236},
     "bob":{"desktop":2234,"client":2235},
     "carol":{"desktop":3234,"client":3235}}

Launch each installed SwarmCraft desktop with SWARMCRAFT_DATA_DIR set to the
configured isolated profile (without giving the runner your private key or
secrets). The probe requires the native desktop process's actual executable
and data-root environment to match the installed package; the Java server
must have the expected world-bound runtime working directory and a genuine
Java executable with a -jar command. This prevents unrelated processes from
standing in as player/host proof.

Update process IDs after a restart or takeover (including Bob's recovered
server and Alice's post-withdrawal handoff server). False, missing or wrong
PIDs must fail. The remote probe also independently inventories same-user
Java processes with their working directory bound to the exact disposable
world runtime, and the verifier requires that count to match positive supplied
server-PID evidence. Thus omitting Bob's or Carol's server PID cannot silently
make a running world-bound JVM appear absent. Unreadable Java process state,
multiple bound JVMs or inconsistent counts BLOCK the field test. This is a
test-user /proc check, **not** a claim to inspect root-owned or other-user
processes. Independent OS/process review remains mandatory. Each Minecraft client PID is now checked against its actual Java
executable and a supported Fabric launch entrypoint (KnotClient or a
Fabric-loader-backed PrismLauncher entrypoint). A process merely named
`minecraft` or a Java server cannot masquerade as a third player. Unsupported
launchers fail closed until their real provenance is independently reviewed
and a narrowly tested adapter is added. Process presence is auxiliary
evidence, not proof of a successful Minecraft login, join or gameplay.
All twelve phase captures must happen
**in their real chronological order**; the harness does not fabricate them.

```bash
python3 scripts/e2e/three_machine/run.py preflight --config "$CONFIG" --output "$OUT"

# Alice opens the installed GUI, initializes identity, explicitly accepts the
# Minecraft server EULA, creates a signed world, starts genuine Fabric/Minecraft.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage alice_created --world "$WORLD_ID" --pids "$PIDS"

# Bob installs/initializes separately, accepts Alice's signed invitation,
# joins with a real Minecraft client and chooses an allowed hosting budget.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage bob_joined --world "$WORLD_ID" --pids "$PIDS"

# Carol independently accepts invitation, joins real client, sets 0 GB host.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage carol_joined --world "$WORLD_ID" --pids "$PIDS"

# First observe a real established direct path (or legitimate successful
# DCUtR upgrade) between independently networked peers; it must be backend
# connectivity state, NOT just a configured bootstrap address or local ping.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage transport_direct --world "$WORLD_ID" --pids "$PIDS"

# Then deliberately make direct communication unavailable while retaining a
# real configured and reachable relay. Observe active relay connectivity.
# Do not rely on test-loopback or a configured-but-unused relay.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage transport_relay --world "$WORLD_ID" --pids "$PIDS"

# Field operator applies/reverts measured packet loss and a genuine peer
# disconnection at the network/device boundary, captures the transport
# outcome and verifies all clients reconnect without split-brain.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage transport_disrupted --world "$WORLD_ID" --pids "$PIDS"

# Interact in game, observe deterministic marker in all 3 real clients, wait
# until all 3 store the same signed/verified latest accepted checkpoint.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage checkpoint --world "$WORLD_ID" --pids "$PIDS"

# On a DISPOSABLE dedicated test profile, record Alice's live Tauri GUI,
# replication daemon and genuine Minecraft server JVM PIDs. An isolated
# application outage requires all three components to die; Java-only crash
# is explicitly rejected and cannot masquerade as a genuine authority loss.
#
# Before executing crash below, first perform the separately documented
# "Explicit Alice crash authorization" step on the actual Alice machine.
# Unapproved or non-disposable profiles are refused before any signal.
python3 scripts/e2e/three_machine/run.py crash --config "$CONFIG" --output "$OUT" \
  --world "$WORLD_ID" --desktop-pid "$ALICE_DESKTOP_PID" \
  --daemon-pid "$ALICE_DAEMON_PID" --server-pid "$ALICE_SERVER_PID"
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage alice_crashed --world "$WORLD_ID" --pids "$PIDS"

# Confirm surviving-majority quorum, Bob promoted with higher epoch/fencing,
# real Fabric running on Bob, and genuine Minecraft client reconnection.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage bob_recovered --world "$WORLD_ID" --pids "$PIDS"

# After Bob's real Fabric authority takes over, have surviving real players
# act in the world and wait until Bob commits a NEW, signed checkpoint in his
# higher recovery epoch. Ensure Carol has replicated that canonical head.
# Alice must later synchronize the same new head and remain nonauthoritative.
# Bring Alice back; prove she is nonauthoritative, fully synchronized, fenced.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage alice_returned --world "$WORLD_ID" --pids "$PIDS"

# NEGATIVE CASE 1: while Bob is recovered authority, use the genuine
# installed GUI/CLI to arrange SAFE, quorum-backed manual transfer to Alice,
# who still has valid per-world hosting consent and suitable resources.
# Wait for Alice's higher signed epoch/fencing and new replicated canonical
# checkpoint. Only THEN withdraw Bob's persisted per-world hosting consent
# via installed software, explicitly choosing player-only 0 MiB.
# Observe Bob's JVM stopped, Alice's JVM -Xmx within her own consent,
# all three clients still connected, and Bob's consent revision increased.
# Then deliberately request hosting on Bob's installed UI/CLI with revoked
# consent: the real action must be refused and no Bob JVM may start.
# If safe handoff or withdrawal cannot be completed, STOP and report BLOCKED.
# Refresh PIDS with Alice's new server PID before capture.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage bob_withdrawn --world "$WORLD_ID" --pids "$PIDS"

# NEGATIVE CASE 2: Carol, STILL player-only at 0 MiB, deliberately requests
# hosting through a genuine installed authority/host action in her GUI/CLI.
# Human reviewer must capture the real denied result, not self-reported JSON.
# Check Alice remains sole signed authority, no JVM starts on Carol or Bob,
# and all three real clients remain connected. If there is no supported
# action or the request succeeds, BLOCK certification; never bypass guards.
python3 scripts/e2e/three_machine/run.py capture --config "$CONFIG" --output "$OUT" --stage carol_denied --world "$WORLD_ID" --pids "$PIDS"

# Only after independent human review of genuine native desktop, real game
# client, selected network transport and budget evidence:
# Produce a digest of all saved observations and the crash receipt, after
# recording the last phase and before independent reviewer approval. Copy
# observations_sha256 into the private review JSON; never treat this as PASS.
python3 scripts/e2e/three_machine/run.py observations-digest --config "$CONFIG" --output "$OUT"

python3 scripts/e2e/three_machine/run.py verify --config "$CONFIG" --output "$OUT" --review "$REVIEW_JSON"
```

The crash injector requires three distinct PIDs: the test-profile native
Tauri desktop, its SwarmCraft replication daemon, and the real Minecraft
server JVM in the exact world runtime directory. On Linux it first opens a
kernel pidfd for each process, checks executable identity and/or test-profile
ownership **while holding the pidfds**, freezes all three, and sends SIGKILL
through those pinned descriptors. This avoids killing an unrelated replacement
process if a numeric PID is reused between validation and injection. Missing
pidfd support or permissions BLOCK the field test; there is no unsafe
numeric-PID fallback.
A Java-only or desktop-only crash is **not** accepted as authority loss.
This is **a full isolated application-process outage, not physical machine
power loss**; literal machine/ISP power-failure field evidence is a separate
required exercise. It never uses wildcard pkill, unrestricted rm, mocked Java,
pre-seeded replicas or localhost-only peers.

## Hosting withdrawal and denied player-only hosting (issue #120)

These two post-recovery phases are **mandatory** for a READY verdict. The
initial ten phases alone do not prove revocable consent or enforcement against
a player-only host attempt. Run only on dedicated test data: do not forcibly
kill Bob or migrate authority without a genuine signed quorum, safe snapshot
barrier and Alice's verified host eligibility.

At `bob_withdrawn`, require a newer signed epoch and fencing token than
Bob's recovery, a NEW canonical checkpoint copied to all three peers, Alice
as sole active server with her own allowed JVM heap, and Bob's per-world
consent revoked to 0 MiB with a strictly increased revision. Bob and Carol
must continue playing as real Minecraft clients, and no unauthorized JVM
may appear. Deliberately attempt to rehost on Bob after revocation and
capture a genuine refusal in the reviewed media. An unsuccessful or unavailable safe transfer is a **BLOCKER**,
not permission to downgrade the policy or mark the test successful.

At `carol_denied`, deliberately request a host/authority action for Carol
through installed software while preserving her verified player-only 0-MiB
state. Record the actual refusal in a separately reviewed screenshot or
video, along with sanitized backend authority/epoch, consent, server process,
and client evidence. Refusing to make the attempted request or using only a
synthetic CLI message is not a PASS. The verifier checks that no authority
change occurs during this negative attempt and that the last accepted
checkpoint continues replicating correctly.

Both phases require fresh role-specific media entries named
`hosting_withdrawal` (Bob) and `player_only_denial` (Carol), and explicit
independent-review flags
`bob_withdrawal_and_safe_handoff_observed`,
`bob_rehost_attempt_denied_after_withdrawal` and
`carol_player_only_host_denial_observed`. The hash verifier alone cannot
inspect pixels or establish that a rejected command was genuine. The reviewer
must verify the actual installed-software behavior, redaction and timings.

## Host consent and real JVM heap observations (#84 dependency)

The harness expects the eventually integrated Agent 03 local consent contract
at `control/<world-hex>/hosting-consent.json`, containing schema version 1,
the actual fixed-width world ID and local peer identity, explicit enabled
state, `heap_mib` and positive consent revision. It **never creates or edits**
these records. Missing, malformed, wrong-device or wrong-world records are
reported unavailable, and the final verifier stays BLOCKED.

At the signed three-peer checkpoint, Alice and Bob must each have explicit
opt-in with an allowed nonzero heap, while Carol must have a visible explicit
revocation/0-MiB player-only record. The verifier checks that Alice's running
Minecraft server process has a real `-Xmx` flag equal to Alice's allowed
heap and Bob's recovered Java process uses Bob's independently chosen limit.
Carol may never become a Java authority while remaining player-only.
Consent snapshots and revisions are rechecked after Bob's takeover and
his subsequent opt-out. These observations do not replace authenticated
quorum or signed recovery.

The `-Xmx` JVM argument is a **heap** limit only, not a guaranteed total
RSS/cgroup limit. Real runtime memory pressure and OS-level process cap
behavior still require explicit independent evidence and review. Agent 03's
own contract marks actual policy integration, GUI support and OS-level hard
memory enforcement as unfinished; this harness does not bypass those safety
gaps or make them green by inspecting a JSON file.

## Exact canonical snapshot-head evidence on replicas

The verifier uses the actual `worlds/<worldhex>/metadata/canonical-snapshot-head.postcard`
file generated by Rust's `swarm-storage` on *each* installed peer.
The remote head probe traverses directory descriptors with `O_NOFOLLOW`,
rejects symlinked parent directories, nonregular or multiply linked heads,
and reads only bounded bytes; injected path aliases cannot silently count as
a canonical persisted head. The remote
probe calculates the bounded SHA-256 of those exact postcard bytes; it never
interprets this SHA as the BLAKE3 manifest hash. The matching persisted head
contents, plus the CLI's successful `world verify` (signed manifest, link
chain, blob verification and canonical namespace checks) and matching state
roots, epoch, number and fencing token, are all required at the checkpoint.
Matching head digests are also required after Alice's return, and Bob must
have committed a NEW snapshot number under his new recovery epoch. All three
machines must have replicated that post-recovery canonical head; reusing only
the old pre-crash manifest cannot certify durable failover.

The separate migration supervisor's `snapshot_hash` is optional runtime
diagnostics; it can be absent on Carol's deliberately player-only/nonhosting
replica when the daemon correctly refuses runtime launch. This must not
incorrectly mark a genuine signed replica as missing. The *canonical head*
itself remains mandatory, and absent, unreadable, symlinked, oversized or
different head records fail closed.

## Captured software and runtime versions

Each backend capture now records the canonical world Minecraft version and
Fabric Loader version from the real installed SwarmCraft CLI; the verifier
requires agreement across Alice, Bob and Carol at the accepted checkpoint.
For an active Minecraft JVM, the harness resolves the *actual running Java
executable* from its world-bound PID and executes that binary's `-version`
command. Alice's authority JVM and Bob's recovered authority JVM must both
provide a bounded, sanitized nonempty Java version string. The 32-byte
package SHA-256, package-manager version and source commit remain recorded
separately. A matching version is **not sufficient package provenance**;
independent QA must also verify the actual exact-SHA build run and artifact
digest. Version fields contain no hostnames, private paths or raw log text.

## Binding reviewed observations to immutable bytes

After all twelve phases, run `run.py observations-digest` and place its 64-hex
`observations_sha256` into the reviewer file. The digest covers the sanitized
preflight JSON, all twelve timestamped phase JSON records, and the guarded
application-crash receipt in canonical order. Any edit to a stage record after
the reviewer signs off invalidates the digest and causes final verification
to fail closed. Store the source observation JSON and a SHA-pinned copy
of the redacted media package at the linked evidence URL. This digest does
not prove that a remote machine produced genuine data; that still requires
independent inspection of the signed-state, native-app and game evidence.

The verifier also requires Bob's Minecraft client to be present after his
signed join, Carol's client after hers, and both surviving client/desktop
processes to be observed after Bob's takeover. Those observations are
necessary, **not** sufficient evidence that a real player connected.

## Evidence and final review

The "transport_direct" and "transport_relay" captures now independently
require actual backend connectivity to report direct/hole-punched and active
relay transport respectively. Configured but inactive relays are explicitly
rejected. If no genuine direct path is available on this network set, do
**not** fake it: run a separate independent-network scenario where possible,
or keep the overall certification BLOCKED. Packet-loss/disconnect evidence is
captured as a stage but still requires external measured-loss/router logs
and real client reconnection review; a JSON stage alone does not prove it.


Record native GUI installation/first-run/EULA/invitation screens, genuine
Minecraft server and client versions and logs, signed world ID, real player
session and deterministic shared marker screenshots/video from all three
clients, accepted snapshot hash/state root, epoch and fencing changes, Bob's
consent/budget enforcement, Carol's 0 GB role, real direct or DCUtR/relay
transport selection, client reconnections, stale-Alice rejection and absence of
duplicate authority. Include a separately reviewed test for relay fallback,
packet loss/disconnections and operator-confirmed network classes. Redact IPs,
tokens, invitations, keys and account names before publishing artifacts.

### Mandatory redacted media manifest (role-specific)

The reviewed evidence must now include **25 distinct image/video files** with
SHA-256 checksums in the private `$OUT/evidence/` directory. The
`review.example.json` file includes an `artifacts` array; populate it with
exactly one object per required `kind` and `role`:

```json
{
  "kind": "marker_before",
  "role": "alice",
  "file": "evidence/marker_before/alice.png",
  "sha256": "64 lowercase hex characters of the actual file"
}
```

Required evidence categories:

- `native_install` for Alice, Bob, Carol.
- `client_join` for Alice, Bob, Carol.
- `marker_before` and `marker_after` for Alice, Bob, Carol; show the same
  deterministic world state in all **genuine** Minecraft client sessions.
- `signed_invite` for Alice, Bob, Carol (show that joins use the genuine signed
  invitation flow, but **redact invite tokens**).
- `hosting_budget` for Bob and Carol (real backend-enforced consent and
  explicit 0 GB player role, not a decorative UI selection).
- `eula_consent` for Alice.
- `transport_direct` and `transport_relay` for Bob, captured from the
  actual selected libp2p connection (not simply a configured relay).
- `disconnect_reconnect` for Bob after network disruption.
- `alice_crash` and `alice_fenced` for Alice.
- `hosting_withdrawal` for Bob, showing real persisted zero-budget revocation,
  increased revision, safe transfer to Alice, denied rehosting, and continuous
  player access.
- `player_only_denial` for Carol, showing a genuine rejected attempt to host,
  with 0 MiB consent, no server JVM and unchanged signed authority.

Images must be PNG/JPEG; videos may be WebM/MP4. Every file must have a
matching lowercase SHA-256, a correct media signature and a distinct digest.
Symlinks, paths escaping `$OUT/evidence`, missing items and reused images are
rejected; the final verdict includes a digest of the checked manifest.
Ensure the reviewer checks the **actual content**; matching file hashes
cannot prove genuine gameplay, privacy redaction, or authenticity on their own.
Store originals with appropriate privacy controls; only publish explicitly
redacted proof. Do not confuse the synthetic PNGs used by unit tests with
real acceptance artifacts.

An independent reviewer fills review.example.json with booleans **only after**
examining the corresponding evidence and adds a public sanitized evidence URL.
The automated verifier additionally checks exact package/commit, three distinct
machines/egress routes, three signed memberships, valid replicated snapshot,
Bob as proven successor before Alice is killed, legitimate recovered generation,
restored accepted checkpoint and Alice's nonauthoritative return. Missing
evidence blocks certification. Human checkbox attestations are not independent
machine cryptographic attestations; a READY verdict must be accompanied by the
actual reviewed artifacts.

## Isolated optional GitHub Action

Run the harness locally using the commands below. The retained
`.github/workflows/three-machine-certification.yml` has **manual dispatch only**
and is restricted to a separately approved, isolated self-hosted field-lab
runner. It never runs on push, PR, a schedule, or a GitHub-hosted runner.
It performs **preflight only** if explicitly requested, using three repository secrets:

- SWARMCRAFT_E2E_CONFIG_JSON — private config matching workflow source commit.
- SWARMCRAFT_E2E_SSH_PRIVATE_KEY — scoped field-lab SSH identity.
- SWARMCRAFT_E2E_SSH_KNOWN_HOSTS — independently verified host-key pins.

The manual preflight uses isolated temporary SSH credentials rather than
writing to the runner account's existing SSH configuration or identities.
Use directly resolvable SSH targets in the secret configuration (not aliases
that rely on a personal SSH config). Prefer an ephemeral lab runner; a
hard-killed job may require secure cleanup of its temporary files.

A green preflight means only that three installed .deb packages and network
endpoints passed preliminary checks. It does **not** mean the complete E2E
scenario passed. The currently interactive game/GUI test must be performed on
real machines and its external evidence reviewed before the verifier can
return READY. No full E2E CI run URL exists until the real lab is provisioned.

## Local negative unit checks

```bash
python3 -m compileall -q scripts/e2e/three_machine
python3 -m unittest discover -s scripts/e2e/three_machine -p 'test_*.py' -v
```

Clean up **only** the named test-owned processes and explicitly isolated
profiles/VMs after evidence retention. Stop worlds via their safe durability
barrier if possible; never silently delete user saves.

**Current blocker:** no connected three-machine field lab, E2E credentials or
reviewed real-client artifacts were supplied, and the #84/#87 integrated
candidate remains to be certified. Thus no field PASS, no certified package SHA,
and no full E2E CI URL can truthfully be reported.

## Physical-machine fault supplement

The core process-crash and real-player/consent gate above is unchanged.
After it passes and is independently reviewed, use
[the physical-fault field runbook](PHYSICAL_FAULT_FIELD_RUNBOOK.md) for
separately observed sleep, hibernation, power-loss and device/network-loss
exercises. The additive read-only probe and verifier distinguish kernel
boot identity and suspend-aware clock observations from application process
suspension, bind exact original JVM identity and successor generation,
and require independent physical-event and real-game media review.
No actual physical run is certified by the local harness tests.
