#!/usr/bin/env python3
"""Hosted P0 evidence runner. No local-pass attestation or release authority."""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
RUST = ["cargo", "test", "--locked", "--all-features"]
CLIPPY = ["cargo", "clippy", "--locked", "--all-targets", "--all-features"]
SUITES = {
    "storage": [
        ("storage-tests", RUST + ["-p", "swarm-storage", "--", "--test-threads=1"]),
        ("storage-clippy", CLIPPY + ["-p", "swarm-storage", "--", "-D", "warnings"]),
    ],
    "cli": [
        ("cli-tests", RUST + ["-p", "swarm-cli", "--lib", "--bins", "--", "--test-threads=1"]),
        ("cli-clippy", CLIPPY + ["-p", "swarm-cli", "--", "-D", "warnings"]),
    ],
    "player-control": [
        ("player-control", RUST + ["-p", "swarm-cli", "--test", "automatic_invite_join",
          "--test", "live_join_replication", "--test", "recovery_review", "--test", "checkpoint_backup",
          "--test", "hosting_consent_cli", "--test", "sleep_state_fail_closed", "--", "--test-threads=1"]),
    ],
    "cli-integration": [
        ("other-cli-integration", RUST + ["-p", "swarm-cli"] +
         [arg for target in (
             "agent5_supply_chain_acceptance", "agent6_real_import", "client_profile_cli",
             "consensus_partition_safety", "discovery_freshness", "discovery_network_freshness",
             "exclusive_turn_reference_cli", "host_process", "import_preview_cli",
             "live_fabric_readiness_contract", "manual_transfer_process_gate", "migration_core",
             "modrinth_provider", "modrinth_provider_matrix", "ownerless_authority_cli",
             "ownerless_creation_cli", "paced_replication_game_latency", "parallel_replication",
             "profile_compatibility_cli", "provider_acquisition_cli", "recovery_successor_dies",
             "runtime_matrix_cli", "runtime_setup_hardening", "three_daemon_recovery",
         ) for arg in ("--test", target)] + ["--", "--test-threads=1"]),
    ],
    "network": [
        ("network-tests", RUST + ["-p", "swarm-network", "-p", "swarm-consensus",
          "-p", "swarm-protocol", "-p", "swarm-core", "-p", "swarm-ipc", "-p", "swarm-catalog",
          "--", "--test-threads=1"]),
        ("network-clippy", CLIPPY + ["-p", "swarm-network", "-p", "swarm-consensus",
          "-p", "swarm-protocol", "-p", "swarm-core", "-p", "swarm-ipc", "-p", "swarm-catalog",
          "--", "-D", "warnings"]),
    ],
    "metadata-security": [
        ("policy", ["python3", "scripts/check_workflow_policy.py"]),
        ("version", ["python3", "scripts/check_release_version.py"]),
        ("format", ["cargo", "fmt", "--all", "--", "--check"]),
        ("policy-tests", ["python3", "-m", "unittest", "discover", "-s", "scripts/ci-release", "-p", "test_*.py"]),
        ("field-evidence-tests", ["python3", "-m", "unittest", "discover", "-s", "scripts/e2e/three_machine", "-p", "test_*.py"]),
        ("recovery-harness-tests", ["python3", "-m", "unittest", "discover", "-s", "scripts/e2e", "-p", "test_recovery_process_gate.py"]),
        ("p0-harness-tests", ["python3", "-m", "unittest", "discover", "-s", "scripts/ci-p0", "-p", "test_*.py"]),
        ("audit-install", ["cargo", "install", "cargo-audit", "--version", "0.22.2", "--locked"]),
        ("audit-workspace", ["cargo", "audit", "--file", "Cargo.lock"]),
        ("audit-desktop", ["cargo", "audit", "--file", "apps/desktop/src-tauri/Cargo.lock"]),
    ],
    "recovery": [
        ("fetch-locked", ["cargo", "fetch", "--locked", "--target", "x86_64-unknown-linux-gnu"]),
        ("strict-matrix", ["python3", "scripts/e2e/recovery_process_gate.py", "--output", "EVIDENCE/recovery"]),
    ],
    "fabric": [
        ("fabric-build", ["gradle", "-p", "minecraft/fabric", "--no-daemon", "build", "clientReconnectCheck",
                          "clientReconnectProbeClasspath"]),
    ],
    "signed-runtime": [
        ("signed-runtime", RUST + ["-p", "swarm-cli", "--test", "manual_transfer_process_gate",
          "--", "--ignored", "--exact", "hosted_live::real_minecraft_gateway_handoff_and_recovery",
          "--nocapture", "--test-threads=1"]),
    ],
    "runtime": [
        ("runtime-build", ["cargo", "build", "--locked", "-p", "swarm-cli", "--bins"]),
        ("real-runtime", ["bash", "scripts/agent6-real-runtime-acceptance.sh"]),
    ],
}
SIGNED_FAULTS = ("daemon-crash", "quorum-loss", "daemon-suspension", "stale-permit-replay", "suspend-resume")
SIGNED_COMMANDS = SUITES.pop("signed-runtime")
for fault in SIGNED_FAULTS:
    SUITES["signed-runtime-" + fault] = SIGNED_COMMANDS

def signed_suite(suite):
    return suite.startswith("signed-runtime-") and suite.removeprefix("signed-runtime-") in SIGNED_FAULTS

# These cannot be inferred from a passing Rust test, fake JVM, or an orphan-only gate.
RUNTIME_SCENARIOS = (
    "quorum-loss", "daemon-crash", "daemon-suspension", "stale-permit-replay",
    "hung-shutdown", "orphaned-process", "successor-failover", "old-host-reconnect", "suspend-resume",
)
SKIP_MARKERS = (
    "Skipping positive quorum-recovery process scenario because safe hosting capacity is unavailable",
    "low-memory runner correctly denies capacity:",
)
SHA = re.compile(r"[0-9a-f]{40}")

def digest(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()

def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()

def utc() -> str:
    return datetime.datetime.now(datetime.timezone.utc).isoformat()

def source_check(sha: str) -> None:
    if not SHA.fullmatch(sha) or git("rev-parse", "HEAD") != sha:
        raise RuntimeError("exact source SHA mismatch")
    if git("status", "--porcelain", "--untracked-files=no"):
        raise RuntimeError("tracked source modified during qualification")

def file_manifest(folder: Path) -> dict:
    return {str(p.relative_to(folder)): digest(p) for p in sorted(folder.rglob("*"))
            if p.is_file() and p != folder / "report.json"}

def write_json(path: Path, value: dict) -> None:
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(value, indent=2) + "\n")
    tmp.replace(path)

def redact_log(text: str, env: dict) -> str:
    for key in ("GITHUB_TOKEN", "GH_TOKEN", "ACTIONS_RUNTIME_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"):
        if len(env.get(key, "")) >= 8:
            text = text.replace(env[key], "[REDACTED]")
    return re.sub(r"scinvite:[0-9a-fA-F]+", "scinvite:[REDACTED]", text)

BUNDLE_FILES = ("server-bridge.jar", "live-probe.jar", "reconnect.jar", "gson.jar")

def create_fabric_bundle(output: Path) -> None:
    build = ROOT / "minecraft/fabric/build"
    jars = [p for p in (build / "libs").glob("swarmcraft-fabric-*.jar")
            if not p.name.endswith("-sources.jar")]
    if len(jars) != 1:
        raise ValueError("expected one exact candidate Fabric bridge")
    classpath = [Path(p) for p in
                 (build / "client-reconnect-test/classpath.txt").read_text().strip().split(os.pathsep)]
    prefixes = ("swarmcraft-reconnect-live-probe-test-only-", "swarmcraft-fabric-reconnect-", "gson-")
    selected = []
    for prefix in prefixes:
        matches = [p for p in classpath if p.name.startswith(prefix) and p.suffix == ".jar"]
        if len(matches) != 1:
            raise ValueError("unexpected reconnect probe dependency: " + prefix)
        selected.append(matches[0])
    if len(classpath) != len(selected):
        raise ValueError("unexpected extra reconnect probe dependencies")
    bundle = output / "fabric-bundle"
    bundle.mkdir()
    for source, name in zip([jars[0], *selected], BUNDLE_FILES):
        if not source.is_file() or not source.stat().st_size:
            raise ValueError("missing built Fabric bundle input: " + name)
        shutil.copyfile(source, bundle / name)

def fabric_bundle_receipt(root: Path, sha: str, run_id: str, attempt: str) -> dict:
    # Re-use only a passing, complete Fabric build from the same exact run.
    # No external cache, proprietary Minecraft distribution or local attestation.
    verify_suite(root, "fabric", sha, run_id, attempt)
    folder = root / "p0-fabric"
    bundle = folder / "fabric-bundle"
    if {p.name for p in bundle.iterdir()} != set(BUNDLE_FILES):
        raise ValueError("unexpected Fabric bundle inventory")
    return {"revision": sha, "run_id": run_id, "run_attempt": attempt,
            "report_sha256": digest(folder / "report.json"),
            "jars": {name: digest(bundle / name) for name in BUNDLE_FILES}}

def run(suite: str, sha: str, output: Path, fabric_evidence: Path | None = None) -> int:
    os.umask(0o077)
    source_check(sha)
    output.mkdir(parents=True, exist_ok=False)
    env = dict(os.environ)
    # Never inherit fixture bypasses or live-provider opt-ins.
    for key in list(env):
        if key.startswith(("SWARMCRAFT_TEST_", "SWARMCRAFT_LIVE_", "SWARMCRAFT_P0_")):
            del env[key]
    env.update(CARGO_BUILD_JOBS="2", CARGO_PROFILE_TEST_DEBUG="0", CARGO_PROFILE_DEV_DEBUG="0",
               CARGO_INCREMENTAL="0", CARGO_TERM_COLOR="never", SWARMCRAFT_REQUIRE_HUNG_GATE="1",
               SWARMCRAFT_P0_RUNTIME_EVIDENCE=str(output / "runtime"))
    if signed_suite(suite):
        env["SWARMCRAFT_P0_SIGNED_FAULT"] = suite.removeprefix("signed-runtime-")
        env["SWARMCRAFT_P0_SIGNED_EVIDENCE"] = str(output / "signed")
        (output / "signed").mkdir()
    report = {
        "schema": 1, "suite": suite, "revision": sha, "run_id": os.environ.get("GITHUB_RUN_ID"),
        "run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
        "run_url": os.environ.get("GITHUB_SERVER_URL", "") + "/" + os.environ.get("GITHUB_REPOSITORY", "") +
                   "/actions/runs/" + os.environ.get("GITHUB_RUN_ID", ""),
        "os": platform.platform(), "arch": platform.machine(), "started": utc(),
        "commands": [], "verdict": "INCOMPLETE",
    }
    write_json(output / "report.json", report)
    if suite == "runtime" or signed_suite(suite):
        if fabric_evidence is None:
            raise ValueError("runtime requires same-run Fabric build evidence")
        receipt = fabric_bundle_receipt(fabric_evidence, sha, report["run_id"], report["run_attempt"])
        write_json(output / "fabric-input.json", receipt)
        bundle = fabric_evidence / "p0-fabric/fabric-bundle"
        env["SWARMCRAFT_FABRIC_MOD_JAR"] = str(bundle / BUNDLE_FILES[0])
        env["SWARMCRAFT_RECONNECT_PROBE_CLASSPATH"] = os.pathsep.join(str(bundle / name) for name in BUNDLE_FILES[1:])
    for name, args in SUITES[suite]:
        args = [a.replace("EVIDENCE", str(output)) for a in args]
        log = output / (name + ".log")
        print(f"{suite}: {name}", flush=True)
        with log.open("wb") as f:
            code = subprocess.run(args, cwd=ROOT, env=env, stdout=f, stderr=subprocess.STDOUT).returncode
        # These logs contain only disposable identities. Also scrub inherited
        # CI credential values and disposable invite bearer tokens before upload.
        body = log.read_text(errors="replace")
        sanitized = redact_log(body, env)
        if sanitized != body:
            log.write_text(sanitized)
        body = sanitized
        if suite in {"runtime", "recovery"} or signed_suite(suite):
            for diagnostic in output.rglob("*.log"):
                if diagnostic == log:
                    continue
                original = diagnostic.read_text(errors="replace")
                redacted = redact_log(original, env)
                if original != redacted:
                    diagnostic.write_text(redacted)
        row = {"name": name, "command": args, "exit": code, "sha256": digest(log),
               "log": log.name, "capacity_skip": any(s in body for s in SKIP_MARKERS)}
        row["libtest_summaries"] = re.findall(
            r"^test result: .*?\d+ passed; \d+ failed; \d+ ignored.*$", body, re.MULTILINE)
        report["commands"].append(row)
        write_json(output / "report.json", report)
        print(f"{suite}: {name}: exit {code}, capacity skip={row['capacity_skip']}", flush=True)
        if code or row["capacity_skip"]:
            # Preserve the assertion location even when daemon diagnostics fill the tail.
            for line in body.splitlines():
                if "panicked at" in line or "assertion" in line or "timed out" in line:
                    print(line, flush=True)
            print("\n".join(body.splitlines()[-35:]), flush=True)
            report["verdict"] = "FAILED"
            write_json(output / "report.json", report)
            return 1
        source_check(sha)
    report["finished"] = utc()
    if suite == "fabric":
        create_fabric_bundle(output)
    if suite == "runtime" or signed_suite(suite):
        qualified = verify_runtime_scope(output, suite)
        report["runtime_scenarios"] = {name: "PASS" if name in qualified else "NOT_RUN"
                                       for name in RUNTIME_SCENARIOS}
        report["runtime_scope"] = "disposable Linux processes on one account; not independent physical hosts"
    report["verdict"] = "PASS"
    report["file_sha256"] = file_manifest(output)
    write_json(output / "report.json", report)
    return int(report["verdict"] != "PASS")

def verify_exit(folder: Path) -> dict:
    birth = json.loads((folder / "identity.json").read_text())
    death = json.loads((folder / "exit.json").read_text())
    if (any(birth[k] != death[k] for k in ("pid", "start_ticks", "machine_id_sha256", "boot_id", "pid_namespace"))
        or death["pidfd_readable"] is not True
        or death["observed_monotonic_ns"] <= birth["observed_monotonic_ns"]
        or Path(birth["exe"]).name != "java"):
        raise ValueError("exact real JVM exit not independently observed")
    return death

def verify_runtime_artifacts(output: Path, scope: Path, signed: bool) -> None:
    from runtime_inputs import PINS
    inputs = json.loads((output / "fabric-input.json").read_text())
    receipts = sorted(scope.glob("*-artifacts.json")) if signed else [scope / "artifacts.json"]
    if len(receipts) != (2 if signed else 1):
        raise ValueError("missing per-host runtime input receipts")
    for receipt in receipts:
        data = json.loads(receipt.read_text())
        for key, (version, sha256, _) in PINS.items():
            if data.get(key) != {"version": version, "sha256": sha256}:
                raise ValueError("runtime receipt disagrees with exact artifact pin: " + key)
        if data["swarmcraft_fabric"]["sha256"] != inputs["jars"]["server-bridge.jar"]:
            raise ValueError("runtime receipt disagrees with exact-run bridge")

def verify_runtime_scope(output: Path, suite: str) -> set[str]:
    if suite == "runtime":
        log = (output / "real-runtime.log").read_text()
        for marker in ("AGENT6_RUNTIME_INSTALL=PASS", "AGENT6_SUPPORTED_RUNTIME=PASS",
                       "AGENT6_ORPHAN_FENCE=PASS", "AGENT6_SAFE_RELAUNCH=PASS",
                       "AGENT6_HUNG_SHUTDOWN_FENCE=PASS", "AGENT6_HUNG_SHUTDOWN_UNCONFIRMED_EXIT=PASS",
                       "AGENT6_REAL_RUNTIME_ACCEPTANCE=PASS"):
            if len(re.findall(r"^" + marker + r" .+$", log, re.MULTILINE)) != 1:
                raise ValueError("missing exact runtime marker: " + marker)
        scope = output / "runtime"
        verify_runtime_artifacts(output, scope, False)
        death = verify_exit(scope / "orphan")
        new = json.loads((scope / "relaunch.json").read_text())
        if (new["pid"], new["start_ticks"]) == (death["pid"], death["start_ticks"]):
            raise ValueError("relaunch reused old JVM identity")
        if not any(marker in (scope / "orphan-fabric.log").read_text() for marker in
                   ("SwarmCraft controller ownership lost:", "SwarmCraft authority permit lost:")):
            raise ValueError("missing Fabric fail-closed evidence")
        frozen = json.loads((scope / "orphan/frozen.json").read_text())
        if (any(frozen[k] != death[k] for k in ("pid", "start_ticks", "machine_id_sha256", "boot_id", "pid_namespace"))
            or frozen["state"] not in ("T", "t")
            or frozen["observed_monotonic_ns"] >= death["observed_monotonic_ns"]):
            raise ValueError("missing exact frozen orphan negative observation")
        hung_death = verify_exit(scope / "hung")
        hung = json.loads((scope / "hung/frozen.json").read_text())
        status = json.loads((scope / "hung/status.json").read_text())
        if (any(hung[k] != hung_death[k] for k in ("pid", "start_ticks", "machine_id_sha256", "boot_id", "pid_namespace"))
            or hung["state"] not in ("T", "t") or hung["observed_monotonic_ns"] >= hung_death["observed_monotonic_ns"]
            or status["phase"] != "blocked" or status["runtime_ready"] is not False
            or not (scope / "hung/pending.json").stat().st_size
            or len({(scope / name).read_bytes() for name in
                    ("hung-before.txt", "hung-after.txt", "hung-exit-checkpoint.txt")}) != 1):
            raise ValueError("hung shutdown was not observed fail-closed with unchanged canonical checkpoint")
        unrelated_before = json.loads((scope / "hung/unrelated-before.json").read_text())
        unrelated_after = json.loads((scope / "hung/unrelated-after.json").read_text())
        if (unrelated_before["pid"] == hung_death["pid"]
            or Path(unrelated_before["exe"]).name != "sleep"
            or any(unrelated_before[k] != unrelated_after[k] for k in
                   ("pid", "start_ticks", "machine_id_sha256", "boot_id", "pid_namespace", "exe"))
            or unrelated_after["state"] in ("Z", "X", "x", "T", "t")
            or not unrelated_before["observed_monotonic_ns"] < hung_death["observed_monotonic_ns"] < unrelated_after["observed_monotonic_ns"]):
            raise ValueError("unrelated process not independently proven unaffected")
        if not any(marker in (scope / "hung/fabric.log").read_text() for marker in
                   ("SwarmCraft authority permit lost:", "SwarmCraft controller ownership lost:")):
            raise ValueError("missing hung-runtime terminal fence evidence")
        for name in ("artifacts.json", "java-version.log", "binary-sha256.txt"):
            if not (scope / name).stat().st_size:
                raise ValueError("missing runtime input evidence")
        return {"orphaned-process", "hung-shutdown"}
    else:
        log = (output / "signed-runtime.log").read_text()
        for marker in ("HOSTED_LIVE_GATEWAY_INITIAL_PASS", "HOSTED_LIVE_GATEWAY_HANDOFF_PASS",
                       "P0_OLD_JVM_ALIVE_AFTER_FAULT", "P0_OLD_JVM_EXIT_OBSERVED",
                       "P0_OLD_HOST_RECONNECT_FENCED", "HOSTED_LIVE_GATEWAY_RECOVERY_PASS"):
            if log.splitlines().count(marker) != 1:
                raise ValueError("missing exact signed runtime marker: " + marker)
        if len(re.findall(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", log, re.MULTILINE)) != 1:
            raise ValueError("signed runtime test invocation incomplete")
        scope = output / "signed"
        verify_runtime_artifacts(output, scope, True)
        mode = suite.removeprefix("signed-runtime-")
        if mode not in SIGNED_FAULTS or (scope / "fault-mode.txt").read_text() != mode:
            raise ValueError("wrong fault scenario")
        controller = json.loads((scope / "controller-fault.json").read_text())
        if (controller["fault"] != mode
            or controller["old_controller_exited"] is not (mode == "daemon-crash")
            or controller["old_controller_stopped"] is not (mode in {"daemon-suspension", "suspend-resume"})
            or controller["both_other_voters_stopped"] is not (mode in {"quorum-loss", "stale-permit-replay"})):
            raise ValueError("fault process states do not match requested scenario")
        death = verify_exit(scope / "old-jvm")
        new = json.loads((scope / "successor-jvm.json").read_text())
        old_epoch = json.loads((scope / "old-epoch.json").read_text())
        new_epoch = json.loads((scope / "successor-epoch.json").read_text())
        if (new["pid"], new["start_ticks"]) == (death["pid"], death["start_ticks"]):
            raise ValueError("successor reused old JVM identity")
        if (new_epoch["epoch_number"] != old_epoch["epoch_number"] + 1 or
            new_epoch["fencing_token"] != old_epoch["fencing_token"] + 1 or
            new_epoch["authority_peer_id"] == old_epoch["authority_peer_id"]):
            raise ValueError("successor generation not advanced")
        certificate = json.loads((scope / "recovery-certificate.json").read_text())
        if len(certificate["votes"]) < 2:
            raise ValueError("missing signed quorum certificate")
        alive = json.loads((scope / "fault-jvm-alive.json").read_text())
        fault = json.loads((scope / "fault-start.json").read_text())["observed_monotonic_ns"]
        if (any(alive[k] != death[k] for k in ("pid", "start_ticks", "machine_id_sha256", "boot_id", "pid_namespace"))
            or not fault <= alive["observed_monotonic_ns"] < death["observed_monotonic_ns"]):
            raise ValueError("old JVM not proven alive after daemon-only fault")
        if not (scope / "old-permit.txt").stat().st_size:
            raise ValueError("missing old permit evidence")
        fabric_log = (scope / "old-fabric.log").read_text()
        if not any(marker in fabric_log for marker in ("SwarmCraft authority permit lost:", "SwarmCraft controller ownership lost:")):
            raise ValueError("missing independent Fabric fail-closed observation")
        if mode in {"quorum-loss", "stale-permit-replay"}:
            denied = json.loads((scope / "isolated-route.json").read_text())
            if denied["route_verified"] is not False or denied["server_ready"] is not False:
                raise ValueError("quorum-loss route remained ready")
            if "SwarmCraft authority permit lost:" not in fabric_log:
                raise ValueError("missing actual permit-expiry evidence with old controller alive")
        if mode == "stale-permit-replay":
            replay = json.loads((scope / "replay.json").read_text())
            expected = digest(scope / "old-permit.txt")
            if (replay["count"] != len(replay["samples"]) or
                sum(fault <= r["monotonic_ns"] < death["observed_monotonic_ns"]
                    for r in replay["samples"]) < 2 or
                any(r["sha256"] != expected for r in replay["samples"])):
                raise ValueError("missing repeated exact stale permit exposure")
        if mode == "suspend-resume":
            suspended = json.loads((scope / "suspended-jvm.json").read_text())
            denied = json.loads((scope / "suspended-route.json").read_text())
            if (any(suspended[k] != death[k] for k in ("pid", "start_ticks", "machine_id_sha256", "boot_id", "pid_namespace"))
                or suspended["state"] not in ("T", "t")
                or not fault + 10_000_000_000 <= suspended["observed_monotonic_ns"] < death["observed_monotonic_ns"]
                or denied["route_verified"] is not False or denied["server_ready"] is not False):
                raise ValueError("missing real suspended-JVM denial before resume")
        if json.loads((scope / "reconnected-epoch.json").read_text()) != new_epoch:
            raise ValueError("old host did not converge to exact signed successor epoch")
        if "only the current authority may request a safe world stop" not in (scope / "old-operation-denial.txt").read_text():
            raise ValueError("old canonical operation was not specifically denied")
        route = json.loads((scope / "successor-route.json").read_text())
        if (not all(route[k] is True for k in ("route_verified", "server_ready", "quorum_verified", "hosting_consent_verified"))
            or route["epoch"] != new_epoch["epoch_number"] or route["fencing_token"] != new_epoch["fencing_token"]):
            raise ValueError("missing exact successor route evidence")
        if len({(scope / name).read_bytes() for name in ("final-sleep.json", "replica-sleep.json", "voter-sleep.json")}) != 1:
            raise ValueError("replicas did not converge to exact final signed sleep")
        checkpoints = json.loads((scope / "checkpoints.json").read_text())
        if not all(checkpoints.get(k) for k in ("predecessor_converged", "successor_at_route", "old_peer", "successor_peer")):
            raise ValueError("missing checkpoint identities")
        # Same boot only: process birth is rounded down to one clock tick;
        # pidfd observation is an upper bound on actual old process exit.
        # Refuse an ambiguous overlap instead of subtracting unlike clocks.
        started_ns = new["start_ticks"] * 1_000_000_000 // new["clock_ticks_per_second"]
        if new["machine_id_sha256"] != death["machine_id_sha256"] or new["boot_id"] != death["boot_id"] or new["pid_namespace"] != death["pid_namespace"] or started_ns < death["observed_boottime_ns"]:
            raise ValueError("successor birth not proven after observed old JVM exit")
        print(json.dumps({"fault_to_old_exit_ms": (death["observed_monotonic_ns"] - fault) / 1e6,
                          "fault_to_successor_route_observed_ms": (new["observed_monotonic_ns"] - fault) / 1e6,
                          "successor_start_before_observed_old_exit": False,
                          "timing_scope": "observed pidfd exit and sampled successor readiness; not exact fencing time"}))
        return {mode, "successor-failover", "old-host-reconnect"}

def verify_suite(root: Path, suite: str, sha: str, run_id: str, attempt: str) -> set[str]:
    folder = root / ("p0-" + suite)
    report = json.loads((folder / "report.json").read_text())
    expected = [name for name, _ in SUITES[suite]]
    if (report.get("schema") != 1 or report.get("suite") != suite or
        report.get("revision") != sha or report.get("run_id") != run_id or
        report.get("run_attempt") != attempt or report.get("verdict") != "PASS" or
        [row["name"] for row in report["commands"]] != expected):
        raise ValueError(f"{suite}: missing, wrong-run, or incomplete report")
    if report.get("file_sha256") != file_manifest(folder):
        raise ValueError(f"{suite}: missing or tampered evidence file inventory")
    for row in report["commands"]:
        if (row["exit"] != 0 or row["capacity_skip"] is not False or
            row["log"] != row["name"] + ".log" or digest(folder / row["log"]) != row["sha256"]):
            raise ValueError(f"{suite}: failed or tampered command evidence")
    if suite == "recovery":
        # Verify all exact raw Cargo markers independently, not just summary booleans.
        sys.path.insert(0, str(ROOT / "scripts/e2e"))
        from recovery_process_gate import CASES, verdict
        matrix = json.loads((folder / "recovery/result.json").read_text())
        if (matrix.get("revision") != sha or matrix.get("not_run") != [] or
            matrix.get("full_matrix_qualified") is not True or matrix.get("verdict") != "PASS" or
            matrix.get("selected") != list(CASES) or
            [r["case"] for r in matrix["results"]] != list(CASES)):
            raise ValueError("recovery matrix incomplete")
        for row in matrix["results"]:
            name = row["case"]
            if (row["revision"] != sha or row["verdict"] != "PASS" or row["log"] != name + ".log"
                or verdict(name, row["exit_code"], (folder / "recovery" / row["log"]).read_text()) != "PASS"):
                raise ValueError(f"recovery scenario {name} evidence invalid")
    if suite == "fabric":
        bundle = folder / "fabric-bundle"
        if {p.name for p in bundle.iterdir()} != set(BUNDLE_FILES) or any(
            not (bundle / name).is_file() or not (bundle / name).stat().st_size for name in BUNDLE_FILES
        ):
            raise ValueError("missing exact Fabric bundle")
    if suite == "runtime" or signed_suite(suite):
        receipt = json.loads((folder / "fabric-input.json").read_text())
        if receipt != fabric_bundle_receipt(root, sha, run_id, attempt):
            raise ValueError("runtime Fabric input does not match exact-run build")
        qualified = verify_runtime_scope(folder, suite)
        if report.get("runtime_scenarios") != {name: "PASS" if name in qualified else "NOT_RUN" for name in RUNTIME_SCENARIOS}:
            raise ValueError("runtime scenario receipt disagrees with evidence")
        return qualified
    return set()

def aggregate(root: Path, sha: str, run_id: str, attempt: str) -> int:
    source_check(sha)
    errors = []
    qualified = set()
    for suite in SUITES:
        try:
            qualified.update(verify_suite(root, suite, sha, run_id, attempt))
        except (OSError, ValueError, KeyError, TypeError) as exc:
            errors.append(f"{suite}: {exc}")
    missing = set(RUNTIME_SCENARIOS) - qualified
    if missing:
        errors.append("missing real Minecraft scenarios: " + ", ".join(sorted(missing)))
    print(json.dumps({"revision": sha, "run_id": run_id, "run_attempt": attempt,
                      "scope": "hosted Linux processes, not physical-device/native/release certification",
                      "runtime_scenarios": {name: "PASS" if name in qualified else "NOT_QUALIFIED"
                                            for name in RUNTIME_SCENARIOS},
                      "verdict": "NOT_QUALIFIED" if errors else "PASS", "errors": errors}, indent=2))
    return int(bool(errors))

def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("suite", choices=[*SUITES, "aggregate"])
    p.add_argument("--sha", required=True)
    p.add_argument("--output", required=True, type=Path)
    p.add_argument("--fabric-evidence", type=Path)
    a = p.parse_args()
    if a.suite == "aggregate":
        return aggregate(a.output.resolve(), a.sha, os.environ["GITHUB_RUN_ID"], os.environ["GITHUB_RUN_ATTEMPT"])
    return run(a.suite, a.sha, a.output.resolve(), a.fabric_evidence.resolve() if a.fabric_evidence else None)

if __name__ == "__main__":
    raise SystemExit(main())
