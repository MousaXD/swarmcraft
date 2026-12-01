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

Independent standard hosted runners exercise actual Minecraft acceptance
entry points with the exact candidate bridge:

- Single-peer normal daemon-owned launch, explicit consent, signed wake,
  controller-only crash with a frozen orphan, and safe relaunch
  (`scripts/agent6-real-runtime-acceptance.sh`). The Linux observer verifies
  PID, machine identity hash, boot ID, namespace and start ticks against the
  durable ownership record, holds a pidfd before the fault, and captures
  exit and the original Fabric log inode before teardown. A separate hung
  save barrier retains the exact suspended JVM, denies readiness, preserves
  the pending checkpoint marker and signed head, then observes exit after
  resume without inventing a successful checkpoint.
- Five independent three-peer real signed gateway recovery variants
  (`manual_transfer_process_gate::hosted_live::real_minecraft_gateway_handoff_and_recovery`):
  daemon-only crash, loss of both other voters, daemon suspension, repeated
  exact stale permit replay with both voters suspended, and simultaneous
  controller/JVM suspension followed by JVM resume. These start from an
  actual signed handoff with a fresh Minecraft status exchange and Java
  reconnect probe. They require independent old JVM exit before successor
  birth, actual signed successor route and certificate, old-host
  reconnection with exact epoch and denied old stop operation, and all
  three exact final signed sleep records. The original historical
  group-kill variant remains distinct.

Official runtime acquisition uses the existing production installer and
the authorized disposable test EULA acceptance path. Before any server
launch, require the exact Minecraft 26.1.2, Fabric loader 0.19.3,
installer 1.1.2 and Fabric API 0.155.2+26.1.2 artifact hashes and source
URLs, and the exact built candidate bridge. Pins are recorded from
retained verified official downloads; mismatches block launch. The
production resolver now selects the shipped API and installer versions for
the supported runtime line instead of floating to a new compatible-looking
API. An absent exact API or changed artifact bytes fails closed. Existing
managed locks retain their original verified bytes; no automatic repair. No
Minecraft or proprietary binaries are committed or uploaded. Java 25
and Gradle 9.5.1 are used; record actual Java version. No admission
threshold, runtime process guard, or signed authority policy is changed.

The nine hosted scenarios require all exact per-fault receipts, including
independently verified original process exit, mode-specific negative
observations, signed successor proof and old-host denial. The aggregate
checks every run/attempt/source-bound artifact file hash, exact recovery
case and scenario coverage. A missing, failed, skipped or cancelled suite
blocks hosted qualification.

These are disposable same-account Linux process tests, not independent
physical hosts or physical suspend/resume. The account-wide JVM reservation
intentionally remains in force, so the tests do not establish distributed
physical exclusion in the absence of that reservation. Repeated stale
permit injection is confined to a temporary test world. Daemon/controller
loss can fence independently of permit expiry; loss-of-voter and replay
variants additionally require the real Fabric permit-loss marker.
Actual physical-machine sleep, independent networks/devices, authenticated
gameplay, native Windows/macOS and release certification remain distinct
field gates. No hosted PASS authorizes merge or release.

## First hosted run (0166e1c)

Run [46643249415](https://github.com/MousaXD/swarmcraft/actions/runs/46643249415)
completed with seven successful execution jobs (storage, network,
player/control, CLI integration, metadata/security, Fabric, strict
recovery); all eleven strict recovery cases passed. CLI unit/binary tests
passed, but strict Clippy failed on constant-size chunk iterators under
the runner's floating Rust 1.100. Both real-runtime jobs rejected the
new upstream Fabric API 0.155.3 before JVM launch. The aggregate correctly
failed. These are exact prior-source receipts, not current-source results.
The next candidate fixes artifact selection, pins the effective Rust
toolchain, modernizes chunk iteration without altering address semantics,
and extends actual-runtime coverage to all nine requested hosted scenarios.


## Second hosted run (3c24ab9)

Run [46646430408](https://github.com/MousaXD/swarmcraft/actions/runs/46646430408)
completed with storage, CLI, player/control, remaining CLI integration,
metadata/security and Fabric passing. CLI strict Clippy now passed with
the exact Rust toolchain. Real signed-runtime jobs passed pinned artifact
installation and reached actual Minecraft launches, but all five tests
failed; their evidence uploads also failed because colon-prefixed peer
IDs were used as filenames. The single-runtime job failed before launch
on Maven Central HTTP 429. Network simultaneous dials and the strict
recovery promise-fence case timed out in authentication; only the first
two strict recovery scenarios completed. Aggregate failed.

The next candidate fixes opposing duplicate-dial selection deterministically,
retains the original challenge deadline and admission budget, and permits
at most three challenge attempts on the same canonical connection. It
uses portable peer-ID hex filenames, preserves failure assertion locations
in hosted logs, and builds Fabric once per exact run. Runtime jobs consume
only that run's checked Fabric artifact bundle: three project-built jars
and the exact resolved open-source Gson test dependency, not Minecraft or
other proprietary artifacts. The aggregator binds all per-host runtime
input receipts to the exact bridge hash and official artifact pins.

Local network regression: 138 unit tests and all three transport acceptance
tests passed, including ten additional independent simultaneous-dial
executions. Network all-target/all-feature Clippy passed. Actual runtime
and complete strict recovery remain unqualified until the new exact
candidate passes every required case. Field and native gates remain open.


## Third hosted run (fc296c8)

Run [46649016687](https://github.com/MousaXD/swarmcraft/actions/runs/46649016687)
completed with storage, CLI, network, metadata/security, Fabric and
remaining CLI integration passing. Player/control failed two reconnect
cases; strict recovery passed three/five, then promise-fence timed out.
The aggregate correctly failed. Artifact downloads and portable names
worked. Independent verification of the daemon-crash receipt qualified
three scenario labels (daemon crash, successor failover and old-host
reconnect) on that source only: old JVM pidfd exit 418.692 ms after fault,
successor route verified 36.811 s after fault, no observed JVM lifetime
overlap, signed successor certificate and replica convergence. The other
four signed variants failed to observe actual exit within 90 seconds.
The single-runtime run observed orphan exit and safe relaunch, and the
hung shutdown blocked with unchanged checkpoint, but the resumed JVM
failed to exit within the 120-second observer bound. No cleanup counted.

The next candidate corrects two mechanisms: coalescing identity-bearing
dial hints and retiring connection-bound pending requests on session
replacement, and terminal Fabric loss of authority. The prior
server-thread System.exit path could deadlock on Minecraft shutdown
hooks; the new irreversible fence denies challenges and canonical save
acknowledgements, attempts a local save and halts nonzero within a
ten-second independent grace period. This does not authorize force-killing
an unfenced JVM on ordinary shutdown timeout. Local Java 25 build and
three child JVM termination regressions passed, as did the focused
retired-connection and actual promise-fence tests. Independent observation
now retains the old log even on timeout, and the hung-runtime gate checks
an unrelated disposable process remains alive with the same identity.
Actual current-source runtime and full exact-head aggregate remain to be
measured. The repeated stale-permit runtime injection covers captured
heartbeat replay; wrong-generation, regressing-counter and terminal
replay policy also have Java-level tests, not yet separate real-server
fault receipts. Do not conflate those scopes.


## Fourth hosted run (e405149d)

[Run 46653169491](https://github.com/MousaXD/swarmcraft/actions/runs/46653169491)
completed successfully: all 14 mandatory execution jobs and the evidence
aggregator passed on `e405149d7cf00a949a819dad639a76160ab8ef24`.
Independent artifact verification confirmed all nine scenario labels and
all eleven strict recovery cases (no omitted or capacity-skipped cases).
Top-level libtest counts (nested subprocess summaries excluded): storage
178 passed / 2 ignored; CLI library and binaries 291 / 8; player/control
16 / 0; other CLI integration 137 / 6; network/protocol/consensus/core/
IPC/catalog 359 / 4. These are 981 enabled top-level tests, zero failed;
the strict matrix re-executes some of those tests, so do not add its
eleven cases to the distinct count. Metadata checks passed (61 policy/
release, 118 field-evidence, 8 recovery verifier, 17 hosted harness
tests), as did dependency audit, both strict Rust lints, formatting,
Fabric policy and three terminal-fence subprocess tests. Historical
ignored live-provider/manual/benchmark/native cases remain outside scope.

Observed fault-to-old-pidfd-exit and fault-to-sampled-successor-route
intervals (seconds), respectively:

| Actual signed runtime fault | Exit | Successor route |
| --- | ---: | ---: |
| Daemon crash | 0.373 | 54.196 |
| Quorum loss | 9.474 | 69.280 |
| Daemon suspension | 5.788 | 38.346 |
| Repeated stale permit | 9.457 | 58.344 |
| Suspend/resume | 12.480 | 39.027 |

Each successor birth was independently proven after old JVM exit; no
JVM lifetime overlap observed. The single-peer orphan and hung shutdown
observers measured 5.565 and 31.413 seconds from observer arm,
respectively, including intentional suspension/barrier waiting. The hung
case confirmed the exact pending marker and unchanged signed checkpoint,
and a separate unrelated process remained unaffected. Local terminal
fencing and reconnect fixes therefore have positive current-source
hosted runtime evidence. This run's repeated-old-permit evidence still
does not exercise every requested wrong-generation and regression
variant against the actual server, or explicitly record every stale
checkpoint rejection.

The follow-up candidate strengthens the same genuine runtime gate:
capture the last observed positive Minecraft status exchange and route,
retain actual Fabric's last advancing live heartbeat and terminal
diagnostic, sample the first terminal log line on the original held
inode, and enforce the existing 5-second majority lease, 6-second
steady permit and 10-second terminal-save grace with a 2-second
observer/scheduler tolerance. Capture explicit resume request and bound
post-resume exit. The isolated replay now exposes the exact captured
permit and intentionally lower epoch, fencing token and heartbeat
values, requiring actual Fabric rejection markers, and replays the
captured bytes after the suspend/resume expiry interval. No synthetic
valid heartbeat, generation or quorum is constructed. After the signed
successor is active, genuinely old-authority-signed direct extensions
are refused by the production canonical commit fence in all three
actual replica stores, with unchanged canonical heads. The returned
host cannot restore a verified old route. These are additional mandatory
receipts, not a weakening of the already passing tests. Final exact-head
run links and verified counts are recorded centrally on
[draft PR #143](https://github.com/MousaXD/swarmcraft/pull/143).

## Fifth hosted run (dacd989)

[Run 46657385753](https://github.com/MousaXD/swarmcraft/actions/runs/46657385753)
on `dacd989ddc989d8514584ab05291b886f9f2b4e1` completed with
11/14 execution jobs successful and the aggregate correctly failed.
All eleven strict recovery cases passed; independent verification covered
seven runtime labels, including actual daemon crash, suspension and
suspend/resume, successor failover, old-host reconnect, orphan and hung
shutdown. Orphan and hung post-resume exits were 371.228 and 399.806 ms.
The actual stale-replay server test completed but the receipt verifier
correctly rejected the missing specifically lower heartbeat observation:
the guard had recorded a once-current captured heartbeat that became
regressing before the deliberate lower value was injected. Quorum-loss
runtime reached successor recovery but the returned replica briefly had
the new epoch before the matching signed membership. Two player-control
tests observed session replacement during denial probes, not evidence of
unauthorized access or a qualified denial.

The corrective candidate retains bounded distinct rejected samples per
kind, requires full signed recovery membership before judging returned
replica convergence, binds application response delivery to the actual
current authenticated connection (including explicit world-access
refusals), and repeats only interrupted, uncredited denial observations
within their existing test deadline after mutual authentication. No
timeouts, admission limits, authority checks, receipt requirements or
production fencing thresholds are relaxed. Current-head qualification
still requires an entire successful hosted workflow and independent
receipt verification; see draft PR #143 for the exact run.

Local corrective validation: strict targeted Clippy, the new connection
binding regression, and the offline Java 25 Fabric build (81 permit,
113 challenge, 88 reconnect assertions and three actual JVM terminal
fence checks) passed. A broad local six-case invite run had three passes
and three failures: two unsafe temporary hosting ancestor permissions
under the initial shell umask, and one LAN handshake timeout. The
focused lost-device case passed under private umask 077, matching the
hosted runner. The failed broad log is retained; this is not a claim of
a clean local integration suite.

## Sixth hosted run (0e456fe)

[Run 46661284281](https://github.com/MousaXD/swarmcraft/actions/runs/46661284281)
on `0e456fe7d198314bc286208c04fe61db2f6f98c4` passed 13/14
execution jobs, independently verified all nine real JVM scenario labels
and all eleven strict recovery cases, with no omitted cases. The aggregate
correctly failed: the operational support integration test could not read
its support store during live publication. All three fifth-run failed
jobs now passed. Actual Fabric wrong-epoch, wrong-fence and regressing
heartbeat rejection markers were retained, including 49 replay samples.
Each signed runtime receipt proves old JVM exit before successor birth.
Observed fault-to-old-exit / successor-route seconds: daemon crash
0.370 / 39.077; quorum loss 9.422 / 47.889; daemon suspension
6.264 / 48.366; stale replay 7.348 / 45.342; suspend/resume
12.743 / 54.035. Single-runtime orphan and hung post-resume exit
intervals were 425.596 and 403.095 ms.

Isolated Linux reproduction observed 24,779 zero-link pathname metadata
samples during ordinary atomic file replacement (751,200 one-link samples).
The corrective support-store reader opens with O_NOFOLLOW and O_NONBLOCK,
validates and reads the same held regular file descriptor, and accepts a
safely unlinked snapshot while still refusing hard-linked, writable,
wrong-owner, malformed or oversized files. The reader does not change
collection consent or the revision barrier. Local 8/8 support unit tests,
the exact failing real-daemon integration regression (including redaction,
lease denial, signed checkpoint, restore and consent checks), and strict
targeted Clippy passed. No platform outside Linux is claimed newly tested.
The next exact-head hosted run must repeat all mandatory gates.
