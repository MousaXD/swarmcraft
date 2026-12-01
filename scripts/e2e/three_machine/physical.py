#!/usr/bin/env python3
"""Supplemental real-machine fault evidence, separate from the hosted process gate.

No fault is injected by this program. Only authorized operators on disposable
hardware perform physical actions. A hash or clock reading cannot prove the
physical event, player login or reviewer independence.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import stat
import sys
from urllib.parse import urlparse

import run as gate
from evidence import EvidenceError, verify_review_artifacts

CASES = ("suspend", "hibernate", "power-loss", "network-loss")
STAGES = {"before": gate.ROLES, "survivors": ("bob", "carol"), "returned": gate.ROLES}
MEDIA = frozenset({("before", "alice"), ("physical_fault", "alice"),
                   ("survivor_gameplay", "bob"), ("survivor_gameplay", "carol"),
                   ("returned_fenced", "alice")})
REVIEW_FLAGS = (
    "independent_physical_devices_and_networks_verified",
    "physical_fault_kind_and_duration_observed",
    "old_host_remained_unavailable_until_successor_observed",
    "actual_authenticated_gameplay_and_marker_restored",
    "old_host_stale_hosting_attempt_denied",
    "no_valid_conflicting_authoritative_operations_observed",
    "redacted_media_and_package_provenance_verified",
)
# Conservative lower bound, not the production permit lifetime. The field
# operator must keep the old device unavailable until the real successor is
# verified. The clock difference is only a suspend/resume discriminator.
MIN_SUSPEND_NS = 30_000_000_000
MAX_NONSUSPEND_NS = 2_000_000_000
MAX_SAMPLE_UNCERTAINTY_NS = 100_000_000
SCHEMA = 1
MAX_RECORD_BYTES = 2 * 1024 * 1024
require = gate.require


def canonical_sha(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"),
                                     ensure_ascii=True, allow_nan=False).encode()).hexdigest()


def uint(value, minimum=0):
    return type(value) is int and minimum <= value <= 2**63 - 1


def valid_sha(value):
    return isinstance(value, str) and bool(re.fullmatch(r"[0-9a-f]{64}", value))


def private_dir(path, create=False):
    path = Path(path)
    if create:
        path.mkdir(mode=0o700, exist_ok=True)
    m = path.lstat()
    require(stat.S_ISDIR(m.st_mode) and m.st_uid == os.geteuid() and
            stat.S_IMODE(m.st_mode) == 0o700, "private_evidence_directory_required")
    return path.resolve(strict=True)


def separate_output(output, base_output):
    output, base_output = Path(output).resolve(), Path(base_output).resolve()
    require(output != base_output and not output.is_relative_to(base_output) and
            not base_output.is_relative_to(output), "physical_evidence_must_be_separate")


def base_binding(c, base_output, base_review):
    # Re-run the existing strict offline verifier; a saved READY boolean
    # cannot stand in for real base-stage, media and review evidence.
    verified = gate.verify(c, Path(base_output), base_review)
    require(verified["verdict"] == "READY", "base_field_run_not_ready")
    review = gate.load_json(base_review)
    return {"observations_sha256": verified["observations_sha256"],
            "redacted_media_manifest_sha256": verified["redacted_media_manifest_sha256"],
            "review_sha256": canonical_sha(review),
            "media_sha256s": sorted(r["sha256"] for r in review["artifacts"])}


def write_new(path, value):
    # Never replace an earlier observation, including a failed/partial one.
    # An interrupted write is a blocked run; use a new output directory.
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as stream:
        json.dump(value, stream, sort_keys=True, indent=2, allow_nan=False)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())


def load_record(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        meta = os.fstat(stream.fileno())
        require(stat.S_ISREG(meta.st_mode) and meta.st_uid == os.geteuid() and
                stat.S_IMODE(meta.st_mode) == 0o600 and meta.st_nlink == 1 and
                0 < meta.st_size <= MAX_RECORD_BYTES, "unsafe_physical_record")
        data = stream.read(MAX_RECORD_BYTES + 1)
        require(len(data) <= MAX_RECORD_BYTES, "physical_record_too_large")

    def unique(pairs):
        value = {}
        for key, item in pairs:
            require(key not in value, "duplicate_physical_record_key")
            value[key] = item
        return value

    return json.loads(data, object_pairs_hook=unique)



def clock(node):
    value = node["physical"]["clock"]
    require(valid_sha(value.get("boot_fingerprint")) and
            uint(value.get("monotonic_ns"), 1) and uint(value.get("boottime_ns"), 1) and
            uint(value.get("uncertainty_ns")) and
            value["uncertainty_ns"] <= MAX_SAMPLE_UNCERTAINTY_NS and
            value["boottime_ns"] + value["uncertainty_ns"] >= value["monotonic_ns"],
            "invalid_physical_clock")
    return value


def jvms(node, count):
    value = node["physical"]["world_jvms"]
    require(isinstance(value, list) and len(value) == count and
            type(node.get("world_server_process_count")) is int and
            node["world_server_process_count"] == count and
            node.get("minecraft_server_process_observed") is (count == 1) and
            node.get("runtime_ready") is (count == 1), "unexpected_world_jvm_inventory")
    for item in value:
        require(isinstance(item, dict) and set(item) == {"pid", "start_ticks"} and
                uint(item["pid"], 2) and uint(item["start_ticks"], 1), "invalid_exact_jvm_identity")
    return value


def clocks_between(before, after):
    """Return conservative bounds on time spent suspended, same boot only."""
    a, b = clock(before), clock(after)
    require(a["boot_fingerprint"] == b["boot_fingerprint"], "unexpected_boot_change")
    require(b["monotonic_ns"] > a["monotonic_ns"] and b["boottime_ns"] > a["boottime_ns"],
            "nonadvancing_physical_clock")
    gap = (b["boottime_ns"] - a["boottime_ns"]) - (b["monotonic_ns"] - a["monotonic_ns"])
    uncertainty = a["uncertainty_ns"] + b["uncertainty_ns"]
    require(gap + uncertainty >= -MAX_NONSUSPEND_NS, "regressing_suspend_clock")
    return gap - uncertainty, gap + uncertainty


def validate_stage(c, base_output, binding, case, stage, value):
    require("capture_error" not in value, "physical_capture_incomplete")
    require(value.get("schema") == SCHEMA and value.get("case") == case and
            value.get("stage") == stage and value.get("commit") == c["commit"] and
            value.get("package_sha256") == c["package_sha256"] and value.get("base") == binding,
            "physical_stage_candidate_or_base_mismatch")
    pre = gate.load_json(Path(base_output) / "preflight.json")["nodes"]
    base = gate.load_json(Path(base_output) / "carol_denied.json")
    nodes = value["nodes"]
    require(set(nodes) == set(STAGES[stage]), "physical_stage_roles_missing")
    start = gate.timestamp(value.get("started_utc"), "physical_start")
    end = gate.timestamp(value.get("observed_utc"), "physical_end")
    require(start > gate.timestamp(base.get("observed_utc"), "base_final_stage") and
            0 < (end - start).total_seconds() <= 330, "physical_stage_time_invalid")
    authority_role = "alice" if stage == "before" else "bob"
    authority = base["nodes"][authority_role]["identity_fingerprint"]
    common = ("epoch", "fencing_token", "snapshot_number", "snapshot_epoch",
              "canonical_head_sha256", "state_root")
    for role, node in nodes.items():
        expected = base["nodes"][role]
        require(node.get("machine_fingerprint") == pre[role]["machine_fingerprint"] and
                node.get("installed_executable_sha256") == pre[role]["installed_executable_sha256"] and
                node.get("identity_fingerprint") == expected["identity_fingerprint"] and
                node.get("world_fingerprint") == expected["world_fingerprint"],
                "physical_participant_or_package_changed_" + role)
        require(node.get("canonical") is True and node.get("safety_level") == "Canonical" and
                node.get("snapshot_verify_passed") is True and
                node.get("authorized_peers") == 3 and node.get("authority_fingerprint") == authority,
                "physical_signed_authority_unverified_" + role)
        require(all(uint(node.get(k), 1) for k in common[:4]) and
                all(valid_sha(node.get(k)) for k in common[4:]), "physical_checkpoint_missing")
        require(all(node.get(k) == nodes[authority_role].get(k) for k in common),
                "physical_checkpoint_diverged")
        require(all(node.get(k) == expected.get(k) and node.get(k)
                    for k in ("minecraft_version", "fabric_loader_version")),
                "physical_runtime_version_changed")
        require(node.get("desktop_process_observed") is True and
                node.get("minecraft_client_process_observed") is True,
                "physical_installed_client_not_observed")
        consent = node["hosting_consent"]
        require(consent.get("available") is True and consent.get("identity_bound") is True and
                consent.get("world_bound") is True and uint(consent.get("revision"), 1),
                "physical_host_consent_unbound")
        if role == "carol":
            require(consent.get("enabled") is False and type(consent.get("heap_mib")) is int and
                    consent["heap_mib"] == 0 and consent == expected["hosting_consent"],
                    "physical_player_only_consent_changed")
        else:
            require(consent.get("enabled") is True and uint(consent.get("heap_mib"), 512) and
                    consent["heap_mib"] <= 65536, "physical_host_consent_missing")
        is_host = role == authority_role
        jvms(node, int(is_host))
        if is_host:
            require(node.get("minecraft_server_heap_mib") == consent["heap_mib"] and
                    isinstance(node.get("java_runtime_version"), str) and node["java_runtime_version"],
                    "physical_host_heap_or_java_unverified")
        clock(node)
        route = node["game_route_status"]
        host_route = nodes[authority_role]["game_route_status"]
        proof_time = route.get("proof_observed_unix_ms")
        require(route.get("verified") is True and route.get("world_fingerprint") == node["world_fingerprint"] and
                route.get("authority_fingerprint") == authority and route.get("epoch") == node["epoch"] and
                route.get("fencing_token") == node["fencing_token"] and
                route.get("local_gateway") == expected["game_route_status"]["local_gateway"] and
                valid_sha(route.get("snapshot_hash")) and route["snapshot_hash"] == host_route.get("snapshot_hash") and
                route["snapshot_hash"] == nodes[authority_role].get("snapshot_hash") and
                uint(proof_time, 1) and
                int(start.timestamp() * 1000) - gate.MAX_ROUTE_CLOCK_SKEW_MS <= proof_time <=
                int(end.timestamp() * 1000) + gate.MAX_ROUTE_CLOCK_SKEW_MS,
                "physical_fresh_successor_route_missing_" + role)
    if stage == "before":
        alice = nodes["alice"]
        # Bob was explicitly withdrawn in the mandatory core field run.
        # The operator, not the probe, re-enables Bob for this exercise.
        require(nodes["bob"]["hosting_consent"]["revision"] >
                base["nodes"]["bob"]["hosting_consent"]["revision"],
                "physical_successor_consent_not_reenabled")
        require(alice.get("host_readiness_state") == "safe" and
                alice.get("safe_to_shutdown") is True and
                alice.get("successor_fingerprint") == nodes["bob"]["identity_fingerprint"],
                "physical_surviving_quorum_not_ready")
        require(alice["epoch"] >= base["nodes"]["alice"]["epoch"] and
                alice["fencing_token"] >= base["nodes"]["alice"]["fencing_token"] and
                alice["snapshot_number"] >= base["nodes"]["alice"]["snapshot_number"],
                "physical_baseline_regressed")
    return start, end


def capture(c, base_output, binding, output, case, stage, world, pids):
    require(re.fullmatch(r"[0-9a-f]{64}", world or ""), "physical_world_id_required")
    require(case in CASES and stage in STAGES, "physical_case_or_stage_invalid")
    world_fp = hmac.new(bytes.fromhex(c["fingerprint_salt"]), world.encode("ascii"),
                        hashlib.sha256).hexdigest()
    require(world_fp == gate.load_json(Path(base_output) / "carol_denied.json")["nodes"]["alice"]["world_fingerprint"],
            "physical_world_does_not_match_reviewed_base")
    case_dir = private_dir(output / case, create=True)
    target = case_dir / (stage + ".json")
    require(not target.exists() and not target.is_symlink(), "physical_stage_already_recorded")
    stages = tuple(STAGES)
    index = stages.index(stage)
    require(all((case_dir / (s + ".json")).is_file() for s in stages[:index]) and
            not any((case_dir / (s + ".json")).exists() for s in stages[index + 1:]),
            "physical_stage_out_of_order")
    # Validate preceding receipts before contacting any authorized host.
    previous = None
    for earlier in stages[:index]:
        value = load_record(case_dir / (earlier + ".json"))
        start, end = validate_stage(c, base_output, binding, case, earlier, value)
        require(previous is None or start > previous, "physical_stage_out_of_order")
        previous = end
    started = datetime.now(timezone.utc)
    require(previous is None or started > previous, "physical_stage_out_of_order")
    if index == 2:
        validate_recovery(load_record(case_dir / "before.json")["nodes"],
                          load_record(case_dir / "survivors.json")["nodes"])
    local_pids = gate.load_json(pids)
    require(set(STAGES[stage]).issubset(local_pids), "physical_pids_missing")
    nodes = {}
    value = {"schema": SCHEMA, "case": case, "stage": stage, "commit": c["commit"],
             "package_sha256": c["package_sha256"], "base": binding,
             "started_utc": started.isoformat(), "nodes": nodes}
    try:
        for role in STAGES[stage]:
            local = local_pids[role]
            old_args = {}
            if stage == "returned" and role == "alice":
                old = load_record(case_dir / "before.json")["nodes"]["alice"]
                old_process = jvms(old, 1)[0]
                old_args = {"old_pid": old_process["pid"], "old_start_ticks": old_process["start_ticks"],
                            "old_boot_fingerprint": clock(old)["boot_fingerprint"]}
            nodes[role] = gate.remote(c, role, "physical-capture", world=world,
                                      desktop_pid=local.get("desktop"), client_pid=local.get("client"),
                                      server_pid=local.get("server"), **old_args)
    except (gate.Blocked, OSError, ValueError, KeyError, TypeError, AttributeError):
        # Retain any completed allowlisted captures and a fixed error code.
        # Do not preserve SSH stderr, private endpoints or exception text.
        value["capture_error"] = "remote_capture_incomplete_" + role
        raise
    finally:
        value["observed_utc"] = datetime.now(timezone.utc).isoformat()
        write_new(target, value)
    # Retain rejected observations as well as accepted ones. Never rewrite.
    validate_stage(c, base_output, binding, case, stage, value)
    if stage == "survivors":
        validate_recovery(load_record(case_dir / "before.json")["nodes"], nodes)
    elif stage == "returned":
        observations(c, base_output, binding, case_dir, case)


def validate_recovery(before, survivors):
    old, successor = before["alice"], survivors["bob"]
    for role in ("bob", "carol"):
        low, high = clocks_between(before[role], survivors[role])
        require(-MAX_NONSUSPEND_NS <= low <= high <= MAX_NONSUSPEND_NS,
                "physical_surviving_voter_suspended")
        require(before[role]["hosting_consent"] == survivors[role]["hosting_consent"],
                "physical_host_consent_changed_during_fault")
        require(before[role]["game_route_status"]["proof_observed_unix_ms"] <
                survivors[role]["game_route_status"]["proof_observed_unix_ms"],
                "physical_route_replayed")
    require(successor["epoch"] > old["epoch"] and successor["fencing_token"] > old["fencing_token"],
            "physical_successor_generation_not_advanced")
    require(successor["state_root"] == old["state_root"] and
            successor["snapshot_number"] >= old["snapshot_number"],
            "physical_last_accepted_checkpoint_not_restored")


def observations(c, base_output, binding, case_dir, case):
    records = {}
    previous = None
    for stage in STAGES:
        value = load_record(case_dir / (stage + ".json"))
        start, end = validate_stage(c, base_output, binding, case, stage, value)
        require(previous is None or start > previous, "physical_stage_out_of_order")
        previous = end
        records[stage] = value
    before, survivors, returned = (records[s]["nodes"] for s in STAGES)
    old, successor = before["alice"], survivors["bob"]
    validate_recovery(before, survivors)
    for role in ("bob", "carol"):
        low, high = clocks_between(survivors[role], returned[role])
        require(-MAX_NONSUSPEND_NS <= low <= high <= MAX_NONSUSPEND_NS,
                "physical_surviving_voter_suspended")
    require(returned["bob"]["epoch"] == successor["epoch"] and
            returned["bob"]["fencing_token"] == successor["fencing_token"] and
            returned["bob"]["snapshot_epoch"] == successor["epoch"] and
            returned["bob"]["snapshot_number"] > old["snapshot_number"] and
            returned["bob"]["snapshot_number"] >= successor["snapshot_number"] and
            returned["bob"]["canonical_head_sha256"] != old["canonical_head_sha256"],
            "physical_successor_progress_not_durable")
    require(clock(successor)["boot_fingerprint"] == clock(returned["bob"])["boot_fingerprint"] and
            jvms(successor, 1) == jvms(returned["bob"], 1),
            "physical_successor_jvm_replaced_before_return")
    for role in gate.ROLES:
        require(before[role]["hosting_consent"] == returned[role]["hosting_consent"] and
                (role not in survivors or before[role]["hosting_consent"] == survivors[role]["hosting_consent"]),
                "physical_host_consent_changed_during_fault")
        proof_times = [records[s]["nodes"][role]["game_route_status"]["proof_observed_unix_ms"]
                       for s in STAGES if role in records[s]["nodes"]]
        require(all(a < b for a, b in zip(proof_times, proof_times[1:])), "physical_route_replayed")
    # No JVM remains bound to the old host's world at the returned sample.
    # No claim is made about the exact exit time or continuous exclusion
    # during the unobserved physical outage; media review is still required.
    jvms(old, 1)
    jvms(returned["alice"], 0)
    a, b = clock(old), clock(returned["alice"])
    receipt = returned["alice"]["physical"].get("old_jvm_observation")
    expected = {**jvms(old, 1)[0], "boot_fingerprint": a["boot_fingerprint"]}
    require(isinstance(receipt, dict) and
            set(receipt) == {*expected, "state", "observed_start_ticks", "proc_state"} and
            {k: receipt.get(k) for k in expected} == expected,
            "physical_exact_old_jvm_exit_unobserved")
    state = receipt["state"]
    observed_start, proc_state = receipt["observed_start_ticks"], receipt["proc_state"]
    if a["boot_fingerprint"] != b["boot_fingerprint"]:
        exited = state == "boot_changed" and observed_start is None and proc_state is None
    elif state == "pid_absent":
        exited = observed_start is None and proc_state is None
    elif state == "pid_reused":
        exited = (uint(observed_start, 1) and observed_start != expected["start_ticks"] and
                  proc_state in ("R", "S", "D", "Z", "T", "t", "X", "x", "K", "W", "P", "I"))
    elif state == "exited":
        exited = observed_start == expected["start_ticks"] and proc_state in ("Z", "X", "x")
    else:
        exited = False
    require(exited, "physical_exact_old_jvm_exit_unobserved")
    bounds = None
    if case == "power-loss":
        require(a["boot_fingerprint"] != b["boot_fingerprint"], "physical_power_boot_not_changed")
    else:
        low, high = clocks_between(old, returned["alice"])
        bounds = [low, high]
        if case in ("suspend", "hibernate"):
            require(low >= MIN_SUSPEND_NS, "physical_suspend_not_observed_by_clocks")
        else:
            require(-MAX_NONSUSPEND_NS <= low <= high <= MAX_NONSUSPEND_NS,
                    "physical_network_loss_confounded_by_suspend")
    return {"observations_sha256": canonical_sha(records),
            "suspend_delta_bounds_ns": bounds,
            "old_boot_changed": a["boot_fingerprint"] != b["boot_fingerprint"]}


def verify_case(c, base_output, binding, output, case):
    case_dir = private_dir(output / case)
    observed = observations(c, base_output, binding, case_dir, case)
    review = load_record(case_dir / "review.json")
    require(review.get("case") == case and review.get("commit") == c["commit"] and
            review.get("package_sha256") == c["package_sha256"] and
            review.get("base") == binding and review.get("observations_sha256") == observed["observations_sha256"],
            "physical_review_not_bound")
    require(all(review.get(flag) is True for flag in REVIEW_FLAGS),
            "physical_independent_review_incomplete")
    require(isinstance(review.get("reviewer"), str) and len(review["reviewer"].strip()) >= 3,
            "physical_reviewer_missing")
    url = review.get("evidence_url")
    require(isinstance(url, str) and urlparse(url).scheme == "https" and
            bool(urlparse(url).hostname) and "example." not in urlparse(url).hostname,
            "physical_review_evidence_url_missing")
    try:
        manifest = verify_review_artifacts(review, case_dir, required=MEDIA)
        require(not set(binding["media_sha256s"]).intersection(r["sha256"] for r in review["artifacts"]),
                "physical_media_reused_from_base_run")
    except EvidenceError as exc:
        raise gate.Blocked("physical_media_" + str(exc)) from exc
    return {"verdict": "READY", "scope": "reviewed_physical_fault_observations_not_release_certification",
            "case": case, "commit": c["commit"], "package_sha256": c["package_sha256"],
            "base": binding, **observed, "redacted_media_manifest_sha256": manifest,
            "reviewer": review["reviewer"], "evidence_url": url}


def verify_all(c, base_output, binding, output):
    results = [verify_case(c, base_output, binding, output, case) for case in CASES]
    # Each case is a distinct physical exercise, not reused observation or
    # media receipts. Validate chronological non-overlap in the specified order.
    previous = None
    media = set()
    last_bob = None
    for case in CASES:
        directory = output / case
        first = load_record(directory / "before.json")
        last = load_record(directory / "returned.json")
        start = gate.timestamp(first["started_utc"], "physical_case_start")
        require(previous is None or start > previous, "physical_cases_overlap_or_out_of_order")
        previous = gate.timestamp(last["observed_utc"], "physical_case_end")
        alice = first["nodes"]["alice"]
        if last_bob is not None:
            require(alice["epoch"] > last_bob["epoch"] and
                    alice["fencing_token"] > last_bob["fencing_token"] and
                    alice["snapshot_number"] >= last_bob["snapshot_number"],
                    "physical_case_authority_not_safely_returned")
        last_bob = last["nodes"]["bob"]
        records = load_record(directory / "review.json")["artifacts"]
        hashes = {r["sha256"] for r in records}
        require(not media.intersection(hashes), "physical_media_reused_across_faults")
        media.update(hashes)
    return {"verdict": "READY", "scope": "four_reviewed_physical_faults_not_release_certification",
            "commit": c["commit"], "package_sha256": c["package_sha256"], "base": binding,
            "cases": results}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("action", choices=("capture", "observations-digest", "verify", "verify-all"))
    p.add_argument("--config", required=True)
    p.add_argument("--base-output", required=True)
    p.add_argument("--base-review", required=True)
    p.add_argument("--output", required=True)
    p.add_argument("--case", choices=CASES)
    p.add_argument("--stage", choices=STAGES)
    p.add_argument("--world")
    p.add_argument("--pids")
    a = p.parse_args()
    try:
        c = gate.config(a.config)
        separate_output(a.output, a.base_output)
        output = private_dir(a.output, create=a.action == "capture")
        binding = base_binding(c, a.base_output, a.base_review)
        require(a.action == "verify-all" or a.case, "physical_case_required")
        if a.action == "capture":
            require(a.stage and a.pids, "physical_capture_stage_and_pids_required")
            capture(c, a.base_output, binding, output, a.case, a.stage, a.world, a.pids)
            result = {"verdict": "EVIDENCE_RECORDED_NOT_CERTIFIED"}
        elif a.action == "observations-digest":
            result = {"verdict": "EVIDENCE_DIGEST_ONLY_NOT_CERTIFIED", "base": binding,
                      **observations(c, a.base_output, binding, private_dir(output / a.case), a.case)}
        elif a.action == "verify":
            result = verify_case(c, a.base_output, binding, output, a.case)
        else:
            result = verify_all(c, a.base_output, binding, output)
        print(json.dumps(result, sort_keys=True))
    except (gate.Blocked, OSError, ValueError, KeyError, TypeError, AttributeError, IndexError) as exc:
        reason = str(exc) if isinstance(exc, gate.Blocked) else "missing_or_invalid_physical_evidence"
        print(json.dumps({"verdict": "BLOCKED", "reason": reason}), file=sys.stderr)
        raise SystemExit(2) from None


if __name__ == "__main__":
    main()
