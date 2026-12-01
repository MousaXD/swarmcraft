#!/usr/bin/env python3
"""Strict local consensus-process evidence, not Minecraft/field certification.

Cargo's successful exit alone is insufficient: positive recovery tests may
return early when real hosting capacity is unavailable. Require the exact
scenario marker and single successful test result. Record host memory samples
for diagnosis only; the Rust production memory/cgroup/consent checks still
decide admission. Never change the host's memory policy or ownership records.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
CASES = {
    "three": (
        "consensus_partition_safety",
        "three_daemon_unclean_quorum_loss_never_falls_back_to_solo",
        r"capacity voters=3 surviving_voters=2 recovery_permit_ms=[0-9]+",
    ),
    "five": (
        "consensus_partition_safety",
        "five_daemon_unclean_quorum_loss_never_falls_back_to_solo",
        r"capacity voters=5 surviving_voters=3 recovery_permit_ms=[0-9]+",
    ),
    "promise-fence": (
        "consensus_partition_safety",
        "promised_voters_cannot_renew_the_predecessors_lease_after_reconnecting",
        r"RECOVERY_PROMISE_LEASE_FENCE_PASS: independent old majority works; both promised voters refuse",
    ),
    "certificate-restart": (
        "recovery_successor_dies",
        "formed_recovery_certificate_locks_value_until_certified_candidate_resumes",
        r"EXACT_DURABLE_CERTIFICATE_RESUMED",
    ),
}
SKIPS = (
    "Skipping positive quorum-recovery process scenario because safe hosting capacity is unavailable",
    "low-memory runner correctly denies capacity:",
)
RESULT = re.compile(
    r"^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; "
    r"[0-9]+ filtered out; finished in [0-9.]+s$", re.MULTILINE
)


def verdict(case: str, code: int, log: str) -> str:
    if code != 0:
        return "FAILED"
    if any(skip in log for skip in SKIPS):
        return "CAPACITY_BLOCKED"
    _, name, marker = CASES[case]
    marker_line = re.compile(r"^(?:test " + re.escape(name) + r" \.\.\. )?" + marker + r"$", re.MULTILINE)
    if len(RESULT.findall(log)) != 1 or len(marker_line.findall(log)) != 1:
        return "INCOMPLETE"
    if len(re.findall(r"^test result:", log, re.MULTILINE)) != 1:
        return "INCOMPLETE"
    return "PASS"


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()


def clean_revision() -> str:
    if git("status", "--porcelain", "--untracked-files=no"):
        raise RuntimeError("tracked source is dirty; commit the reviewed changes before qualification")
    return git("rev-parse", "HEAD")


def sample_memory() -> dict:
    sample = {"utc": dt.datetime.now(dt.timezone.utc).isoformat()}
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            key, _, value = line.partition(":")
            if key in {"MemTotal", "MemAvailable", "SwapFree"}:
                sample[key + "_kib"] = int(value.split()[0])
    except (OSError, ValueError, IndexError) as exc:
        sample["sample_error"] = str(exc)
    return sample


def run_case(case: str, output: Path, revision: str) -> dict:
    suite, name, _ = CASES[case]
    command = [
        "flock", "-x", "/tmp/swarmcraft-sabathon-cargo.lock",
        "cargo", "test", "--locked", "--offline", "--jobs", "2",
        "-p", "swarm-cli", "--test", suite, "--",
        "--exact", name, "--nocapture", "--test-threads=1",
    ]
    env = {k: v for k, v in os.environ.items() if not k.startswith("SWARMCRAFT_TEST_")}
    env.update(
        CARGO_BUILD_JOBS="2", CARGO_PROFILE_TEST_DEBUG="0",
        CARGO_PROFILE_DEV_DEBUG="0", CARGO_INCREMENTAL="0",
    )
    log_path = output / (case + ".log")
    memory_path = output / (case + ".memory.jsonl")
    print(f"{case}: executing {name}", flush=True)
    with log_path.open("x", encoding="utf-8") as log, memory_path.open("x", encoding="utf-8") as memory:
        with subprocess.Popen(command, cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT) as process:
            while True:
                memory.write(json.dumps(sample_memory()) + "\n")
                memory.flush()
                try:
                    code = process.wait(timeout=1)
                    break
                except subprocess.TimeoutExpired:
                    continue
    result = verdict(case, code, log_path.read_text(errors="replace"))
    if clean_revision() != revision:
        result = "SOURCE_CHANGED"
    return {
        "case": case, "revision": revision, "command": command, "exit_code": code,
        "verdict": result, "log": log_path.name, "host_memory_samples": memory_path.name,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True, help="new private evidence directory")
    parser.add_argument("--case", choices=CASES, action="append", help="repeat for selected scenarios; default all")
    args = parser.parse_args()
    if sys.platform != "linux":
        parser.error("this local gate uses Linux flock and /proc/meminfo")
    selected = args.case or list(CASES)
    if len(selected) != len(set(selected)):
        parser.error("do not repeat scenarios in a single evidence directory")
    os.umask(0o077)
    revision = clean_revision()
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    results = []
    # Record every completed result immediately; a truncated run must not
    # acquire a PASS summary just because its first case succeeded.
    for case in selected:
        result = run_case(case, output, revision)
        results.append(result)
        (output / (case + ".result.json")).write_text(
            json.dumps(result, indent=2) + "\n", encoding="utf-8"
        )
        print(f"{case}: {result['verdict']}", flush=True)
        if result["verdict"] != "PASS":
            break
    complete = len(results) == len(selected) and all(r["verdict"] == "PASS" for r in results)
    report = {
        "revision": revision, "scope": "local consensus processes only",
        "selected": selected, "results": results,
        "verdict": "PASS" if complete else "NOT_QUALIFIED",
    }
    (output / "result.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return 0 if complete else 1


if __name__ == "__main__":
    raise SystemExit(main())
