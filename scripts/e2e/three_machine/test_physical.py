#!/usr/bin/env python3
"""Physical verifier regression fixtures; never real physical/gameplay evidence."""
from __future__ import annotations

from copy import deepcopy
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import node
import physical as p
import run as gate
import test_gate as base_fixture

WORLD = "ab" * 32
BINDING = {"observations_sha256": "a" * 64,
           "redacted_media_manifest_sha256": "b" * 64,
           "review_sha256": "c" * 64, "media_sha256s": ["d" * 64]}


class TestPhysicalEvidence(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.base = self.root / "base"
        self.out = self.root / "physical"
        self.out.mkdir(mode=0o700)
        self.c = base_fixture.fixtures(self.base)
        self.world_fp = node.fp(self.c["fingerprint_salt"], WORLD)
        # These are schema fixtures, not signed or independently reviewed
        # physical evidence. The production base_binding is not bypassable.
        final = gate.load_json(self.base / "carol_denied.json")
        for n in final["nodes"].values():
            n["world_fingerprint"] = self.world_fp
            n["game_route_status"]["world_fingerprint"] = self.world_fp
        gate.save(self.base / "carol_denied.json", final)
        self.final = final["nodes"]
        self.case = "suspend"
        self.make_case(self.case)

    def make_case(self, case):
        index = p.CASES.index(case)
        directory = self.out / case
        directory.mkdir(mode=0o700, exist_ok=True)
        for i, stage in enumerate(p.STAGES):
            start = datetime(2026, 11, 8, 1, tzinfo=timezone.utc) + timedelta(minutes=10 * index + 2 * i)
            end = start + timedelta(seconds=10)
            authority = "alice" if stage == "before" else "bob"
            epoch = 4 + index * 2 + (stage != "before")
            snap = 10 + index * 3 + (stage == "returned")
            snapshot_epoch = epoch if stage != "survivors" else epoch - 1
            manifest = hashlib.sha256(f"{case}:{stage}".encode()).hexdigest()
            nodes = {}
            for role in p.STAGES[stage]:
                n = deepcopy(self.final[role])
                is_host = role == authority
                consent = deepcopy(self.final[role]["hosting_consent"])
                if role == "bob":
                    consent.update(enabled=True, heap_mib=4096, revision=125)
                n.update(epoch=epoch, fencing_token=epoch,
                         authority_fingerprint=self.final[authority]["identity_fingerprint"],
                         snapshot_number=snap, snapshot_epoch=snapshot_epoch,
                         canonical_head_sha256=manifest, snapshot_hash=manifest,
                         state_root="4" * 64 if stage == "returned" else "3" * 64,
                         hosting_consent=consent, runtime_ready=is_host,
                         java_runtime_version="25.0.5.1" if is_host else None,
                         minecraft_server_heap_mib=consent["heap_mib"] if is_host else None,
                         minecraft_server_process_observed=is_host,
                         world_server_process_count=int(is_host))
                n["game_route_status"].update(
                    epoch=epoch, fencing_token=epoch,
                    authority_fingerprint=n["authority_fingerprint"],
                    snapshot_hash=manifest,
                    proof_observed_unix_ms=int(start.timestamp() * 1000) + 1000)
                boot = hashlib.sha256(f"boot:{role}".encode()).hexdigest()
                mono = 10**12 + (index * 1000 + i * 100) * 10**9
                bt = mono
                if role == "alice" and stage == "returned":
                    if case in ("suspend", "hibernate"):
                        bt += 60 * 10**9
                    elif case == "power-loss":
                        boot = "f" * 64
                        mono = bt = 10**9
                pid = 1234 if role == "alice" else 2345
                n["physical"] = {"clock": {"boot_fingerprint": boot, "monotonic_ns": mono,
                                            "boottime_ns": bt, "uncertainty_ns": 1000},
                                 "world_jvms": [{"pid": pid, "start_ticks": 100 + index}]
                                 if is_host else []}
                if role == "alice" and stage == "returned":
                    n["physical"]["old_jvm_observation"] = {
                        "pid": 1234, "start_ticks": 100 + index,
                        "boot_fingerprint": hashlib.sha256(b"boot:alice").hexdigest(),
                        "state": "boot_changed" if case == "power-loss" else "pid_absent",
                        "observed_start_ticks": None, "proc_state": None}
                nodes[role] = n
            value = {"schema": p.SCHEMA, "case": case, "stage": stage,
                     "commit": self.c["commit"], "package_sha256": self.c["package_sha256"],
                     "base": BINDING, "started_utc": start.isoformat(),
                     "observed_utc": end.isoformat(), "nodes": nodes}
            p.write_new(directory / (stage + ".json"), value)
        return directory

    def edit(self, stage, change, case=None):
        path = self.out / (case or self.case) / (stage + ".json")
        value = p.load_record(path)
        change(value)
        # Mutations in these unit tests model tampering; no real capture uses
        # this path, and the production capture refuses to overwrite files.
        path.unlink()
        p.write_new(path, value)

    def observed(self, case=None):
        case = case or self.case
        return p.observations(self.c, self.base, BINDING, self.out / case, case)

    def review(self, case=None):
        case = case or self.case
        directory = self.out / case
        data = {"case": case, "commit": self.c["commit"], "package_sha256": self.c["package_sha256"],
                "base": BINDING, "observations_sha256": self.observed(case)["observations_sha256"],
                "reviewer": "Synthetic structural test only",
                "evidence_url": "https://github.com/MousaXD/swarmcraft/actions/runs/1",
                **{k: True for k in p.REVIEW_FLAGS}, "artifacts": []}
        media = directory / "evidence" / "fixture"
        media.mkdir(parents=True)
        for kind, role in sorted(p.MEDIA):
            path = media / f"{kind}-{role}.png"
            # Deliberate synthetic magic bytes for integrity verifier tests,
            # never images or genuine field proof.
            content = b"\x89PNG\r\n\x1a\n" + f"{case}/{kind}/{role}".encode() + b"x" * 64
            path.write_bytes(content)
            data["artifacts"].append({"kind": kind, "role": role,
                                      "file": str(path.relative_to(directory)),
                                      "sha256": hashlib.sha256(content).hexdigest()})
        p.write_new(directory / "review.json", data)
        return data

    def verify(self, case=None):
        return p.verify_case(self.c, self.base, BINDING, self.out, case or self.case)

    def test_clock_semantics_for_each_fault(self):
        for case in p.CASES:
            with self.subTest(case=case):
                if case != self.case:
                    self.make_case(case)
                value = self.observed(case)
                self.assertEqual(value["old_boot_changed"], case == "power-loss")
                if case in ("suspend", "hibernate"):
                    self.assertGreaterEqual(value["suspend_delta_bounds_ns"][0], p.MIN_SUSPEND_NS)
                elif case == "network-loss":
                    self.assertLessEqual(value["suspend_delta_bounds_ns"][1], p.MAX_NONSUSPEND_NS)
                else:
                    self.assertIsNone(value["suspend_delta_bounds_ns"])

    def test_process_suspension_not_physical_suspend(self):
        self.edit("returned", lambda s: s["nodes"]["alice"]["physical"]["clock"].update(
            boottime_ns=s["nodes"]["alice"]["physical"]["clock"]["monotonic_ns"]))
        with self.assertRaisesRegex(gate.Blocked, "physical_suspend_not_observed"):
            self.observed()

    def test_same_boot_power_loss_refused(self):
        self.make_case("power-loss")
        boot = p.load_record(self.out / "power-loss" / "before.json")["nodes"]["alice"]["physical"]["clock"]["boot_fingerprint"]
        def mutate(s):
            physical = s["nodes"]["alice"]["physical"]
            physical["clock"].update(boot_fingerprint=boot)
            physical["old_jvm_observation"].update(state="pid_absent")
        self.edit("returned", mutate, "power-loss")
        with self.assertRaisesRegex(gate.Blocked, "physical_power_boot_not_changed"):
            self.observed("power-loss")

    def test_new_boot_not_counted_as_suspend(self):
        def mutate(s):
            physical = s["nodes"]["alice"]["physical"]
            physical["clock"].update(boot_fingerprint="f"*64)
            physical["old_jvm_observation"].update(state="boot_changed")
        self.edit("returned", mutate)
        with self.assertRaisesRegex(gate.Blocked, "unexpected_boot_change"):
            self.observed()

    def test_network_loss_confounded_by_suspend(self):
        self.make_case("network-loss")
        self.edit("returned", lambda s: s["nodes"]["alice"]["physical"]["clock"].update(
            boottime_ns=s["nodes"]["alice"]["physical"]["clock"]["monotonic_ns"] + 60*10**9), "network-loss")
        with self.assertRaisesRegex(gate.Blocked, "physical_network_loss_confounded"):
            self.observed("network-loss")

    def test_surviving_voter_reboot_or_suspend_blocks(self):
        self.edit("survivors", lambda s: s["nodes"]["bob"]["physical"]["clock"].update(boot_fingerprint="f"*64))
        with self.assertRaisesRegex(gate.Blocked, "unexpected_boot_change"):
            self.observed()

    def test_survivor_suspend_blocks(self):
        self.edit("survivors", lambda s: s["nodes"]["carol"]["physical"]["clock"].update(
            boottime_ns=s["nodes"]["carol"]["physical"]["clock"]["monotonic_ns"] + 60*10**9))
        with self.assertRaisesRegex(gate.Blocked, "physical_surviving_voter_suspended"):
            self.observed()

    def test_old_jvm_presence_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["alice"]["physical"].update(world_jvms=[{"pid": 1234, "start_ticks": 100}]))
        with self.assertRaisesRegex(gate.Blocked, "unexpected_world_jvm_inventory"):
            self.observed()

    def test_old_exact_process_still_live_outside_world_inventory_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["alice"]["physical"]["old_jvm_observation"].update(state="still_live"))
        with self.assertRaisesRegex(gate.Blocked, "physical_exact_old_jvm_exit_unobserved"):
            self.observed()

    def test_pid_reuse_must_prove_different_start_ticks(self):
        def mutate(s):
            observation = s["nodes"]["alice"]["physical"]["old_jvm_observation"]
            observation.update(state="pid_reused", observed_start_ticks=observation["start_ticks"], proc_state="R")
        self.edit("returned", mutate)
        with self.assertRaisesRegex(gate.Blocked, "physical_exact_old_jvm_exit_unobserved"):
            self.observed()

    def test_exit_state_must_be_terminal(self):
        def mutate(s):
            observation = s["nodes"]["alice"]["physical"]["old_jvm_observation"]
            observation.update(state="exited", observed_start_ticks=observation["start_ticks"], proc_state="S")
        self.edit("returned", mutate)
        with self.assertRaisesRegex(gate.Blocked, "physical_exact_old_jvm_exit_unobserved"):
            self.observed()

    def test_old_process_receipt_wrong_start_ticks_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["alice"]["physical"]["old_jvm_observation"].update(start_ticks=999))
        with self.assertRaisesRegex(gate.Blocked, "physical_exact_old_jvm_exit_unobserved"):
            self.observed()

    def test_successor_pid_reuse_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["bob"]["physical"]["world_jvms"][0].update(start_ticks=999))
        with self.assertRaisesRegex(gate.Blocked, "physical_successor_jvm_replaced"):
            self.observed()

    def test_start_ticks_missing_or_boolean_blocks(self):
        self.edit("before", lambda s: s["nodes"]["alice"]["physical"]["world_jvms"][0].update(start_ticks=True))
        with self.assertRaisesRegex(gate.Blocked, "invalid_exact_jvm_identity"):
            self.observed()

    def test_stale_generation_blocks_even_with_successor_route(self):
        def mutate(s):
            for n in s["nodes"].values():
                n.update(epoch=4, fencing_token=4)
                n["game_route_status"].update(epoch=4, fencing_token=4)
        self.edit("survivors", mutate)
        with self.assertRaisesRegex(gate.Blocked, "physical_successor_generation_not_advanced"):
            self.observed()

    def test_last_checkpoint_restore_and_replica_convergence(self):
        self.edit("survivors", lambda s: [n.update(state_root="f"*64) for n in s["nodes"].values()])
        with self.assertRaisesRegex(gate.Blocked, "physical_last_accepted_checkpoint_not_restored"):
            self.observed()

    def test_returned_replica_divergence(self):
        self.edit("returned", lambda s: s["nodes"]["alice"].update(canonical_head_sha256="f"*64))
        with self.assertRaisesRegex(gate.Blocked, "physical_checkpoint_diverged"):
            self.observed()

    def test_no_new_checkpoint_blocks(self):
        self.edit("returned", lambda s: [n.update(snapshot_number=10) for n in s["nodes"].values()])
        with self.assertRaisesRegex(gate.Blocked, "physical_successor_progress_not_durable"):
            self.observed()

    def test_wrong_machine_or_package_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["alice"].update(machine_fingerprint="different"))
        with self.assertRaisesRegex(gate.Blocked, "physical_participant_or_package_changed"):
            self.observed()

    def test_wrong_world_or_identity_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["alice"].update(world_fingerprint="different"))
        with self.assertRaisesRegex(gate.Blocked, "physical_participant_or_package_changed"):
            self.observed()

    def test_stale_route_and_stale_host_denied(self):
        self.edit("returned", lambda s: s["nodes"]["alice"]["game_route_status"].update(
            authority_fingerprint=self.final["alice"]["identity_fingerprint"]))
        with self.assertRaisesRegex(gate.Blocked, "physical_fresh_successor_route_missing"):
            self.observed()

    def test_replayed_route_time_blocks(self):
        self.edit("returned", lambda s: s["nodes"]["alice"]["game_route_status"].update(proof_observed_unix_ms=1))
        with self.assertRaisesRegex(gate.Blocked, "physical_fresh_successor_route_missing"):
            self.observed()

    def test_withdrawn_successor_consent_cannot_be_reused(self):
        self.edit("before", lambda s: s["nodes"]["bob"]["hosting_consent"].update(revision=124))
        with self.assertRaisesRegex(gate.Blocked, "physical_successor_consent_not_reenabled"):
            self.observed()

    def test_consent_changed_during_fault_blocks(self):
        self.edit("survivors", lambda s: s["nodes"]["bob"]["hosting_consent"].update(revision=126))
        with self.assertRaisesRegex(gate.Blocked, "physical_host_consent_changed_during_fault"):
            self.observed()

    def test_base_binding_and_stage_order_required(self):
        self.edit("returned", lambda s: s.update(base={}))
        with self.assertRaisesRegex(gate.Blocked, "physical_stage_candidate_or_base_mismatch"):
            self.observed()

    def test_incomplete_capture_blocks(self):
        self.edit("returned", lambda s: s.update(capture_error="remote_capture_incomplete_alice"))
        with self.assertRaisesRegex(gate.Blocked, "physical_capture_incomplete"):
            self.observed()

    def test_base_review_required_before_capture(self):
        with self.assertRaises(gate.Blocked):
            p.base_binding(self.c, self.base, None)

    def test_base_binding_reverifies_full_core_observations_and_media(self):
        from evidence import REQUIRED
        base = self.root / "base-structural-only"
        c = base_fixture.fixtures(base)
        review = gate.load_json(gate.HERE / "review.example.json")
        review.update(commit=c["commit"], package_sha256=c["package_sha256"],
                      reviewer="Synthetic fixture only",
                      evidence_url="https://github.com/MousaXD/swarmcraft/actions/runs/1",
                      observations_sha256=gate.observations_sha256(base))
        for key, value in review.items():
            if type(value) is bool:
                review[key] = True
        review["artifacts"] = []
        media = base / "evidence" / "fixture"
        media.mkdir(parents=True)
        for kind, role in sorted(REQUIRED):
            path = media / f"{kind}-{role}.png"
            content = b"\x89PNG\r\n\x1a\n" + f"{kind}/{role}".encode() + b"x"*64
            path.write_bytes(content)
            review["artifacts"].append({"kind": kind, "role": role, "file": str(path.relative_to(base)),
                                        "sha256": hashlib.sha256(content).hexdigest()})
        review_file = base / "review.json"
        gate.save(review_file, review)
        binding = p.base_binding(c, base, review_file)
        self.assertEqual(binding["observations_sha256"], gate.observations_sha256(base))
        self.assertEqual(binding["media_sha256s"], sorted(r["sha256"] for r in review["artifacts"]))
        (base / review["artifacts"][0]["file"]).write_bytes(b"tampered")
        with self.assertRaises(gate.Blocked):
            p.base_binding(c, base, review_file)

    def test_missing_review_blocks(self):
        with self.assertRaises(FileNotFoundError):
            self.verify()

    def test_structural_review_checks_and_binding(self):
        self.review()
        self.assertEqual(self.verify()["verdict"], "READY")  # schema-only unit test
        self.edit("returned", lambda s: s["nodes"]["alice"]["physical"]["clock"].update(uncertainty_ns=999))
        with self.assertRaisesRegex(gate.Blocked, "physical_review_not_bound"):
            self.verify()

    def test_human_review_false_flag_blocks(self):
        review = self.review()
        review[p.REVIEW_FLAGS[0]] = False
        path = self.out / self.case / "review.json"
        path.unlink()
        p.write_new(path, review)
        with self.assertRaisesRegex(gate.Blocked, "physical_independent_review_incomplete"):
            self.verify()

    def test_modified_media_blocks(self):
        review = self.review()
        (self.out / self.case / review["artifacts"][0]["file"]).write_bytes(b"bad")
        with self.assertRaisesRegex(gate.Blocked, "physical_media_"):
            self.verify()

    def test_all_four_distinct_cases_structurally_verified(self):
        for case in p.CASES:
            if case != self.case:
                self.make_case(case)
            self.review(case)
        result = p.verify_all(self.c, self.base, BINDING, self.out)
        self.assertEqual([r["case"] for r in result["cases"]], list(p.CASES))

    def test_review_media_cannot_reuse_base_or_another_fault(self):
        for case in p.CASES:
            if case != self.case:
                self.make_case(case)
            self.review(case)
        first = p.load_record(self.out / "suspend" / "review.json")["artifacts"][0]
        first_content = (self.out / "suspend" / first["file"]).read_bytes()
        second_path = self.out / "hibernate" / "review.json"
        second = p.load_record(second_path)
        second_file = self.out / "hibernate" / second["artifacts"][0]["file"]
        second_file.write_bytes(first_content)
        second["artifacts"][0]["sha256"] = first["sha256"]
        second_path.unlink()
        p.write_new(second_path, second)
        self.assertEqual(self.verify("hibernate")["verdict"], "READY")
        with self.assertRaisesRegex(gate.Blocked, "physical_media_reused_across_faults"):
            p.verify_all(self.c, self.base, BINDING, self.out)

    def test_base_reviewed_media_cannot_be_reused(self):
        # Re-bind the synthetic observation fixture to a base review with the
        # same media digest. The media-reuse check must still reject it.
        review = self.review()
        binding = deepcopy(BINDING)
        binding["media_sha256s"] = [review["artifacts"][0]["sha256"]]
        directory = self.out / self.case
        for stage in p.STAGES:
            self.edit(stage, lambda s: s.update(base=binding))
        review["base"] = binding
        review["observations_sha256"] = p.observations(
            self.c, self.base, binding, directory, self.case)["observations_sha256"]
        (directory / "review.json").unlink()
        p.write_new(directory / "review.json", review)
        with self.assertRaisesRegex(gate.Blocked, "physical_media_reused_from_base_run"):
            p.verify_case(self.c, self.base, binding, self.out, self.case)

    def test_all_requires_every_fault(self):
        self.review()
        with self.assertRaises(FileNotFoundError):
            p.verify_all(self.c, self.base, BINDING, self.out)

    def test_no_overwrite_and_no_early_remote_call(self):
        with patch.object(gate, "remote") as remote:
            with self.assertRaisesRegex(gate.Blocked, "physical_stage_already_recorded"):
                p.capture(self.c, self.base, BINDING, self.out, self.case, "before", WORLD, "not-needed")
            with self.assertRaisesRegex(gate.Blocked, "physical_stage_out_of_order"):
                p.capture(self.c, self.base, BINDING, self.out, "hibernate", "survivors", WORLD, "not-needed")
            with self.assertRaisesRegex(gate.Blocked, "physical_world_does_not_match"):
                p.capture(self.c, self.base, BINDING, self.out, "hibernate", "before", "cd"*32, "not-needed")
            remote.assert_not_called()

    def test_remote_failure_retains_incomplete_record(self):
        path = self.root / "pids.json"
        gate.save(path, {r: {"desktop": 1234, "client": 2345} for r in gate.ROLES})
        with patch.object(gate, "remote", side_effect=[{"allowlisted": "capture"}, gate.Blocked("private host")]):
            with self.assertRaises(gate.Blocked):
                p.capture(self.c, self.base, BINDING, self.out, "hibernate", "before", WORLD, path)
        record = p.load_record(self.out / "hibernate" / "before.json")
        self.assertEqual(record["capture_error"], "remote_capture_incomplete_bob")
        self.assertEqual(set(record["nodes"]), {"alice"})
        self.assertNotIn("private host", json.dumps(record))


class TestPhysicalRecordSafety(unittest.TestCase):
    def test_record_refuses_overwrite_symlink_hardlink_and_duplicate_json(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "record.json"
            p.write_new(path, {"x": 1})
            self.assertEqual(p.load_record(path), {"x": 1})
            with self.assertRaises(FileExistsError):
                p.write_new(path, {"x": 2})
            symlink = root / "symlink"
            symlink.symlink_to(path)
            with self.assertRaises(OSError):
                p.load_record(symlink)
            hardlink = root / "hardlink"
            os.link(path, hardlink)
            with self.assertRaisesRegex(gate.Blocked, "unsafe_physical_record"):
                p.load_record(path)
            hardlink.unlink()
            path.write_text('{"x":1,"x":2}', encoding="utf-8")
            with self.assertRaisesRegex(gate.Blocked, "duplicate_physical_record_key"):
                p.load_record(path)

    def test_output_directory_must_be_private_and_separate(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            p.private_dir(root)
            public = root / "public"
            public.mkdir(mode=0o755)
            public.chmod(0o755)
            with self.assertRaisesRegex(gate.Blocked, "private_evidence_directory_required"):
                p.private_dir(public)
            with self.assertRaisesRegex(gate.Blocked, "physical_evidence_must_be_separate"):
                p.separate_output(public, root)


class TestReadOnlyPhysicalProbe(unittest.TestCase):
    def test_real_local_clock_and_process_start_are_readable_without_fault_injection(self):
        value = node.physical_clock("a"*64)
        self.assertTrue(p.valid_sha(value["boot_fingerprint"]))
        self.assertGreaterEqual(value["boottime_ns"] + value["uncertainty_ns"], value["monotonic_ns"])
        identity = node.physical_process_identity(os.getpid())
        self.assertEqual(identity["pid"], os.getpid())
        self.assertGreater(identity["start_ticks"], 0)

    def test_pid_reuse_while_reading_is_rejected(self):
        with patch.object(node, "world_server_inventory", return_value=[1234]), \
             patch.object(node, "isolated_process", return_value=True), \
             patch.object(node, "physical_process_identity", side_effect=[
                 {"pid": 1234, "start_ticks": 10}, {"pid": 1234, "start_ticks": 11}]):
            with self.assertRaises(SystemExit):
                node.physical_runtime_inventory(Path("/test"), WORLD, Path("/binary"), Path("/cli"))

    def test_exact_old_pid_state_classification_never_signals(self):
        boot = "a"*64
        for result, state in [(("R", 10), "still_live"), (("Z", 10), "exited"), (("R", 11), "pid_reused")]:
            with patch.object(node, "physical_process_stat", return_value=result), patch.object(node.os, "kill") as signal:
                self.assertEqual(node.observe_old_physical_jvm(1234, 10, boot, boot)["state"], state)
                signal.assert_not_called()
        with patch.object(node, "physical_process_stat", side_effect=FileNotFoundError):
            self.assertEqual(node.observe_old_physical_jvm(1234, 10, boot, boot)["state"], "pid_absent")
        with patch.object(node, "physical_process_stat") as probe:
            self.assertEqual(node.observe_old_physical_jvm(1234, 10, boot, "b"*64)["state"], "boot_changed")
            probe.assert_not_called()
        with patch.object(node, "physical_process_stat", side_effect=PermissionError):
            with self.assertRaises(PermissionError):
                node.observe_old_physical_jvm(1234, 10, boot, boot)

    def test_refuses_non_disposable_profile_without_remote_capture(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(node, "capture") as capture:
            a = SimpleNamespace(world=WORLD, data_dir=directory)
            with self.assertRaises(SystemExit):
                node.physical_capture(a)
            capture.assert_not_called()


if __name__ == "__main__":
    unittest.main()
