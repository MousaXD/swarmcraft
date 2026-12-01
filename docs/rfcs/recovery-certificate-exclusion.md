# Excluding an unseen recovery certificate before a new election

**Status:** restricted reference model and conditional safety argument.
No production record, wire message, storage transition, runtime permission,
or mixed-version activation is implemented. This is not approval to clear
a promise, change a candidate, or wake the original world.

## Problem and exact current source

The ordinary V1 recovery path fixes a voter's value across higher rounds.
See `Storage::promise_recovery_ballot_at` and `same_recovery_base` in
`crates/swarm-storage/src/state.rs`, `evaluate_recovery_ballot` in
`crates/swarm-consensus/src/recovery.rs`, and
`validate_certificate_voters` in `crates/swarm-storage/src/recovery_v2.rs`.
A vote for a different candidate is not authorized merely by a higher round.
A majority certificate includes matching signed ballots/votes, original
non-banned voters, distinct identities and an eligible candidate. The known
exact-base majority adoption path can reconcile minority dissent without
rewriting the original vote. None of these mechanisms proves that an unseen
certificate was never assembled.

For three voters A, B, C, A may have voted for X and B for Y. The absence of a
certificate at A and B cannot exclude C having sent X a vote. Even permanently
freezing A and B is insufficient: X could already hold A+C. Time, lack of
a local proof file, reachability and candidate death are not evidence of
absence. The same danger applies to superseded rounds: different latest
rounds do not prove that earlier votes never matched.

## Restricted proof model

Select one independently verified, stable original roster of active voters
and one exact accepted predecessor. The context must bind world, predecessor
record hash, epoch/fence, next generation, checkpoint manifest/state root,
signed membership hash, all original voter identities/keys and candidate
eligibility. All such bindings are abstracted into a single fixed context in
the model. Host-ineligible replicas remain voters; a roster change cannot
remove a missing voter from this proof.

Assume honest, non-equivocating voters, durable journal state without rollback
or cloning, authenticated unforgeable records, and no other valid old-phase
base or voter universe for the transition. Every old vote ever emitted by one
voter for this transition has the same exact value, though it may belong to
a different round. This latter property follows from the current fixed-value
rule only if its storage and history assumptions hold.

A proposed new **irreversible old-phase freeze** operation, serialized with
all old vote creation and old authority controls, persists the exact known
old value (or proof of never voting), then emits a signed report. It must not
emit any new old-phase vote afterward, including after restart. A report
cannot be inferred from a missing file. Known pending or accepted certificate
evidence must instead use positive reconciliation.

Let N be the original voter count, q = floor(N/2)+1 the unchanged majority,
F the set of distinct valid frozen reports, U = N - |F| the missing voters,
and S(v) the number of reports whose historical locked value is v. Reports of
never voting contribute no support. The conservative exclusion condition is:

```
U + max_v S(v) < q
```

Use zero for the maximum when no report contains a prior value. All missing
voters are counted as potentially supporting each possible candidate, even
if presumed dead, unreachable, or absent from a newer unproven roster.
Count old locked values across *all* rounds, not merely equal latest rounds.

**Argument:** For any old ballot value and round, each valid vote must be
from an original voter. A frozen reporting voter can only have emitted that
value if its locked value matches. Every nonreporting voter could have
emitted it before or after proof construction. Therefore every possible old
certificate has at most U + S(v) distinct votes, including delayed and
previously collected signatures. If this is below q for every value, a
valid old certificate cannot exist now or become complete later, regardless
of missing-voter behavior within the original honest-voter assumptions.
If the condition fails, the conservative model cannot exclude an old
certificate. It does not conclude that a certificate actually exists.

Examples:

| Original voters | Frozen reports | Missing | Maximum old support | Decision |
| --- | --- | ---: | ---: | --- |
| 3 | One X, one Y | 1 | 2 | Refuse |
| 3 | One X, one Y, one never-voted | 0 | 1 | Exclusion possible |
| 3 | Two never-voted | 1 | 1 | Exclusion possible |
| 5 | Three distinct values | 2 | 3 | Refuse |
| 5 | Four distinct values | 1 | 2 | Exclusion possible |
| 5 | Three never-voted | 2 | 2 | Exclusion possible |

A frozen majority is neither a blanket proof of absence nor a new quorum
rule. The bound is sufficient, not necessary for a particular concrete
round history. It intentionally refuses when differing latest rounds may
have shared an earlier matching round.

## One new phase, not multiple replacement elections

The reference allows exactly one reset phase per exact original base. New
votes and certificates have a distinct, deterministic signing domain.
Every voter must independently verify a sufficient exclusion proof and
durably freeze its own old slot before voting in the new phase. The original
old vote and exact evidence remain retained. Different sufficient proof
subsets refer to the same reset slot: treating each proof hash as a separate
election namespace would permit conflicting resets. The new-phase value
remains immutable across rounds, and its certificate must contain the
original strict majority, exact matching votes, and independently verified
exclusion evidence. No old signature may be reused as a new-phase vote.

Majority intersection then excludes different new-phase values, provided
each correct original voter durably binds its one value. Exclusion prevents
intersection between an old certificate and a valid new-phase certificate.
The model does not establish a way to abandon a certified value, complete
an election whose proof cannot be obtained, or reset repeatedly. A failed
freeze attempt may reduce liveness. Exact positive certificate adoption
must remain possible even when a freeze attempt cannot prove exclusion.

## Production evidence-preservation prerequisite

The existing same-value higher-round promise path now archives the previous
exact signed ballot and vote before replacing the live promise, under its
existing world lock. The archive format is the content-addressed recovery
promise history already used for retirement. An interrupted archive-only
operation retries exact bytes and confirms directory durability; conflicting
history fails closed. This is an evidence-retention change, not implementation
of frozen reports, new signing domains, a phase transition or an exclusion
verifier in production. It neither recovers historical votes lost under
older readers nor proves that absent records represent never-voted state.
Bounded retained-history growth and round churn require independent review
before relying on the complete history for a production freeze.

## Requirements before any activation

- Independently review the canonical-base and original-roster invariant,
  including delayed membership prepares and commits, conflicting checkpoints,
  device retirement, solo branches and all historical replay paths. If any
  competing valid base or voter universe is possible, this proof does not
  apply. Never silently substitute the current reachable set.
- Define bounded canonical signed freeze records and a unique domain for
  new-phase votes/certificates. Verify exact signed voter identity, key,
  original membership, predecessor, complete checkpoint and all prior
  durable decisions. Retain original evidence, detect malformed or
  contradictory reports, and do not create a never-voted report merely
  because a current promise is missing. Freeze must span the canonical
  world transaction, old leases/votes, membership/transfer/snapshot/sleep
  operations, staged certificates and retirement guards.
- Persist freeze before releasing its report; persist independently verified
  exclusion before any new-phase vote; archive exact old evidence and resume
  the same state after interruption. Ensure publication, receive, discovery,
  historical replay, and downgrade paths cannot bypass the phase boundary.
  A legacy reader that ignores a new sidecar cannot be assumed fenced.
  Require a separately reviewed incompatible-reader/realm cutover and
  actual downgrade, crash, filesystem and transport fault evidence.
- Known certified candidate unavailability is a different problem. A
  quorum certificate for that candidate prevents this exclusion proof.
  Do not revoke it by timeout or invent its successor signature.
- Old-writer quiescence is **independent**. The current 5-second lease,
  2-second settlement delay and 6-second permit observation watchdog
  (`daemon.rs`, `authority_permit.rs`) do not prove remote JVM exit.
  A fresh ACK can precede a late visible heartbeat; an old runtime may
  continue until its own watchdog observes expiry. For an arbitrarily
  paused process, expiry is not a proof of actual termination. A
  no-certificate proof restricts election evidence, not physical writes.
  Define and independently verify the actual resource-enforced fencing or
  positive quiescence contract, including start/stop, in-flight streams,
  scheduler stalls, durable saves and receipt ordering. Do not silently
  lengthen a timeout and claim a distributed termination guarantee.
- Require real authenticated process tests for hidden old signatures,
  simultaneous exclusion collectors, delayed/lost reports, crash before
  and after each durable write, conflicting replay and mixed readers;
  then actual independent-host Minecraft partition, old-writer termination,
  authenticated reconnect and preserved saved marker under safe capacity.

Until those gates are complete, the current production fixed-value rule,
known-certificate adoption and recovered-copy workflow remain unchanged.
No new protocol is registered and no real promise is cleared by this work.

## Reference verification

The self-contained model and tests are in
[`research/recovery-reconciliation`](../../research/recovery-reconciliation/).
They are intentionally outside production packages and assume ideal records
and atomic durable state, not actual cryptographic or persistence evidence.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover \
  -s research/recovery-reconciliation -p 'test_*.py' -v
```

On the 2026-12-01 baseline `7b69eb41fb36319e94187c7fe8ea05fc61c1e805`,
all 11 tests passed. The independent completion oracle enumerated 18,247
report patterns and 259,384 assignments of missing-voter values over
original rosters of one through five voters, agreeing with the bound in
every case. Of those patterns, 9,813 excluded any possible old majority
under the conservative abstraction. The new-phase test enumerated 7,840
assignments over three and five voters and found no conflicting majority.
Explicit schedules cover old signatures surviving higher rounds, freeze
restart, distinct phase certificates, known certificate refusal, wrong
identity/context, duplicate votes, insufficient proof, different proof
subsets, headless voters and a previously missing voter joining only after
its own freeze. These are finite reference checks, not a model of all
possible production histories or a distributed protocol certification.
See [retained test log](../../research/recovery-reconciliation/evidence/20261201.txt).
