# Prime #2 isolated recovery evidence handoff

2026-12-01, 06:55 +04. This is an isolated, locally committed test-tooling
continuation, not an integration or field acceptance claim.

- Base: integration `b1a0f5390ef63cf7de4dec237bee45466d840e05`.
- Branch: `agent/sabathon-prime2-recovery-evidence-20261201`.
- Worktree: `.worktrees/sabathon-prime2-recovery-evidence-20261201`.
- Integration coordinator flock PID 1372755 was active throughout; its
  later commit `63d0f4e` fences pending recovery evidence and was undergoing
  independent process qualification. No integration worktree mutation,
  Cargo build, hosted CI, push, or real Minecraft attempt by this continuation.
- `899be146a0cffeb9918a9b6ed3f7077f744d3832`: complete eight-case strict
  recovery gate, exact suite/test/marker/exit/summary validation, explicit
  full-matrix result and omitted cases. Seven classifier tests passed;
  historical real single-case restart transcript classified PASS, combined
  multi-suite transcript INCOMPLETE, actual failed retry FAILED.
- `5d77708cc85d7e4dff37e437bf674ffe7a93cf87`: preserve pre-crash candidate
  logs, sample real contribution checks and memory during critical waits,
  move restart marker after stale predecessor convergence and no-permit
  assertion. Rust formatting and seven classifier tests passed; Rust
  compilation and actual process execution of these isolated changes
  remain pending. Observer-side checks are not daemon admission evidence.

The coordinator should review and cherry-pick the two test commits only
when holding the exclusive integration lock and when no qualification run
is in progress. Check for overlapping changes first. Reproduce:

```sh
umask 077
cargo fmt -p swarm-cli -- --check
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/e2e -p test_recovery_process_gate.py
flock -x /tmp/swarmcraft-sabathon-cargo.lock env CARGO_BUILD_JOBS=1 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --locked --offline --jobs 1 -p swarm-cli --test consensus_partition_safety --test recovery_successor_dies --no-run
python3 scripts/e2e/recovery_process_gate.py --output "$(mktemp -d /tmp/swarmcraft-recovery-parent.XXXXXX)/evidence"
```

See [strict gate contract](RECOVERY_PROCESS_GATE.md). Only run the process
matrix with sufficient sustained memory and clean tracked source. The
existing ownership probe still refuses additional JVM admission; do not
clear or bypass it. Native Windows/macOS, actual authenticated gameplay,
physical independent machines and exact-SHA hosted verification remain
separate gates. No change to the 68-item acceptance counts.

## Follow-up inspection — 2026-12-01 07:01 +04

The integration coordinator still owns the lock. Its exact code revision
`63d0f4e6a0f04a45e89cc825b7f3319de4153af4` has now passed the four
strict-marker recovery scenarios, as recorded in
`/tmp/swarmcraft-recovery-parent.0JMEoI/evidence/result.json`:
certificate restart (49.94s), three voters (18.38s), five voters (19.44s),
and promise fence (27.70s). The stronger isolated classifier independently
accepted each of the four original single-case transcripts without
modification. The other four partition cases passed in 53.53s, with no
capacity skip in `/tmp/swarmcraft-sabathon-20261201-pending-proof-other-partitions.log`.
This is meaningful current-revision consensus-process evidence, not a
new run of the isolated eight-marker gate or real Minecraft qualification.

All 221 lightweight checks passed on isolated HEAD c1456a1 (54 release,
33 native acceptance contracts, 15 artifact, 112 three-machine harness,
7 classifier); workflow policy, version/protocol, formatting and diff
checks passed. A Git merge-tree dry run with 63d0f4e reported no conflict.
Actual integration and Rust compilation of the isolated test changes
remain pending. No remote changes made during this follow-up.

## Integrated qualification — 2026-12-01 07:07 +04

At 07:02:21 the prior coordinator released its lock; Prime #2 acquired
exclusive coordinator flock PID 1400365. The clean tracked integration
baseline matched remote cb794a5. All four isolated commits cherry-picked
without conflict as e77d036, f3b600a, 938ab9e and c8f65c4.

Exact integrated revision `c8f65c41ce1c0751ada86b5452689aff218cca7e`:
both Rust process test binaries compiled offline with the shared Cargo lock
and one build job. The actual complete strict eight-case gate then passed
with no skipped or omitted cases. Retained evidence:
`/tmp/swarmcraft-prime2-full-gate.kX3ao6/evidence/result.json`
(SHA256 `83f8334d248333db5cbc834c1189c140a90f773f2f330003e579a6474c503e00`).

| Case | Result | Test time |
| --- | --- | --- |
| certificate-restart | PASS | 49.38s |
| three | PASS | 20.17s |
| five | PASS | 20.14s |
| promise-fence | PASS | 27.54s |
| membership-churn | PASS | 15.40s |
| withdrawn-successors | PASS | 12.78s |
| divergent-membership | PASS | 13.30s |
| removed-voter | PASS | 11.74s |

Every case's exact suite, name, marker, exit status and successful summary
qualified. The report explicitly has full_matrix_qualified=true and
not_run=[]. Candidate restart diagnostics ran and the final marker followed
the stale predecessor convergence/no-permit assertion. Minimum sampled
host available memory across the run was 4966 MiB. The 221 lightweight
tests were repeated successfully on the integrated revision; workflow,
version, Rust formatting and diff checks passed. No production Rust source
changed from the prior coordinator's verified 63d0f4e code checkpoint.
No further live Minecraft test was attempted: read-only ownership probe
still refuses, with the unchanged ambiguous record hash
7d3712784b1079b451a657218c7a02d8b136ced52553526faf91b95a0c635bbf.
The outstanding real-runtime and external release gates remain open.
