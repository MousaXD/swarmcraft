# Authority Recovery in SwarmCraft 0.2.x

This document describes the crash-recovery path implemented by the current preview runtime.

SwarmCraft has one Minecraft simulation authority per world at a time. It does not distribute ticks or chunks across multiple simultaneous authorities.

The recovery design prioritizes **canonical safety first, then liveness**. A peer does not become authoritative merely because it noticed a failure first.

## Recovery overview

For a multi-member world, the normal path is:

```text
current authority
    |
    | signed leases + fresh quorum acknowledgements
    v
live authority permit

current authority disappears
    |
    v
lease/recovery delay expires
    |
    v
survivors compare canonical state
    |
    v
deterministic eligible successor
    |
    v
signed durable recovery ballot
    |
    v
majority votes / recovery certificate
    |
    v
new Recovery epoch + higher fencing token
    |
    v
fresh current-generation lease quorum
    |
    v
live authority permit
```

The ballot/certificate step is durable and monotonic. It replaced the v0.1 preview's single next-generation reservation mechanism.

---

## Normal authority leases

For a multi-member world, the accepted authority periodically sends a signed `AuthorityLeaseGrantV1` for the exact accepted `(epoch, fencing_token)` generation.

A replica accepts the lease only when protocol, membership, identity and generation checks succeed.

The authority counts fresh acknowledgements from non-banned canonical members. A local `authority.permit` heartbeat is refreshed only while the required quorum is fresh.

Acknowledgement freshness is measured from the outbound request's local
monotonic send time, not the time its response arrives. A delayed response
cannot restart a lease's freshness window. Current authority/generation and
durable recovery fences are checked on acknowledgement; an old rejection
cannot remove a newer unrelated acknowledgement. This is not a proof that a
previous JVM has exited.

The Fabric bridge watches this permit for multi-member worlds. If the permit stops changing, the Minecraft process is fenced and terminated rather than being allowed to continue writing as if it still held canonical authority.

This permit is a local runtime enforcement mechanism. It does not replace the signed canonical epoch/lease state.

---

## Crash detection

A replica considers recovery only when all relevant safety conditions are satisfied, including:

- the accepted authority is no longer an authenticated connected peer;
- the world is not in durable sleep;
- the local peer is a non-banned, authority-eligible member;
- the recovery delay/window has opened;
- enough peers are visible to satisfy quorum;
- the candidate has a verified local copy of the canonical snapshot.

Recovery does not use wall-clock timestamps as canonical ordering. Runtime expiry/delay decisions use local monotonic time, while canonical authority ordering comes from epochs, fencing tokens, signed records and recovery rounds.

---

## Canonical recovery view

Survivors exchange fresh `WorldStatusV1` state.

A peer is included in the recovery view only when its status agrees with the candidate's accepted canonical base on the critical fields used by recovery, including:

- world ID;
- accepted epoch;
- canonical sequence;
- latest snapshot hash;
- state root;
- compatibility fingerprint.

Peers that are stale, incompatible, banned, storage-only or otherwise authority-ineligible do not become candidates merely because they are reachable.

Automatic crash recovery requires a visible majority of the canonical active membership. It does **not** silently fall back to solo mode after an unclean authority crash.

Among eligible candidates with the same accepted state, deterministic authority ranking chooses the successor.

---

## Durable recovery ballot

The elected candidate creates a signed `RecoveryBallotV1` anchored to one exact canonical base.

The ballot binds at least:

- world ID;
- base epoch and fencing token;
- target epoch and fencing token;
- monotonically increasing recovery round;
- candidate peer identity/public key;
- canonical base snapshot hash;
- canonical base state hash;
- canonical membership hash.

The target generation advances monotonically from the accepted base.

A ballot is not permission to run Minecraft. It is a proposal to recover a specific canonical base into a specific next authority generation.

---

## Durable promises and votes

Each voter validates the ballot and persists its highest accepted recovery promise before allowing that vote to matter.

A recovery promise prevents a peer from later helping an older/incompatible round gain authority.

Important properties:

- the round is monotonic for the same recovery base;
- a higher valid round can renew the same candidate on the same canonical base, but cannot change an already promised candidate identity;
- a voter rejects stale rounds; an already formed certificate is not proved absent merely by observing a higher round;
- a ballot on a different canonical base is not interchangeable with the current recovery attempt;
- votes are signed and bound to the ballot/candidate/round.

The local candidate also persists its own promise/vote through the same durable path.

---

## Recovery certificate

Once the candidate collects a quorum of valid votes matching the ballot, it builds a `RecoveryCertificateV1`.

The runtime validates the certificate shape against canonical membership and verifies the included signatures.

The certificate is persisted **before** the new recovery epoch is promoted.

Production recovery vote writes, certificate staging and direct successor
publication revalidate the exact signed predecessor, canonical snapshot
manifest and signed membership under the storage world transaction lock.
Ordinary new checkpoint, membership prepare/record/descriptor, and transfer
writes refuse an unresolved future recovery promise under that same lock.
Ordinary epoch publication also refuses a future durable vote or pending
recovery certificate under the lock; it cannot bootstrap over surviving
recovery evidence when the accepted epoch is missing. Exact replay of an
already accepted ordinary epoch is not a new publication. This is a
denial-only storage fence, not a new authority transition or a proof of
old-writer quiescence.
The checked publication path validates unique canonical voter signatures and
the original majority threshold, and refuses to replace a different pending
certificate. Local promotion additionally requires the candidate's exact
durable vote in the certificate. Proof and successor publication are
serialized; a crash between their durable writes leaves the proof staged.
The caller still checks runtime eligibility, consent and payload integrity.
A promise is consumed only after checking the actual signed accepted epoch
and fencing token, and its exact signed bytes are archived before removal.
These guards do not implement arbitrary conflicting-promise reconciliation,
nor do they certify every non-recovery control transition or old-writer exit.

A staged majority certificate also fences its predecessor on a replica that
did not vote for it. The shared recovery-evidence check covers canonical
checkpoint, configuration, membership, transfer, sleep and ordinary epoch
writes, as well as daemon lease/permit and live freshness checks. An
unaccepted observation cannot substitute for the actual accepted epoch.
Ordinary production epoch publication checks the signed expected predecessor
and exact next epoch/fence under the transaction lock; this is not a
substitute for the caller's transition-specific authorization. With a pending
certificate, only replay of the exact durable existing vote is idempotent;
a new or higher-round vote cannot replace it. The candidate restores its
exact durable self-vote and ballot, even without a staged certificate.
A peer's authenticated rejection (including the maximum reported round)
is an abstention for that request, not an instruction to raise the round
or discard other voters' signed evidence. A delayed failure or refusal
is scoped to the requesting peer and ballot hash. With no local durable
promise a fresh candidate begins at round one; lost or conflicting
history must not be repaired by guessing a larger round. Pending proofs
still require an exact durable matching self-vote. Inconsistent or
malformed evidence stays blocking. This prevents refusal-driven round
churn; it does not bound storage growth from other signed higher-round
requests or resolve a true incompatible quorum of durable votes.

On source `63d0f4e`, all eight local consensus-process scenarios actually
ran and passed, including the exact-certificate restart and three- and
five-voter quorum recovery, with no capacity skips. The strict four-case
runner retained case-specific markers, exit status and host memory samples.
The runtime supervisor was intentionally omitted in these isolated debug
process tests, not in production. This qualifies the local consensus
scenarios, not real Minecraft termination, authenticated gameplay, or
independent-host safety. See the continuation handoff for the raw evidence.


That ordering matters: a crash after the certificate write but before epoch promotion can resume the exact durable signed ballot and certificate. The candidate still needs its matching local promise, the exact accepted predecessor, verified checkpoint, committed membership, visible quorum, runtime capability and local hosting consent. Every certificate signature is rechecked. Neither stored certificate presence nor restart grants a live permit.

---

## Recovery epoch

After a valid durable certificate exists, the candidate promotes a new `EpochRecordV1` in recovery mode.

The new record advances:

```text
epoch        = base_epoch + 1
fencing      = base_fencing_token + 1
```

and remains anchored to the verified canonical base state.

The recovery epoch is replicated together with its quorum certificate. A peer must not accept a recovery epoch merely because the record is correctly signed by the candidate; the recovery proof matters.

---

## Recovery authority remains quorum-dependent

Winning the recovery ballot is not a permanent blank check.

While running in Recovery mode, the accepted authority must continue to satisfy the runtime's recovery/quorum requirements and obtain fresh current-generation lease acknowledgements before the local authority permit remains live.

If the required quorum disappears, the local permit is cleared and the Minecraft authority is fenced rather than continuing indefinitely from a partition minority.

This keeps three separate concepts distinct:

- **elected recovery successor**;
- **accepted recovery epoch with quorum proof**;
- **currently live Minecraft authority with fresh lease quorum**.

---

## What happens if the elected successor dies?

The current implementation deliberately locks an already accepted recovery
value (candidate, key, canonical base and target generation), including when
the candidate disappears. Raising the round does not authorize changing that
value. The process-level `recovery_successor_dies` regression kills a candidate
after it has persisted a majority certificate, verifies that another candidate
cannot obtain a conflicting permit, restarts the certified candidate and
requires the exact original certificate to be adopted. It does not demonstrate
takeover by a different candidate while the certified one stays unavailable.

Lease acknowledgement freshness is bound to the original local request send
time, authority generation and exact signed membership record observed by the
requester. The local publisher holds the canonical world transaction lock
across its final durable-state checks and permit publication. It recounts
authenticated acknowledgements after lock acquisition and again immediately
before the visible heartbeat replacement (after staging and fsync). A denied
replacement may advance the private counter floor, but cannot refresh the
visible permit. A stale tick cannot erase a future signed recovery reservation;
superseded reservation bytes are archived before removal. These checks are
local serialization and freshness checks, not a signed remote roster receipt
or proof of remote JVM termination. On the receive side, the acknowledgement
and local monotonic lease observation are now serialized under the same
world lock against durable recovery, membership, transfer and sleep decisions.
The voter must be an actual active signed member. A replica whose membership
has not yet promoted may acknowledge the exact accepted successor only from
its signed immediate predecessor roster: for Recovery, the original signed
majority proof must match that roster; a changed ordinary authority must
match the committed signed transfer. This catch-up allowance does not permit
local runtime publication before the roster has promoted. The clock check immediately before rename
does not bound arbitrary operating-system scheduling or filesystem delays.

A durable vote for the next generation also fences renewal of the predecessor's
authority lease, even after voter restart. A dissenting voter does not count
toward an old-generation lease or fresh game-route proof; independently signed
majorities are still required. Corrupt or unreadable promises deny renewal.

### Incomplete competing promises — unresolved boundary

An interrupted election can persist minority promises without a locally
available complete certificate. Absence of a certificate on the observing
device does not prove that another device never collected one. In a three-voter
world, for example, A's vote for candidate X may be the only such vote, or B
may already have signed X as well. A cannot distinguish those histories by
waiting for a timeout. Clearing its vote or allowing a new candidate at a
higher round could destroy the majority-intersection protection.

A safe continuation must distinguish a known certified value from an election
for which no certificate can possibly exist. This requires a separately
reviewed, durably recorded and authenticated reconciliation protocol; a new
round, missing file, stale status, disconnected candidate or clock timeout is
not such evidence. Direct recovery and verified historical replay support narrow adoption of a
known, independently verified majority certificate over an exact-base minority
promise. The local signed vote remains immutable and is archived before removal
after durable publication. The certificate must bind the same predecessor,
checkpoint and original signed voter set; a different-candidate promise must
not belong to a voter included in the competing certificate. This does not
authorize a new vote, arbitrary conflict resolution, or takeover without a
known certificate.

Immutable authority and membership history now uses a shared exact-or-absent
publication boundary. New archives are staged and synchronized before rename;
an exact existing record is re-synchronized, including its enclosing directory
and containing namespace, before a caller may replace or retire live state.
An existing mismatched record or linked archive namespace is refused, not
repaired by replacement. This also applies to first-contact publication's
exact intent and prerequisite records. Membership certificate history no longer
writes partial records directly to final archive names. The world lock
serializes supported writers. On Unix the file and directory synchronization
is explicit; Windows continues to use write-through rename and file flushing,
not a claimed equivalent directory-fsync guarantee. Actual sudden-power-loss
and native filesystem behavior remain separate qualification.

Exact recovery-vote retries and candidate restart confirmation now recheck
the stored promise under the canonical base lock and require the file and
directory synchronization boundary to succeed. Confirmation cannot create a
missing promise or replace another ballot. Local candidate certificate
staging also confirms its exact self-vote; a retry of an already staged exact
proof re-synchronizes its existing slot(s) before epoch publication.
This addresses the visible-rename/failed-directory-sync window in these
recovery paths; it is not a blanket proof of every control-record replay,
native power-loss qualification or remote runtime quiescence.

Same-value higher-round votes now preserve the exact previous live promise
in the existing content-addressed recovery-promise history before replacing
it. The same world transaction holds through archive and replacement.
An exact archive replay confirms the archive directory synchronization before
proceeding; conflicting bytes or storage failure leave the live vote/fence
in place. Exact same-round replay requires the same ballot and voter bytes.
This retains historical signed evidence prospectively; it does not reconstruct
votes overwritten by older versions, establish that a missing vote never
existed, or change certificate adoption rules. Each replacement retains
another history record; bounded growth/retention and round-churn policy
remain separate work. Never discard evidence merely to restore liveness.

A separately scoped [certificate-exclusion reference](rfcs/recovery-certificate-exclusion.md)
now specifies a conservative bound over irreversible frozen reports from the
original voter set, including all missing voters and superseded rounds. Its
finite model validates one possible no-known-certificate path under a fixed
canonical base and ideal durable authenticated journals. It does not implement
production freeze records, a new voting phase, mixed-version fencing or
old-writer quiescence, and does not authorize clearing real promises.

Before activating a reconciliation transition, independently verify:

- one exact predecessor, checkpoint, signed voter set, generation and value;
- non-equivocating durable votes and proof that previously issued votes cannot
  form a competing certificate, including votes from unavailable peers;
- serialization of snapshot publication, membership/transfer preparation and
  recovery promises under the appropriate canonical transaction boundaries;
- old-writer quiescence: voter lease expiry is not by itself proof of managed
  Minecraft process exit, and delayed lease responses and permit watchdog
  timing must be included in the proof;
- preservation of signed evidence across interruption/restart and authenticated
  replay, with no automatic timeout clearing or mixed-version bypass;
- full negative process tests and independent real-machine partition,
  predecessor-exit and saved-marker acceptance.

Until that protocol is qualified, retain conflicting promises, withhold
uncertified authority and offer the separately documented verified
recovered-copy workflow when it applies. It creates a different private world,
not a takeover of the original.

---

## Returning stale authority

When the old authority returns, its earlier epoch/fencing token is stale.

It must not regain canonical write permission simply because it still has old local files or a previously valid signature.

The returning peer synchronizes from accepted current state through authenticated replication/recovery rules. Old-generation lease/permit state cannot renew the newer accepted authority generation.

The safety rule is simple:

> A valid signature from an old authority does not make an old generation current.

---

## Network partition behavior

For a multi-member canonical world, a partition minority must not continue claiming normal quorum-backed authority.

If the current authority loses fresh quorum, its permit eventually stops and the Fabric runtime is fenced.

A surviving partition can recover only when it can form the required canonical majority and agree on the exact accepted base state.

Automatic crash recovery never lowers the quorum threshold merely because availability is poor.

Solo mode is a separate, explicitly signed world-policy path and is not a generic escape hatch for unclean multi-member authority failure.

---

## Clean sleep/wake is different from crash recovery

A graceful world shutdown produces a signed durable sleep record after the final verified snapshot is committed.

Wake is therefore not treated as an ordinary unclean missing-authority election. A single-member world can use the safe direct wake path. A multi-member world records explicit wake intent, verifies the signed sleep generation and exact sleeping snapshot, and then requires the canonical surviving majority to certify one new recovery generation before any live authority permit is issued.

The three-daemon process acceptance gate proves this sleep-record-bound quorum wake path through a new fenced generation, a single live authority permit, runtime readiness, sleep-record clearing, and exact snapshot-lineage continuation. A multi-member world without surviving quorum remains safely blocked.

---

## Product boundary

The control-plane recovery and successor-runtime orchestration described here are implemented and process-tested.

The complete player experience is **not yet seamless**.

Current missing integration work includes:

- automatically directing/reconnecting players to that successor runtime;
- repeated full Minecraft gameplay handoff testing across real networks.

Do not translate "authority recovery is implemented" into "Minecraft host migration is already seamless."

---

## Related implementation and acceptance docs

- [Implementation status](IMPLEMENTATION_STATUS.md)
- [Recovery acceptance](RECOVERY_ACCEPTANCE.md)
- [Release gates](RELEASE_GATES.md)
- [Network validation](NETWORK_VALIDATION.md)
- [`crates/swarm-cli/src/daemon.rs`](../crates/swarm-cli/src/daemon.rs)
- [`crates/swarm-consensus/`](../crates/swarm-consensus/)
