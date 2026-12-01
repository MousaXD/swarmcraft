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
