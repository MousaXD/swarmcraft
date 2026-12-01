# Prime #2 managed-runtime permit observer checkpoint

2026-12-01, 07:21 +04. Isolated worktree
`.worktrees/sabathon-prime2-fabric-permit-20261201`, branch
`agent/sabathon-prime2-fabric-permit-20261201`, based on integration 2088e03.
The integration coordinator PID 1407554 was active, addressing certified
minority dissent; no integration files were edited by this continuation.

## Changes

- 0ee581bf92532fa0ccf604a2e115cf72dee7bf2a: the Rust managed launcher supplies
  its exact signed epoch/fencing generation to Fabric. The Java watchdog
  accepts only a bounded parsed unsigned heartbeat for that generation,
  retains its observed high-water mark across invalid input, denies route
  readiness on missing/malformed/wrong-generation/rolled-back input, and
  cannot renew an expired observation with a late update. Its existing
  save-and-terminate action is retained. A required-permit legacy launcher
  without the binding does not attest readiness. The isolated reference
  launch intentionally supplies no permit/binding, so remains denied.
  Upgrade matched Rust/bridge components after stopping the old runtime.
  Rust's local permit watch also retains its observed high-water mark across
  invalid/missing/wrong-generation observations.
- a731b0d0981ce4939a7f956c1f88429582d12019: Gradle's normal build now actually
  runs both standalone regression mains, with only their two class files
  excluded from framework discovery. The initial Java 25 build compiled
  and assembled but failed at :test because Gradle 9.5.1 discovered no
  framework tests. The fix does not globally disable discovery or future
  JUnit failures.

## Reproducible local evidence

- Pure observer: 81 assertions with Java 17, then Java 25 in the actual
  Fabric Gradle build. Existing runtime challenge policy: 113 assertions
  passed. Normal offline Gradle build after the task wiring fix: exit 0.
  Initial failure retained at /tmp/swarmcraft-prime2-fabric-permit-build.log;
  successful rerun at /tmp/swarmcraft-prime2-fabric-permit-build-rerun.log.
  Full bridge classes compiled against the pinned Minecraft/Fabric versions.
  JAR inspection confirmed the observer classes are present, regression
  test classes absent. Artifact SHA256
  63d945c65abb16ce6c9e8558bd1243a2354d9231116f9db33d140fad6258c9d8.
  No artifact was installed into a live profile or published.
- Java 25.0.5.1+2 and Gradle 9.5.1 were downloaded from official Adoptium
  and Gradle distributions into private /tmp/swarmcraft-prime2-toolchain.A1Aqxk,
  and verified against the official SHA256 files. No system package was
  installed or replaced. Gradle cache is private; normal pinned dependencies
  resolved in the first run. Retain this directory for the integrated build;
  a reboot may clear /tmp.
- Exact isolated Rust permit module compiled directly with rustc --test
  against the existing real compiled integration dependency set, under the
  shared Cargo lock. All 15 tests passed (including the new replay
  regression). Evidence /tmp/swarmcraft-prime2-permit-rust.dWAAZK/result.log.
  This is scoped module evidence, not a whole-Cargo or live-runtime build.
  The exact same new regression was inserted into a disposable copy of
  the original 2088e03 module and compiled against the same real dependency
  artifacts: it FAILED at the replay refusal assertion (exit 101),
  independently reproducing the old false acceptance. Retained log:
  /tmp/swarmcraft-prime2-permit-before-after.I8VVnN/original.log.
- 54 release tests, workflow/version checks, CLI formatting and diff
  checks passed. No hosted CI or release mutation.

## Integration and remaining validation

After the active coordinator releases its lock, check for overlapping edits,
review and cherry-pick the two commits. Run whole-Cargo CLI unit and binary
regressions under the shared lock, then build the matched bridge on the clean
integrated source. Use the existing toolchain if still present:

```sh
umask 077
flock -x /tmp/swarmcraft-sabathon-cargo.lock env CARGO_BUILD_JOBS=1 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --locked --offline --jobs 1 -p swarm-cli --lib --bin swarmcraft -- --test-threads=1
tools=/tmp/swarmcraft-prime2-toolchain.A1Aqxk
export JAVA_HOME="$tools/jdk-25.0.5.1+2"
export GRADLE_USER_HOME="$tools/gradle-home"
(cd minecraft/fabric && flock -x /tmp/swarmcraft-sabathon-cargo.lock "$tools/gradle-9.5.1/bin/gradle" --offline --no-daemon --no-parallel --max-workers=1 -Dorg.gradle.jvmargs='-Xmx1536m -XX:ActiveProcessorCount=2' --console=plain build)
```

The account-wide runtime ownership record still blocks actual Minecraft
admission until legitimately resolved. A matched real Fabric/JVM process
gate, real authenticated gameplay, native/independent-machine/hosted gates
remain required. The Java observer is denial-only and does not prove
distributed majority or predecessor process exit: its save-and-terminate
request still depends on actual process execution. General old-writer
quiescence and interrupted-election liveness remain separate obligations.
No backlog acceptance upgrade and no production certification claimed.
