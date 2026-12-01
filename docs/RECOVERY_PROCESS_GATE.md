# Strict local consensus recovery evidence

Run the gate from a reviewed, clean tracked checkout on a Linux machine with
adequate sustained hosting capacity. Coordinate with other agents so that
no one changes the checkout during the run. The runner serializes Cargo
through the existing Sabathon Cargo lock. It does not acquire the integration
coordinator lock on the operator's behalf.

```sh
python3 scripts/e2e/recovery_process_gate.py \
  --output "$(mktemp -d /tmp/swarmcraft-recovery-parent.XXXXXX)/evidence"
```

The default matrix covers all nine consensus partition scenarios, the
certificate restart scenario, and certified recovery under changed live
candidate ranking:

| Case | Required outcome |
| --- | --- |
| three | Three-voter old quorum loss and surviving majority recovery |
| five | Five-voter old quorum loss and surviving majority recovery |
| promise-fence | Durable recovery promises refuse predecessor lease renewal |
| certificate-restart | Restart resumes the exact durable majority certificate |
| membership-churn | Uncommitted voter expansion cannot replace the old majority |
| withdrawn-successors | Peers with withdrawn consent receive no authority permit |
| divergent-membership | Divergent membership cannot manufacture two quorums |
| removed-voter | Stale removed voter is fenced and receives exact revocation |
| connected-dissent | A connected minority reports the maximum round; an independent majority certifies the original round without round escalation or a competing permit |
| certified-dissent | Disconnected minority adopts the exact certified value without rewriting its signed vote; a fresh majority restores the permit |
| certified-changed-ranking | A staged majority certificate resumes its original candidate despite a higher-ranked ready peer, with replica convergence and an exclusive live successor permit |

Use repeated `--case` arguments to select a diagnostic subset. A successful
subset has `verdict: PASS` for that selection only; it must not be interpreted
as full matrix acceptance. Only successful execution of all eleven cases sets
`full_matrix_qualified: true`. The `not_run` array explicitly lists all
omitted or unexecuted cases, including those left after an early failure.
Earlier ten-case receipts retain their historical scope; they do not qualify
the newly expanded matrix.

Each case requires the exact Cargo integration suite, one named libtest
invocation, the matching scenario completion marker, a final `ok`, one
successful test summary and a zero process exit code. Known capacity skips,
source changes, wrong or missing markers, truncated logs and combined
multi-test transcripts cannot qualify. Output includes the source revision,
exact command, raw logs and per-second memory samples. Memory samples are
diagnostic, not proof of admission or old-writer termination.

The certificate-restart fixture also samples the disposable candidate's
actual contribution check and host memory during critical waits. These are
observer-side checks, not the daemon's own admission result. Initial and
restarted daemon logs use separate files; the pre-crash candidate log is
included in the transcript, and an early exit or timeout reports the relevant
daemon log. The final restart marker follows the original authority's
convergence and no-permit assertion, not merely candidate promotion.

The extra completion markers are printed only after the corresponding
existing scenario assertions succeed. The gate changes no authority,
quorum, consent, resource or runtime ownership policy.

This is local consensus-process evidence, not real Minecraft, production
native installation, client or independent-host certification. The runner
does not clear an ambiguous JVM ownership record, and a successful
consensus test does not establish that a real Java process can be admitted.
