# Sabathon continuation handoff

## Coordinator checkpoint — 2026-12-01, 04:30 +04

- Worktree: `.worktrees/sabathon-p0-integration-20261123`, branch
  `integration/sabathon-p0-20261123`.
- Starting HEAD: `a31e9093fc8fde45344663a6ec2500804458ee08`.
  Direct `git ls-remote origin` confirmed integration at that SHA and main
  at `aaffac22e32547983f1fd558af6eb32c0da4917b`. Local origin/main
  agrees; 222 integration-only commits, zero main-only commits.
- Coordinator uses an exclusive live flock on
  `/tmp/swarmcraft-sabathon-coordinator.lock`, outside the worktree.
  At this checkpoint holder PID 1153966, coordinator shell PID 1153972.
  A later agent must acquire the lock itself; never remove it based on age.
- Existing untracked `apps/desktop/test-artifacts/` preserved. No changes
  to main, old branches, daily data, or historical evidence.
- Specialist: independent QA worker (run
  `38eb5680-5182-4a33-9e39-6806a8661561`, worker-1), read-only review of
  the candidate diagnostics and native QA diff. No write/build permission.

## In-flight work

- Candidate Diagnostics start/stop now clears prior notices before validation,
  defers success until reconciliation, and suppresses success on failure.
- Native desktop runner requires an enabled completed action and rejects a
  visible networking error even if a success notice is also present.
- Files: `apps/desktop/frontend/src/components/DiagnosticsView.svelte`,
  `apps/desktop/frontend/tests/source-parity.test.mjs`,
  `scripts/acceptance/native_desktop_qa.py`,
  `scripts/acceptance/test_native_desktop_qa.py`.
- Local validation on the working diff: acceptance 33/33, frontend scripts
  3/3, Svelte typecheck 0 errors/warnings, Vitest 84/84, source parity 30/30,
  Vite build and CI policy (5 workflows) passed. `git diff --check` passed.
- No installed candidate requalification or exact-HEAD hosted CI. Do not
  count unit/contract tests as a native platform or gameplay pass.

## Remaining gates and accounting

- Tracker inventory: 55/68 scoped LOCALLY VERIFIED (80.9%), 10 IN PROGRESS,
  2 EXTERNALLY BLOCKED, 1 NOT STARTED. No newly fully accepted item.
  Historical 75% merge/60% production estimates are not recalculated
  scores; maintain conservative status until applicable acceptance evidence.
- Preserve Svelte shipping cutover gate. Latest retained native artifacts
  are on `d6e79b0`, not the present HEAD; candidate retry had a driver
  disconnect without established cause. See `research/native-desktop/evidence/`.
- Remaining P0: installed signed invite-to-play, real game session reconnect
  and marker preservation, host handoff/crash recovery, readiness states;
  authentic independent three-machine/network testing, Windows and both
  macOS architectures, production signing/notarization, exact-SHA CI.
- Disk initially 22 GiB free (96% used), about 5 GiB available RAM. Serialize
  any Cargo builds with `flock -x /tmp/swarmcraft-sabathon-cargo.lock` and
  two jobs. Do not delete caches/evidence or use the daily desktop account.
- Next: review diff and specialist findings, finish scoped validation,
  commit coherent changes, update this handoff and release coordinator.
  Resume with `git status --short --branch`, `git log -5 --oneline`,
  `git ls-remote origin refs/heads/integration/sabathon-p0-20261123 refs/heads/main`,
  `lslocks | grep swarmcraft` and this handoff; obtain lock before writing.

## Verified checkpoint — 2026-12-01 04:42 +04

Four scoped local code commits, not pushed:
- `c453e01b1a1d70154330461d2b7a07727936affb` diagnostics reconciliation UI/acceptance guard.
- `12bb49e32d7184153949a6cff1548a63700aa5ac` exact package names and embedded Fabric identity/version/environment at prepublication, staging and published-preview checks.
- `b88ccecdc322572aa4327154393cbdc985de1cb3` compiled candidate browser regression covering delayed/rejected reconciliation, busy state, blank listen validation and stale status denial.
- `7ae213cc64a5d4013d2f8d06b953fb50a94b2ce5` current code HEAD: shared durable solo-branch/conflict and recovery-reservation fences for actual remote vote signing and local authority verification.
- Initial broad CLI run: 203 passed, 14 failed, 8 ignored under workstation umask 0002; strict rerun with umask 077 and two test threads: library 217 passed, 8 explicitly ignored; binary 55 passed; zero failures. Reproduction: `umask 077; flock -x /tmp/swarmcraft-sabathon-cargo.lock env CARGO_BUILD_JOBS=2 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test -p swarm-cli --bin swarmcraft --lib --locked --jobs 2 -- --test-threads=2`. Log: `/tmp/swarmcraft-sabathon-20261201-cli-tests.log`.
- Release tests 42/42; version check 0.5.1, wire protocol 1. Browser: `SWARMCRAFT_BROWSER_VARIANT=candidate SWARMCRAFT_BROWSER_ARTIFACTS="$PWD/apps/desktop/test-artifacts/sabathon-20261201-net-status" node --test apps/desktop/tests/desktop-browser-webdriver.test.mjs` passed all three viewports, with mocked IPC. Keep evidence; not native acceptance.
- All four read-only specialists returned reports (runtime worker initially timed out but subsequently started and completed). No specialist writes/builds. Worker 1 QA refinements integrated; worker 2 conflict finding integrated; worker 3 publication identity findings integrated. Worker 4 identified native stale snapshot across daemon restart, dropped process handle on kill without termination confirmation, and candidate omission of selected-world gateway restore. These remain open until tested. No demonstrated duplicate authority or end-to-end exploit.
- Next in-flight operation: investigate/implement process-generation-scoped native connectivity and confirmed stop ownership before candidate gateway reselect; run desktop Rust suite under same shared lock. Current tracked code clean, existing untracked evidence preserved, handoff untracked until checkpoint documentation commit. Coordinator still owns flock. No other build or specialist active at this instant.

## Verified checkpoint — 2026-12-01 04:51 +04

- Added `d47501d2340aaebe8b7610116e3e97d897219922` (generation-guarded gateway queue and bounded retry on candidate daemon restart) and `e0c1b68091dc1b8c65d92a68008d9a2ec682e4d1` (per-process private connectivity file, fail-closed lost-observation and termination fences, current-generation automatic invite/diagnostics, unchanged explicit manual invite path). No authority proof bypass.
- Desktop Rust tests 75/75 including generation and observation loss; command `umask 077; flock -x /tmp/swarmcraft-sabathon-cargo.lock env CARGO_BUILD_JOBS=2 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml --locked --jobs 2 -- --test-threads=2`. Log `/tmp/swarmcraft-sabathon-20261201-desktop-tests.log`. Formatting passed with the Desktop manifest alone (using --all traverses an unrelated nested workspace; no change to main). Rust unit tests are not installed IPC qualification; staged historical sidecars used for build prerequisites, not executed as current code.
- Desktop/route contracts 29/29, candidate source parity 30/30, compiled candidate and shipping real-browser fixture each passed three viewports. Candidate failure-once listener regression checked only current selected world reselected on retry; mocked native bridge, not live route verification. Evidence `apps/desktop/test-artifacts/sabathon-20261201-gateway-restart/`, `apps/desktop/test-artifacts/sabathon-20261201-shipping-regression/`. Logs `/tmp/swarmcraft-sabathon-{gateway,shipping}-browser.log`.
- Before live regression: exact code HEAD e0c1b680; tracked code clean; six verified local commits, 228 ahead main/0 behind, remote integration still a31e9093. No hosted CI. Xvfb unavailable on current PATH and historical sidecars are not exact-HEAD, no safe fresh installed-app matrix established. Old test-only Java 25 and Gson probe toolchain removed from /tmp; retained Fabric JAR and reconnect JAR hashes agree with November 26 evidence, no Fabric source changes since historical baseline 530ebda. Optional Java probe omitted explicitly on this run; real native Minecraft status remains mandatory. No change to host network settings or daily profiles.
- Starting one fresh-invite, sleep and founderless real-server wake gate on disposable roots; exact command below. Available RAM about 7 GiB, disk 51 GiB free; route-selected IPv4 is private; no other Cargo lock holder or Java workloads observed. Run under private umask and serialized Cargo lock. Gate owns its child process groups. Do not start another Cargo or real Minecraft run concurrently. Log `/tmp/swarmcraft-sabathon-20261201-real-wake.log`.
  `umask 077; export SWARMCRAFT_FABRIC_MOD_JAR="$PWD/minecraft/fabric/build/libs/swarmcraft-fabric-0.5.1.jar"; unset SWARMCRAFT_RECONNECT_PROBE_CLASSPATH; flock -x /tmp/swarmcraft-sabathon-cargo.lock env CARGO_BUILD_JOBS=2 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --locked --offline --jobs 2 -p swarm-cli --test manual_transfer_process_gate hosted_live::fresh_private_invite_real_sleep_and_founderless_wake -- --ignored --nocapture --test-threads=1`

## Live regression and new advisory — 2026-12-01 04:56 +04

- Real process gate on e0c1b680 passed in 194.01 seconds: fresh signed invites and two joint-membership commits, verified checkpoints, real Minecraft status, signed all-peer sleep, lone survivor wake refusal, majority founderless recovery and saved marker restoration, final safe sleep with founder absent. Optional Java reconnect probe was omitted as documented; no licensed Minecraft player login or independent-machine claim. No test-owned peer/JVM left running.
- Current-source Python native QA 33/33, frontend scripts 3/3, three-machine harness 112/112, release validation 42/42, artifact tests 15/15, workflow policy five files and version/protocol passed; all 174 non-browser desktop JS tests passed, both separate browser variants passed.
- Fresh RustSec advisory DB at `8cfccd2c20916f01964332b40623bc7cb8e1f211` (2026-11-30 14:01 +01): both lockfile audits failed on `RUSTSEC-2026-0620` (2026-11-29), AVX-512-specific arithmetic error, versions 4.1.3 and 5.0.0 workspace; 4.1.3 Desktop. The actual local stable build outputs show SIMD only (no nightly or AVX-512). Do not report raw audit pass or silently ignore the advisory. The stable toolchain/generic target prevents the documented vulnerable backend in tested builds; release remains blocked on exact artifact assessment/remediation. 4.1.3 is pulled by ed25519-dalek 2.2 and snow 0.10; 5.0.0 by libp2p-identity Ed25519 3 and X25519 3. Advisory logs in `/tmp/swarmcraft-sabathon-audit-20261201.OEAnZY/`. RustSec workaround documented at https://rustsec.org/advisories/RUSTSEC-2026-0620.
- Next in-flight: Cargo dry run verified compatible patch `cargo update -p curve25519-dalek@5.0.0 --precise 5.1.0 --dry-run` resolves only 5.0 -> 5.1. Apply the precise update, review lockfile diff, validate CLI/network and real gate before committing. 4.1.3 remains open; avoid broad unreviewed crypto upgrades or audit suppressions. Coordinator still held, all specialists complete.

## Continuation checkpoint — 2026-12-01 05:11 +04

- `c9fcb297e54610912c421b3d4e8c19b66e73dc83` committed the targeted 5.0.0 -> 5.1.0 upgrade. Root workspace lib/bin run 587 passed, 0 failed, 9 ignored; network integration 34 passed, 3 explicit soak tests ignored (169 including repeated network library). Logs `/tmp/swarmcraft-sabathon-20261201-dalek-tests.log` and `/tmp/swarmcraft-sabathon-20261201-dalek-live.log`.
- Important negative: second real-server fresh-invite/wake regression against c9fcb29 FAILED after 283.33s at the initial live signed route, before sleep. Initial fresh signed admissions passed; actual temporary transport disconnect during install triggered a prospective host's durable recovery promise. Reconnected peers still refused fresh quorum; founder log reported canonical quorum voter refused. One disposable peer's recovery-promise.postcard was observed read-only. No promise was cleared, no route/consensus/timeout policy changed, no evidence of duplicate authority. Earlier e0c1b680 pass remains its own scoped evidence. Root cause and recovery-liveness remedy not yet established; do not mark latest live game gate passed.
- In-flight working-tree migration to eliminate 4.1.3 rather than suppress advisory: workspace Ed25519 3.0.0, Snow 0.10.1 (released upstream with curve 5.1), getrandom 0.4 sys_rng adapter for 46 key-generation call sites; other nonce/key entropy APIs unchanged, no intended signed bytes or wire changes. Added persisted 32-byte seed/64-byte RFC8032 test vector and negative altered-message/signature cases. Both independently resolved lockfiles contain only curve25519-dalek 5.1.0. The Snow patch updates its RustCrypto transitive graph; review exact dependency diff and compatibility. Both raw audit commands against pinned Nov 30 database exit 0, zero vulnerabilities, workspace one allowed warning, Desktop eight (maintenance/GLib soundness). Logs `/tmp/swarmcraft-sabathon-audit-20261201.OEAnZY/{workspace,desktop}-migrated.log`. No ignore config. This does not certify the migration before tests.
- Current build session 77921: single Cargo lock, private umask, 2 jobs, serialized workspace lib/bin, core/consensus integration, network tests, exclusive-turn reference CLI and Desktop Rust suite; log `/tmp/swarmcraft-sabathon-20261201-crypto-migration-tests.log`. Do not start competing builds. New read-only specialist jobs: worker-2 recovery liveness, worker-3 crypto review, run 6a48ddae-d92d-400e-b3f4-4c409dbe7231. No worker writes or builds. Coordinator holder PID 1153966. Current code commit c9fcb29, 7 local commits ahead remote; uncommitted migration and docs preserved. Review results before committing; no hosted CI or pushes yet.

## Cryptography remediation checkpoint — 2026-12-01

- `cb9818b` hardens release workflow-policy validation against commented/echoed SHA and signing checks; local release tests 45/45, five workflow policies accepted, no workflow changes or hosted dispatches.
- `097720b` removes the remaining vulnerable curve dependency from both lock graphs: curve25519 5.1.0, Ed25519 3.0.0, Snow 0.10.1, upstream OS entropy adapter. AES 0.9.2 preserves declared minimum compiler metadata; actual compiler was newer stable, not Rust 1.88. Desktop lock resolution also changes some Windows dependency edges, requiring native verification. No audit suppression. Both raw audits against pinned November 30 database passed, one/eight existing warnings retained. Logs `workspace-final.log` and `desktop-final.log` in the audit directory above.
- Migration suite: 950 passing test executions (including repeated library suites), zero failures, 12 ignored. Final affected CLI/network batch after AES pin and legacy Snow transcript test: 459 passing executions, zero failures, 11 ignored. Both persisted identity RFC 8032 and historical Noise compatibility vectors passed. Logs `/tmp/swarmcraft-sabathon-20261201-crypto-migration-tests.log` and `/tmp/swarmcraft-sabathon-20261201-crypto-final-tests.log`. Desktop Rust 75/75 in migration suite. No Windows/macOS or exact installed-platform claim.
- Recovery review: one authenticated explicit refusal previously aborted the entire fresh-quorum collection even when an independent signed majority was possible; order of replies mattered. A narrow collector change is under local validation; it counts no refusal as a vote and never clears a recovery promise or lowers a threshold. This does not resolve the separate durable incomplete recovery-promise liveness scenario. Earlier real-server gate failure remains retained.
- `911f6dd` preserves the original signed-majority threshold on explicit authenticated refusals, and counts only valid signed votes. CLI binary 57/57 passed, including the new refusal-order, insufficient-majority, duplicate and tampered-signature regression. Full canonical proof and transport validation remain unchanged. Log `/tmp/swarmcraft-sabathon-20261201-quorum-abstention.log`. Final release policy/version and release tests 45/45 passed. The last real gate is running with source 911f6dd, same disposable-root command as above, no optional Java client probe. Log `/tmp/swarmcraft-sabathon-20261201-quorum-live.log`. First invitation phase passed. Do not treat this as a completed live result until exit and remaining phase markers are recorded.

## Final verified local milestone — 2026-12-01 05:25 +04

- Exact tested source `911f6dd3caf7a510cd353cdae1d21a1bed029ac5`: fresh private invitation, real all-peer sleep, single-survivor wake refusal, founderless real runtime and checkpoint, founderless wake and final sleep all passed in 201.31s (1/1, zero failures; 3 unrelated process tests filtered). Log `/tmp/swarmcraft-sabathon-20261201-quorum-live.log`. No optional Java probe, licensed player login, installed native app, or independent physical hosts. Test-owned processes exited. The earlier c9fcb29 failure remains a distinct retained negative observation; one passing repetition does not prove incomplete durable recovery promises can always reconcile. Do not remove fences or change quorum thresholds to address that residual.
- Root and Desktop locks contain only curve25519-dalek 5.1.0. All newly selected cached crate manifests examined declare no MSRV above 1.88 (Desktop fiat-crypto 0.3.0 was not cached); compiler was Rust 1.97.1. No actual 1.88 build. Final local audits and release tests passed as above; no exact-artifact production claim.
- Tracker remains 55/68 scoped LOCALLY VERIFIED, 10 IN PROGRESS, 2 EXTERNALLY BLOCKED, 1 NOT STARTED. No new fully accepted backlog item; P0 remains NOT CERTIFIED. Installed cross-platform invite/play/reconnect, live client marker and independent three-host/WAN gates, signed/notarized packaging and exact-SHA hosted verification remain open. Do not dispatch hosted CI, merge main, or publish releases without authorization. All earlier specialist reports received; no outstanding specialist or Cargo build. Existing untracked test-artifacts retained. This checkpoint closes the current coordinator execution, not the full roadmap.
- Next continuation: reacquire exclusive coordinator flock, check remote integration and clean tracked source, use this handoff plus tracker. Investigate a safe protocol-level reconciliation of incomplete higher recovery promises without discarding durable promises; obtain missing independent test hardware and exact installed artifacts. Do not use daily profiles or historical binaries as current evidence.
