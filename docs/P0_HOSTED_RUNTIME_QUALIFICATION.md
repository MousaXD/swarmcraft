# P0 hosted runtime qualification

Approved 2026-12-01 by the operator in the continuation mission, PR
[#143](https://github.com/MousaXD/swarmcraft/pull/143). This is an explicit
exception to local-first CI, not permission to publish, merge, change
protection rules, dispatch release jobs or replace field tests.

## Trigger and evidence

After reviewing and locally checking the candidate, the repository owner
applies the `p0-hosted-qualification` label to the same-repository
`integration/sabathon-p0-20261123` → `main` PR. A subsequent source change
requires another explicit approval/label event. Do not repeatedly reapply
the label to obtain a green result. The workflow uses only standard free
`ubuntu-24.04` runners, read-only contents access, pinned action revisions,
exact PR head checkout, bounded jobs and seven-day evidence retention.
Run and attempt IDs, exact revision, OS/architecture, command exit status,
raw test summaries and log SHA-256 are retained. Raw summaries can include
nested subprocess results: do not sum them without deduplication.
Artifacts are from disposable test identities, never a real player profile.

The Rust matrix covers storage, CLI library/binary, player/control
integration, remaining CLI integration, network/consensus/core and
metadata/security. Ignored live provider and physical field tests are
outside this hosted scope. The strict recovery job fetches locked build
dependencies first and uses the existing offline eleven-case gate with
all original admission guards. It verifies every scenario and completion
marker independently. Fabric builds and executes the shipped server and
client policy checks.

## Actual runtime scope and limits

Two independent runners exercise existing actual Minecraft acceptance
entry points with the exact candidate bridge:

- Single-peer normal launch and orphan/controller-loss safe relaunch
  (`scripts/agent6-real-runtime-acceptance.sh`). In hosted mode the Linux
  observer validates PID, boot ID, namespace and start ticks against the
  durable ownership record, holds a pidfd before injecting the fault, and
  records actual exit before cleanup. It does not equate a missing permit
  or closed socket with process death.
- Three-peer signed gateway handoff/recovery
  (`manual_transfer_process_gate::hosted_live::real_minecraft_gateway_handoff_and_recovery`).
  Hosted evidence mode kills the authority daemon only, not its JVM or
  process group, checks the exact JVM remains live, then observes its
  independent exit and captures successor process identity, epochs, last
  permit sample, recovery certificate and Fabric logs. The ordinary
  historical group-kill variant remains distinct. The test uses real
  status and optional actual Java reconnect protocol checks, not an
  authenticated Microsoft player session.

Official runtime acquisition uses the existing production installer and
the authorized disposable test EULA acceptance path. Before any server
launch, require the exact Minecraft 26.1.2, Fabric loader 0.19.3,
installer 1.1.2 and Fabric API 0.155.2+26.1.2 artifact hashes and source
URLs, and the exact built candidate bridge. Pins are recorded from
retained verified official downloads; mismatches block launch. The
installer's upstream metadata selection may advance, in which case the
test must stop rather than silently accepting different bytes. No
Minecraft or third-party binaries are committed or uploaded. Java 25
and Gradle 9.5.1 are used; record actual Java version. No admission
threshold, runtime process guard, or signed authority policy is changed.

Neither narrow runtime test is the full nine-case mission. In particular
daemon/controller-loss may fence independently of permit expiry; do not
claim the latter from an exit alone. Separate quorum isolation, daemon
suspension, stale permit replay, real hung shutdown, old-host reconnect,
suspend/resume and canonical-operation fencing remain outstanding, as do
complete relative fencing/activation timing and negative controls.
The aggregate deliberately refuses P0 qualification until an actual
nine-case evidence verifier is implemented and all required cases pass.
Failed/skipped/cancelled/incomplete jobs and missing or wrong-run evidence
never establish qualification. Actual physical-machine sleep, independent
network/devices, authenticated gameplay, native Windows/macOS and release
certification remain distinct field gates.
