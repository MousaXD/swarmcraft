# SwarmCraft P0 — field qualification and production-readiness closure

**Scope:** phase 2 field preparation. Real-device verdict **BLOCKED**.
This is not a replacement for the successful hosted P0 result or a release
acceptance. Keep the exact application qualification baseline and field
tooling revisions distinct.

## Exact candidate baseline

- Application integration SHA `f09e01dc4cbf869d2a2276094140264b07a5358f`.
- [Draft PR #143](https://github.com/MousaXD/swarmcraft/pull/143),
  [hosted run 46664548288](https://github.com/MousaXD/swarmcraft/actions/runs/46664548288),
  [independently verified report](https://github.com/MousaXD/swarmcraft/pull/143#issuecomment-7314232662).
- All 15 hosted jobs, 984 enabled Rust regressions, all 11 strict
  recovery cases, all nine real managed-JVM scenario labels passed.
  Twenty unrelated ignored tests were not credited. The five signed
  fault runs observed old JVM exit before successor birth. This
  qualification concerns disposable Linux processes, not physical
  devices or authenticated players.
- Do not advance or re-trigger the qualified integration branch merely
  to add field tooling. The supplemental harness is developed on
  `qualification/p0-field-20261201`, with no production Rust, Java,
  UI, protocol, runtime/consent, CI policy or dependency changes.

## What phase 2 adds

The existing core field harness is already substantial: three independently
installed Debian machines, package-payload executable hashes, distinct
machine/egress fingerprints, fresh signed authority/gateway proofs, actual
client/server inventory, application crash, safe recovery/return, revoked
consent and 0-MiB denial, with independently reviewed real media.

It does not establish literal physical power interruption or system sleep.
The new [physical-fault field runbook](../scripts/e2e/three_machine/PHYSICAL_FAULT_FIELD_RUNBOOK.md)
adds an additive four-case read-only evidence gate, requiring the original
core field run to pass the existing strict verifier first:

- real system suspend/resume; real hibernation/resume;
- literal physical power loss/new boot; awake device/network interruption.

The verifier binds the exact installed candidate, previous verified
observations and reviewed media, stable machines and player identities,
one canonical world, monotonically advancing authority/fence, restored
accepted state, new durable checkpoint, same local gateways, consent and
JVM identities. The Linux capture compares CLOCK_MONOTONIC and CLOCK_BOOTTIME
and a salted boot ID; distinguishes PID reuse, zombie/exit and same-boot
live old JVM; checks the old exact PID/start identity even if the old JVM
is not in the runtime directory. It refuses unknown or live old process
state, mismatched signed recovery, insufficient independent evidence and
reused media. Failed/incomplete captures are retained, not overwritten.
The independent human reviewer still establishes physical action, true
hardware/network independence, authenticated players, actual old-host
denial and absence of accepted conflicting operations in the observed
exercise. No script powers off, suspends, reboots, sends a signal or
changes network controls.

The phase-2 machine observations are sampled, not a proof of exact
termination time or uninterrupted exclusion during physical unreachability.
A suspended old JVM may still exist when a successor starts; logical
fencing and physical lifetime overlap are separate. The same-account
hosted evidence cannot substitute for this field exercise.

## Local validation

The local verifier regression suite now has **162** passing cases (44 new),
including actual read-only local clock/process-start inspection and
synthetic contract cases for all four fault types, missing/tampered review,
stale generation and route, wrong machine/consent, same-PID different-start
and incomplete capture. Synthetic contract cases never establish field
evidence, even when a test intentionally exercises an internally valid
fixture. No actual Minecraft client, physical power action, remote SSH
probe or provider request was performed in this phase.

Additional scoped checks on the field-tooling tree: 39 native acceptance
contracts, 61 release-policy tests, 19 hosted-evidence tests, 15 artifact
tests (296 Python tests total), Python compilation, workspace formatting,
offline locked workspace and Desktop metadata, workflow policy (six
workflow files), release version metadata and diff check all passed.
No heavy Rust/native build, real field or release job was run; existing
hosted results remain scoped to the application baseline.

## All 68 tracker entries reviewed

The [full tracker](SABATHON_FULL_EXECUTION_TRACKER.md) retains its conservative
ledger. Locally verified means scoped implementation/contract evidence,
not complete end-user or release acceptance.

| Ledger state | IDs | Count |
| --- | --- | ---: |
| Locally verified | 2, 6, 9–12, 14, 16, 18–36, 38–43, 45–62, 64–67 | 55 |
| In progress | 1, 3–5, 7–8, 15, 17, 63, 68 | 10 |
| Externally blocked | 13, 37 | 2 |
| Not started | 44 | 1 |

No item is promoted solely by extending evidence infrastructure. The
remaining actionable priorities are:

| Work | Next gate | Constraint |
| --- | --- | --- |
| #1, #3, #5, #13; #6/#12/#42 field portions | Installed GUI create/invite/join/play, verified marker, reconnect, readiness negatives, physical sleep/failure supplement | Exact application .deb, three real Linux devices and independent networks/clients/reviewer |
| #4 | Actual installed planned-transfer restart/resume, exact pending transfer identity, replica return | Existing process/hosted evidence proves bounded cases; general abandoned-promise and conflict handling remains fail-closed; no manual deletion/reset |
| #7 | Real authenticated optional reconnect client opt-in/out, cancellation, failure and native launchers | Licensed clients, installed artifacts; no automatic production client activation |
| #15, #17; #9/#18/#32/#35/#36 | Representative LAN/WAN/NAT/CGNAT/IPv6/mobile/blocked-UDP/loss, relay fairness and long real gameplay | Independent lab, workloads and approved service/network access |
| #37; #19/#21/#22/#26/#38–43/#50–55 native portions | Exact native Windows x64 and Intel/Apple Silicon macOS installed and signing acceptance | Native devices, matching WebView2/AX adapters, production signing credentials only for separately approved release |
| #8 | Independent threat-model review and two-device exclusive-turn field proof | Keep separate explicit policy; no automatic takeover without an independent anchor |
| #44 | Additional loader/Bedrock/cross-play research | Explicitly deferred until #42 real Fabric baseline field gate |
| #63, #68; #56–62/#64–67 research | Independent distributed-runtime engineering and sustained actual gameplay proof | Production regional/ownerless NO-GO retained; trusted local reference is not a compatible Minecraft implementation |

Other locally verified items retain their item-specific outstanding
permissions, provider, privacy, backup, accessibility, update, recovery,
retention, native and field evidence in the original ledger. No default
quorum, canonical history, runtime ownership or resource guard has been
modified to eliminate a remaining test. Do not activate research features
to compensate for missing P0 field evidence.

## Operator prerequisites and exact next action

No genuine independent field devices, SSH config/host keys, player accounts
or independent reviewer have been supplied for this execution. No exact
baseline .deb was identified in the inspected local package/evidence paths,
and the hosted workflow deliberately does not build a desktop installer.
The existing unrelated local runtime-ownership ambiguity remains intact;
never delete its pending record or use a different data root to evade the
account-wide admission guard.

The development machine had approximately 5 GiB free disk (99% used) and
3.5 GiB available RAM at audit time, below the previously observed normal
positive process admission requirement of 4,543 MiB. An additional full
release/native build was not attempted on this pressured shared workstation.
Use an adequately resourced approved local builder or first arrange
operator-approved capacity. Do not remove another agent's caches or
untracked artifacts. Do not dispatch package/release workflows under the
narrow hosted-runtime exception.

On that builder, use a clean checkout of the **application** baseline and
the existing local build instructions, not a historical package of the
same app version. Retain exact candidate source/tree, toolchain versions,
build logs, four sidecars and .deb digest/metadata. From the separately
identified field harness revision run the core field README and then the
physical supplement. The same independently installed candidate package
must be used on Alice, Bob and Carol.

Once the operator has the candidate package and three authorized independent
physical devices with legitimate Minecraft accounts, the next genuine
field action is the core three-machine preflight. It is intentionally not
executed against guessed SSH aliases or a personal workstation. If a
prerequisite is absent, record BLOCKED rather than synthesize evidence.
Native and production release approvals remain separate.

## Handoff

Use the private phase-2 local evidence directory alongside the prior hosted
archive. Record the exact local field-tooling commit and validation log
hash there; never publish the private config, keys, addresses or raw player
media. The qualified integration PR remains draft and unmerged.
