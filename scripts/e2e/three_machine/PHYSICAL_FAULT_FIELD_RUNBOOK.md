# Physical-machine fault field qualification — SwarmCraft P0 phase 2

**Status: implementation and local verifier tests only; real field verdict
BLOCKED until an exact installed candidate, three independent physical
machines/networks, genuine Minecraft clients and independent review exist.**

This is an additive Linux physical-fault gate. The existing
[three-machine process-crash and player/consent field run](README.md) remains
mandatory, as does the [desktop gameplay runbook](SABATHON_DESKTOP_FIELD_RUNBOOK.md).
A hosted Linux process suspension, application SIGKILL, synthetic fixture,
reboot, clock delta, SSH timeout or verified route alone is not physical-device
or authenticated gameplay evidence. No source or release gate is bypassed.

## Candidate and prerequisites

The baseline qualified on 1 December 2026 is exact commit
`f09e01dc4cbf869d2a2276094140264b07a5358f`:
[hosted runtime qualification](https://github.com/MousaXD/swarmcraft/actions/runs/46664548288)
and [independent receipt addendum](https://github.com/MousaXD/swarmcraft/pull/143#issuecomment-7314232662).
A local field-tooling commit is separate from the installed candidate source.
Record the actual **candidate** source SHA in the private field config, and
separately record the **harness** revision, not the tooling SHA as a substitute
for the application build SHA.

1. On a suitable authorized Linux builder, produce the regular shipping
   Debian package from that exact clean tracked application source. Follow
   the local steps in [CI_LOCAL_FIRST.md](../../../docs/CI_LOCAL_FIRST.md)
   and `.github/workflows/main-installers.yml` for four locked release
   sidecars and the shipping Tauri configuration. Do not dispatch or publish
   a workflow. The hosted runtime qualification did not build a Debian
   installer. Keep the build log, source SHA and tree, toolchain versions,
   .deb metadata and SHA-256, and all five installed executable hashes.
   An earlier installer of the same application version is not equivalent.
2. Independently install that exact package on three dedicated Linux
   physical test devices on distinct real networks, under a non-root test
   user and private `swarmcraft-e2e` data root. Verify actual package
   provenance, SSH host keys, separate initialized identities, compatible
   Java/Fabric/Minecraft and legitimate authenticated client accounts.
   The operator—not the harness—accepts the EULA and sets consent.
3. Run the entire existing three-machine field journey and its independent
   media review first, including Alice's guarded application-process crash,
   recovery to Bob, safe return to Alice, Bob's hosting withdrawal, and
   Carol's player-only denial. Retain the config, preflight, all twelve
   stages, crash receipt, independent review and original redacted media.
   The supplemental script re-runs the core verifier; it cannot trust an
   arbitrary saved READY flag.
4. For the supplemental cases, explicitly re-enable Bob's hosting consent
   with the normal installed GUI/CLI. Carol remains player-only at 0 MiB.
   Alice must be the sole current authority with a fresh verified successor
   Bob, safe signed checkpoint, all three legitimate clients and identical
   replicated state. Re-enable no other user or host.

## Private operator session

From the harness checkout, set the variables to real, private paths (not
example records). Do not expose salt, credentials, invitation tokens, raw
machine IDs, player PII or remote addresses in public logs.

```sh
umask 077
CONFIG=/private/field/config.json
BASE=/private/field/core-run
BASE_REVIEW=/private/field/core-review.json
OUT=/private/field/physical-run
WORLD_ID=REPLACE_WITH_REAL_LOWERCASE_64_HEX_WORLD_ID
PIDS=/private/field/pids.json
python3 scripts/e2e/three_machine/run.py verify \
  --config "$CONFIG" --output "$BASE" --review "$BASE_REVIEW"
```

The core verifier must return READY. The physical directory must be new or
owned by the operator with mode 0700, separate from the core evidence
directory. Use a separate controller that will not be suspended or powered
off, and synchronize real device clocks normally before testing. PIDs are
the actual installed desktop, client and server PIDs, refreshed at each stage
as documented by the core harness. Omission of a server PID cannot hide a
live world-bound Java process.

The physical probe is read-only: it never issues signals, power commands,
firewall changes, runtime/consent actions or arbitrary remote shell commands.
The existing core run's separately authorized application crash mechanism is
unchanged. Only carry out physical faults with the device owner's explicit
permission on disposable, backed-up test equipment and dedicated saves.
Never use a daily workstation, shared infrastructure or personal save for a
power-loss test. If safe hardware operation is unavailable, stop and report
BLOCKED.

## Required chronological cases

Run in this order: `suspend`, `hibernate`, `power-loss`, `network-loss`.
For each case select `CASE`, and record distinct actual media on the devices
and independent observer. The gate requires three ordered captures per case:

```sh
CASE=suspend
python3 scripts/e2e/three_machine/physical.py capture \
  --config "$CONFIG" --base-output "$BASE" --base-review "$BASE_REVIEW" \
  --output "$OUT" --case "$CASE" --stage before --world "$WORLD_ID" --pids "$PIDS"
```

Before capture: all three independently verify the same canonical head,
stable per-player loopback gateway, signed authority and legitimate client
sessions. Record the actual accepted in-game marker and inventory. The
before record captures Alice's exact JVM PID/start ticks and a salted boot
fingerprint, Bob's explicit consent revision, and clocks. If the command
does not succeed, do not begin the fault.

With the reviewer observing, apply **only** the selected fault to Alice's
dedicated device:

| Case | Physical action and evidence |
| --- | --- |
| suspend | Real supported system sleep while the authorized server is active. Preserve same boot across resume. Remain asleep for at least 60 seconds and until the successor observation succeeds. |
| hibernate | Real supported OS hibernation to disk and later resume, not sleep or a fresh login after reboot. Require same kernel boot identity and suspend-aware clock advance. Unsupported hardware or ambiguous resume evidence stays BLOCKED. |
| power-loss | Owner-operated actual interruption of power to the disposable machine, without graceful app/OS shutdown; no automated power action. Retain independently reviewed physical event evidence and later a new boot identity. A clean reboot is not this case. |
| network-loss | Owner-operated genuine device/network link interruption with Alice still powered and awake. No global firewall changes or impacts to other users. Require unchanged boot and no significant system-suspend clock delta. |

The reviewer must positively establish the physical action, duration, scope
and that Alice remains unavailable to the other two voting peers until Bob's
new verified route is observed. A suspended process, a VM simulation, or
inability to SSH to Alice is not evidence of that physical event.

On **Bob and Carol**, while Alice is still unavailable, observe legitimate
signed majority recovery (do not preseed a certificate or alter the epoch).
Bob should start the new genuine Minecraft JVM with the opted-in heap,
restore the last accepted world marker, and verify the same loopback route
on both surviving real clients. Do not advance the canonical checkpoint with
new gameplay before the restored state-root observation. Refresh Bob's JVM
PID in the private PIDS file and capture:

```sh
python3 scripts/e2e/three_machine/physical.py capture \
  --config "$CONFIG" --base-output "$BASE" --base-review "$BASE_REVIEW" \
  --output "$OUT" --case "$CASE" --stage survivors --world "$WORLD_ID" --pids "$PIDS"
```

The script probes only Bob and Carol at this stage. The new signed authority,
strictly advanced epoch/fencing token, restored state root, exact live JVM,
consent and both current gateway proofs must pass before Alice is allowed
to return. A failed/partial remote capture is retained and blocks that case;
do not alter the earlier JSON or blindly retry to obtain a green receipt.

Only after the successor capture succeeds, restore Alice's machine/network.
Observe the genuine existing old-host fencing and denial of a stale hosting
attempt via supported installed software. Do not manually kill the old JVM
to manufacture termination evidence. Do not edit authority/consent/permit
records, remove ownership evidence, or start a duplicate JVM. Have the
surviving players commit a **new** signed checkpoint in Bob's recovery
epoch and verify convergence on all three machines, including Alice. Alice's
client may reconnect to Bob through the same stable localhost gateway, but
Alice must remain nonauthoritative with no world-bound server. Record actual
client gameplay, new marker and the stale attempt's refused result.
Refresh PIDS, then capture:

```sh
python3 scripts/e2e/three_machine/physical.py capture \
  --config "$CONFIG" --base-output "$BASE" --base-review "$BASE_REVIEW" \
  --output "$OUT" --case "$CASE" --stage returned --world "$WORLD_ID" --pids "$PIDS"
```

This capture checks the original PID/start identity against the returning
machine's actual /proc and boot identity; a still-live old PID/start pair
is not allowed, even if it is absent from the world-runtime inventory.
A same-boot PID reuse is distinguished from the original JVM. It is a
sampled post-return absence/exit observation, not a continuous remote
pidfd observer and not a measurement of the precise moment of termination.
A changed boot excludes the old kernel process identity but does not prove
power loss. Bob's exact successor JVM must persist across both observations.
The two survivors' boot IDs and suspend-aware clocks must remain consistent.

On same-boot suspend/hibernate, the conservative lower bound for increased
CLOCK_BOOTTIME minus CLOCK_MONOTONIC must be at least 30 seconds. On the
network-only case, the difference must remain within 2 seconds. This is a
fault discriminator, not a replacement for the production lease expiry
contract. Clock uncertainty or unsupported hibernation stays BLOCKED.
The old JVM may have existed in suspended state when the successor became
active; the sampled observations do not prove disjoint physical lifetimes
or continuous fencing during an unobserved outage. Independent review must
establish no accepted conflicting authoritative operation in the exercise.

## Review and aggregate

Generate the canonical digest only after all three captures are complete:

```sh
python3 scripts/e2e/three_machine/physical.py observations-digest \
  --config "$CONFIG" --base-output "$BASE" --base-review "$BASE_REVIEW" \
  --output "$OUT" --case "$CASE"
```

For each case use
[physical-review.example.json](physical-review.example.json) as a template
at `$OUT/$CASE/review.json` (mode 0600). Copy the exact candidate commit,
package SHA, returned base binding and observations_sha256. Never set the
review flags before independent review. Fill the actual reviewer and
trusted HTTPS evidence reference. Under the case's `evidence/<role>/`
directory provide five genuinely distinct, reviewed and redacted media
files: Alice before, Alice physical fault (from an independent observer
where necessary), Bob and Carol actual survivor gameplay, Alice return
fencing/denial. Hash each file and bind the exact path, kind and role.
Screenshots/video may establish observations that the machine probes
cannot; the integrity verifier cannot authenticate their contents. Media
must not be reused from another fault case or the core field run. Keep
private originals and sensitive diagnostics on the test devices.

```sh
python3 scripts/e2e/three_machine/physical.py verify \
  --config "$CONFIG" --base-output "$BASE" --base-review "$BASE_REVIEW" \
  --output "$OUT" --case "$CASE"
```

An individual READY means the exact case's structural checks and declared
independent review are complete; it is not a release or general physical
guarantee. Do not claim READY from a digest or capture success. Retain
stdout/stderr and actual exit status in the private evidence archive.

Before the next case, use the **normal signed safe transfer** from Bob to
Alice with both opt-ins and all three peers, await the new verified canonical
generation and checkpoint, and refresh PIDs. Never reset the world or
replay a prior snapshot to restart a case. After all four complete in order:

```sh
python3 scripts/e2e/three_machine/physical.py verify-all \
  --config "$CONFIG" --base-output "$BASE" --base-review "$BASE_REVIEW" \
  --output "$OUT" > "$OUT/final-verdict.json"
```

Only a successful exit with READY, all four results and their exact candidate
and review bindings supports this supplemental field gate. Missing,
incomplete, out-of-order, substituted or unreviewed evidence blocks the
aggregate. A partial capture cannot be overwritten; retain it and start a
new separately reviewed run if necessary.

This does not certify Windows/macOS, full network-class coverage, real
player auto-reconnect on every supported launcher, sustained multi-world
relay fairness, production regional/ownerless gameplay or signed release
publication. Those gates remain separate.
