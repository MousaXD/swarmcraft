#!/usr/bin/env python3
"""Negative-only unit checks. Synthetic records are NEVER real E2E evidence."""
from __future__ import annotations
import json
from datetime import datetime, timezone
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import run as gate

SHA = "a" * 64
COMMIT = "b" * 40
BOB = "bob-fp"
ALICE = "alice-fp"
CAROL = "carol-fp"
EXECUTABLE_HASHES = {name: SHA for name in gate.EXECUTABLES}


def installation(role):
    return {"machine_fingerprint": "host-" + role, "egress_fingerprint": "wan-" + role,
            "package_sha256": SHA, "package_version": "0.5.1",
            "app_installed": True, "cli_installed": True, "all_required_sidecars_installed": True,
            "os": "linux", "package_payload_verified": True,
            "installed_executable_sha256": dict(EXECUTABLE_HASHES)}


def config():
    return {
        "schema_version": 1, "commit": COMMIT,
        "package_sha256": SHA, "fingerprint_salt": SHA,
        "nodes": {
            role: {
                "ssh": "test-" + role, "package": "/tmp/swarmcraft.deb",
                "binary": "/usr/bin/swarmcraft-desktop",
                "cli": "/usr/bin/swarmcraft", "data_dir": "/tmp/e2e/" + role,
                "network_class": "home_nat",
            } for role in gate.ROLES
        },
    }


def node(role, stage):
    after_withdrawal = stage in ("bob_withdrawn", "carol_denied")
    authority = BOB if stage in ("bob_recovered", "alice_returned") else ALICE
    epoch = 3 if after_withdrawal else (2 if authority == BOB else 1)
    snapshot_number = 5 if after_withdrawal else (4 if stage == "alice_returned" else 3)
    withdrawn_bob = after_withdrawal and role == "bob"
    route_present = stage in ("checkpoint", "bob_recovered", "alice_returned",
                              "bob_withdrawn", "carol_denied")
    stage_index = list(gate.STAGES).index(stage) + 1
    stage_time = datetime(2026, 11, 8, 0, stage_index, tzinfo=timezone.utc)
    route = ({
        "verified": True,
        "world_fingerprint": "world-fp",
        "authority_fingerprint": authority,
        "local_gateway": "127.0.0.1:" + str({"alice": 25570, "bob": 25571, "carol": 25572}[role]),
        "epoch": epoch,
        "fencing_token": epoch,
        "snapshot_hash": ("4" if after_withdrawal else "1" if authority == ALICE else "2") * 64,
        "proof_observed_unix_ms": int(stage_time.timestamp() * 1000) - 1000,
    } if route_present else {"verified": False})
    return {
        "machine_fingerprint": "host-" + role,
        "installed_executable_sha256": dict(EXECUTABLE_HASHES),
        "world_fingerprint": "world-fp",
        "identity_fingerprint": {"alice": ALICE, "bob": BOB, "carol": CAROL}[role],
        "authority_fingerprint": authority,
        "successor_fingerprint": BOB if role == "alice" else None,
        "authorized_peers": {"alice_created": 1, "bob_joined": 2}.get(stage, 3),
        "minecraft_version": "26.1.2",
        "fabric_loader_version": "0.19.3",
        "java_runtime_version": "25.0.1" if role == ("alice" if authority == ALICE else "bob") else None,
        "snapshot_number": snapshot_number,
        "snapshot_epoch": epoch,
        "snapshot_hash": ("4" if after_withdrawal else "1" if authority == ALICE else "2") * 64,
        "canonical_head_sha256": ("4" if after_withdrawal else "1" if authority == ALICE else "2") * 64,
        "state_root": "3" * 64,
        "snapshot_verify_passed": True,
        "canonical": stage != "alice_created",
        "safety_level": "SoloUnreplicated" if stage == "alice_created" else "Canonical",
        "epoch": epoch,
        "fencing_token": epoch,
        "phase": "ready", "runtime_ready": role == ("alice" if authority == ALICE else "bob"),
        "host_readiness_state": "safe" if role == "alice" else "unknown",
        "safe_to_shutdown": role == "alice",
        "desktop_process_observed": True,
        "minecraft_client_process_observed": True,
        "minecraft_server_process_observed": role == ("alice" if authority == ALICE else "bob"),
        "world_server_process_count": 1 if role == ("alice" if authority == ALICE else "bob") else 0,
        "hosting_consent": {
            "available": True, "enabled": role != "carol" and not withdrawn_bob,
            "heap_mib": 0 if withdrawn_bob else {"alice": 2048, "bob": 4096, "carol": 0}[role],
            "revision": 124 if withdrawn_bob else 123,
            "world_bound": True, "identity_bound": True,
        },
        "minecraft_server_heap_mib": (
            {"alice": 2048, "bob": 4096}.get(role)
            if role == ("alice" if authority == ALICE else "bob") else None
        ),
        "connectivity_diagnostics": {
            "available": True,
            "state": "relay_connected" if stage == "transport_relay" else "direct_reachable",
            "direct_connectivity": stage != "transport_relay",
            "relay_connectivity": stage == "transport_relay",
            "hole_punch": "idle",
        },
        "game_route_status": route,
    }


def fixtures(directory):
    c = config()
    gate.save(directory / "preflight.json", {
        "commit": COMMIT, "package_sha256": SHA,
        "observed_utc": "2026-11-08T00:00:00+00:00",
        "nodes": {
            role: installation(role) for role in gate.ROLES
        },
    })
    for index, (stage, roles) in enumerate(gate.STAGES.items(), 1):
        gate.save(directory / (stage + ".json"), {
            "stage": stage, "commit": COMMIT, "package_sha256": SHA,
            "observed_utc": f"2026-11-08T00:{index:02}:00+00:00",
            "nodes": {role: node(role, stage) for role in roles},
        })
    gate.save(directory / "crash.json", {
        "commit": COMMIT,
        "observed_utc": "2026-11-08T00:07:30+00:00",
        "receipt": {"signal": "SIGKILL", "process_gone": True, "role": "alice",
                    "crashed_components": ["desktop", "daemon", "server"]},
    })
    return c


class TestFailClosed(unittest.TestCase):
    def test_pinned_payload_is_required_at_preflight_and_offline_verification(self):
        for invalid in (None, {}, {"desktop": SHA}, {**EXECUTABLE_HASHES, "desktop": "invalid"}):
            with self.subTest(invalid=invalid), tempfile.TemporaryDirectory() as temp:
                out = Path(temp)
                c = fixtures(out)
                record = gate.load_json(out / "preflight.json")
                record["nodes"]["bob"]["installed_executable_sha256"] = invalid
                gate.save(out / "preflight.json", record)
                with self.assertRaisesRegex(gate.Blocked, "installed_payload_not_verified_bob"):
                    gate.verify(c, out)
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            probes = {role: installation(role) for role in gate.ROLES}
            probes["carol"]["installed_executable_sha256"]["swarmcraft-runtime"] = "b" * 64
            with patch.object(gate, "remote", side_effect=lambda c, role, operation: probes[role]):
                with self.assertRaisesRegex(gate.Blocked, "installed_executable_sha_mismatch_between_nodes"):
                    gate.preflight(c, out)

    def test_rejects_same_version_executable_substitution_between_field_stages(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            checkpoint = gate.load_json(out / "checkpoint.json")
            checkpoint["nodes"]["bob"]["installed_executable_sha256"]["swarmcraft-import"] = "b" * 64
            gate.save(out / "checkpoint.json", checkpoint)
            with self.assertRaisesRegex(gate.Blocked, "capture_installed_executables_changed_checkpoint_bob"):
                gate.verify(c, out)
            with patch.object(gate, "remote", side_effect=lambda c, role, operation, **kwargs:
                              checkpoint["nodes"][role]):
                with self.assertRaisesRegex(gate.Blocked, "capture_installed_executables_changed_checkpoint_bob"):
                    gate.capture(c, out, "checkpoint", "a" * 64, None)

    def test_observation_digest_binds_staged_records_and_crash(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            fixtures(out)
            before = gate.observations_sha256(out)
            self.assertRegex(before, r"^[0-9a-f]{64}$")
            record = gate.load_json(out / "bob_recovered.json")
            record["nodes"]["bob"]["fencing_token"] = 99
            gate.save(out / "bob_recovered.json", record)
            self.assertNotEqual(before, gate.observations_sha256(out))

    def test_unbound_review_is_blocked_before_human_signoff(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            review = {"commit": COMMIT, "package_sha256": SHA, "reviewer": "QA reviewer",
                      "evidence_url": "https://github.com/MousaXD/swarmcraft/actions/runs/1"}
            review_file = out / "review.json"
            gate.save(review_file, review)
            with self.assertRaisesRegex(gate.Blocked, "reviewed_stage_observations_changed_or_unbound"):
                gate.verify(c, out, review_file)

    def test_surviving_client_missing_after_crash_is_blocked(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            recovered = gate.load_json(out / "bob_recovered.json")
            recovered["nodes"]["carol"]["minecraft_client_process_observed"] = False
            gate.save(out / "bob_recovered.json", recovered)
            with self.assertRaisesRegex(gate.Blocked, "surviving_real_players_not_observed"):
                gate.verify(c, out)

    def test_rejects_machine_switch_after_valid_preflight(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            joined = gate.load_json(out / "bob_joined.json")
            joined["nodes"]["bob"]["machine_fingerprint"] = "host-alice"
            gate.save(out / "bob_joined.json", joined)
            with self.assertRaisesRegex(gate.Blocked, "capture_machine_changed_bob_joined_bob"):
                gate.verify(c, out)

    def test_rejects_identity_substitution_in_any_phase(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            joined = gate.load_json(out / "carol_joined.json")
            joined["nodes"]["carol"]["identity_fingerprint"] = "different-peer"
            gate.save(out / "carol_joined.json", joined)
            with self.assertRaisesRegex(gate.Blocked, "participant_identity_changed_carol_joined_carol"):
                gate.verify(c, out)

    def test_disallow_shell_target_injection(self):
        with tempfile.TemporaryDirectory() as temp:
            c = config()
            c["nodes"]["alice"]["ssh"] = "test;touch /tmp/injected"
            path = Path(temp) / "c.json"
            gate.save(path, c)
            with self.assertRaisesRegex(gate.Blocked, "invalid_ssh_target_alice"):
                gate.config(path)

    def test_disallow_ssh_option_as_destination(self):
        with tempfile.TemporaryDirectory() as temp:
            c = config()
            c["nodes"]["alice"]["ssh"] = "-oStrictHostKeyChecking=no"
            path = Path(temp) / "config.json"
            gate.save(path, c)
            with self.assertRaisesRegex(gate.Blocked, "invalid_ssh_target_alice"):
                gate.config(path)

    def test_disallow_missing_expected_commit(self):
        with tempfile.TemporaryDirectory() as temp:
            c = config()
            c["commit"] = ""
            path = Path(temp) / "c.json"
            gate.save(path, c)
            with self.assertRaisesRegex(gate.Blocked, "expected_commit_missing"):
                gate.config(path)

    def test_preflight_rejects_colocated_networks(self):
        with tempfile.TemporaryDirectory() as temp:
            c = config()
            with patch.object(gate, "remote", side_effect=lambda cfg, role, op: {
                "machine_fingerprint": role,
                "egress_fingerprint": "shared-nat",
                "package_sha256": SHA,
                "package_version": "0.5.0",
                "app_installed": True,
                "cli_installed": True,
                "all_required_sidecars_installed": True,
                "os": "linux",
            }):
                with self.assertRaisesRegex(gate.Blocked, "external_networks_not_independent"):
                    gate.preflight(c, Path(temp))

    def test_preflight_rejects_missing_sidecar(self):
        with tempfile.TemporaryDirectory() as temp:
            c = config()
            def probe(cfg, role, operation):
                return {
                    "machine_fingerprint": role,
                    "egress_fingerprint": role,
                    "package_sha256": SHA,
                    "package_version": "0.5.0",
                    "app_installed": True,
                    "cli_installed": True,
                    "all_required_sidecars_installed": role != "carol",
                    "os": "linux",
                }
            with patch.object(gate, "remote", side_effect=probe):
                with self.assertRaisesRegex(gate.Blocked, "installed_linux_package_required"):
                    gate.preflight(c, Path(temp))

    def test_signed_solo_bootstrap_is_not_canonical_quorum(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            self.assertFalse(gate.load_json(out / "alice_created.json")["nodes"]["alice"]["canonical"])
            with self.assertRaisesRegex(gate.Blocked, "independent_player_evidence_review_missing"):
                gate.verify(c, out)

    def test_rejects_out_of_order_observations(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_joined.json")
            record["observed_utc"] = "2026-11-07T12:00:00+00:00"
            gate.save(out / "bob_joined.json", record)
            with self.assertRaisesRegex(gate.Blocked, "stale_or_out_of_order_stage_bob_joined"):
                gate.verify(c, out)

    def test_rejects_conflicted_bootstrap(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "alice_created.json")
            record["nodes"]["alice"]["safety_level"] = "Conflict"
            gate.save(out / "alice_created.json", record)
            with self.assertRaisesRegex(gate.Blocked, "bootstrap_state_conflicted"):
                gate.verify(c, out)

    def test_synthetic_state_cannot_pass_without_real_player_review(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            with self.assertRaisesRegex(gate.Blocked, "independent_player_evidence_review_missing"):
                gate.verify(c, out)

    def test_rejects_stale_authority_after_recovery(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            recovered = gate.load_json(out / "alice_returned.json")
            recovered["nodes"]["alice"]["authority_fingerprint"] = ALICE
            gate.save(out / "alice_returned.json", recovered)
            with self.assertRaisesRegex(gate.Blocked, "stale_alice_or_split_brain"):
                gate.verify(c, out)

    def test_rejects_unverified_snapshot(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["carol"]["snapshot_verify_passed"] = False
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "unsigned_or_conflicted"):
                gate.verify(c, out)

    def test_rejects_alice_return_without_new_signed_bob_checkpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            returned = gate.load_json(out / "alice_returned.json")
            for peer in returned["nodes"].values():
                peer["snapshot_number"] = 3
            gate.save(out / "alice_returned.json", returned)
            with self.assertRaisesRegex(gate.Blocked, "recovered_bob_checkpoint_not_durable_or_replicated"):
                gate.verify(c, out)

    def test_rejects_return_with_old_epoch_snapshot(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            returned = gate.load_json(out / "alice_returned.json")
            for peer in returned["nodes"].values():
                peer["snapshot_epoch"] = 1
            gate.save(out / "alice_returned.json", returned)
            with self.assertRaisesRegex(gate.Blocked, "recovered_bob_checkpoint_not_durable_or_replicated"):
                gate.verify(c, out)

    def test_rejects_unavailable_replica_canonical_head_digest(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["carol"]["canonical_head_sha256"] = None
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "accepted_snapshot_digest_missing_checkpoint_carol"):
                gate.verify(c, out)

    def test_rejects_divergent_signed_canonical_head(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["carol"]["canonical_head_sha256"] = "9" * 64
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "checkpoint_not_replicated"):
                gate.verify(c, out)

    def test_allows_replica_without_migration_snapshot_hash_but_still_requires_review(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            for stage in ("bob_joined", "carol_joined", "checkpoint"):
                check = gate.load_json(out / (stage + ".json"))
                for role in check["nodes"]:
                    if role != "alice":
                        check["nodes"][role]["snapshot_hash"] = None
                gate.save(out / (stage + ".json"), check)
            with self.assertRaisesRegex(gate.Blocked, "independent_player_evidence_review_missing"):
                gate.verify(c, out)

    def test_rejects_inconsistent_fabric_version(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["carol"]["fabric_loader_version"] = "0.0.0"
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "canonical_runtime_version_mismatch_fabric_loader_version"):
                gate.verify(c, out)

    def test_rejects_missing_real_recovery_java_version(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "bob_recovered.json")
            check["nodes"]["bob"]["java_runtime_version"] = None
            gate.save(out / "bob_recovered.json", check)
            with self.assertRaisesRegex(gate.Blocked, "bob_java_runtime_version_missing"):
                gate.verify(c, out)

    def test_rejects_same_snapshot_but_divergent_epoch(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["bob"]["epoch"] += 1
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "checkpoint_generation_not_agreed"):
                gate.verify(c, out)

    def test_rejects_carol_temporary_host_during_network_outage(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "transport_disrupted.json")
            check["nodes"]["carol"]["minecraft_server_process_observed"] = True
            check["nodes"]["carol"]["world_server_process_count"] = 1
            gate.save(out / "transport_disrupted.json", check)
            with self.assertRaisesRegex(gate.Blocked, "carol_player_only_role_violated_transport_disrupted"):
                gate.verify(c, out)

    def test_rejects_unsafe_shutdown_state_despite_successor_claim(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["alice"]["host_readiness_state"] = "unknown"
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "bob_not_verified_successor_or_no_surviving_quorum"):
                gate.verify(c, out)

    def test_rejects_only_two_world_members(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["carol"]["authorized_peers"] = 2
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "signed_three_member_quorum_missing"):
                gate.verify(c, out)

    def test_rejects_configured_but_inactive_relay(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "transport_relay.json")
            for node in check["nodes"].values():
                node["connectivity_diagnostics"]["relay_connectivity"] = False
            gate.save(out / "transport_relay.json", check)
            with self.assertRaisesRegex(gate.Blocked, "active_relay_fallback_not_observed"):
                gate.verify(c, out)

    def test_rejects_missing_direct_path(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "transport_direct.json")
            for node in check["nodes"].values():
                node["connectivity_diagnostics"]["direct_connectivity"] = False
            gate.save(out / "transport_direct.json", check)
            with self.assertRaisesRegex(gate.Blocked, "real_direct_or_hole_punched_path_not_observed"):
                gate.verify(c, out)

    def test_rejects_only_java_crash(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "crash.json")
            record["receipt"]["crashed_components"] = ["server"]
            gate.save(out / "crash.json", record)
            with self.assertRaisesRegex(gate.Blocked, "alice_full_authority_process_crash_missing"):
                gate.verify(c, out)

    def test_rejects_bob_without_explicit_opt_in(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["bob"]["hosting_consent"]["enabled"] = False
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "alice_or_bob_host_opt_in_missing"):
                gate.verify(c, out)

    def test_rejects_carol_host_allocation(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["carol"]["hosting_consent"]["enabled"] = True
            check["nodes"]["carol"]["hosting_consent"]["heap_mib"] = 512
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "carol_player_only_role_violated_checkpoint"):
                gate.verify(c, out)

    def test_rejects_bob_java_without_configured_heap(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "bob_recovered.json")
            check["nodes"]["bob"]["minecraft_server_heap_mib"] = None
            gate.save(out / "bob_recovered.json", check)
            with self.assertRaisesRegex(gate.Blocked, "bob_real_java_heap_exceeds_or_ignores_consent"):
                gate.verify(c, out)

    def test_rejects_carol_host_on_return(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "alice_returned.json")
            check["nodes"]["carol"]["hosting_consent"]["enabled"] = True
            check["nodes"]["carol"]["hosting_consent"]["heap_mib"] = 1024
            gate.save(out / "alice_returned.json", check)
            with self.assertRaisesRegex(gate.Blocked, "carol_player_only_role_violated_alice_returned"):
                gate.verify(c, out)


    def test_rejects_missing_withdrawal_phase_instead_of_false_ready(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            (out / "bob_withdrawn.json").unlink()
            with self.assertRaisesRegex(gate.Blocked, "required_field_stage_missing_bob_withdrawn"):
                gate.verify(c, out)

    def test_rejects_bob_withdrawal_without_revoked_consent(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            record["nodes"]["bob"]["hosting_consent"]["enabled"] = True
            record["nodes"]["bob"]["hosting_consent"]["heap_mib"] = 4096
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "bob_withdrawal_not_persisted"):
                gate.verify(c, out)

    def test_rejects_bob_withdrawal_without_revision_advance(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            record["nodes"]["bob"]["hosting_consent"]["revision"] = 123
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "bob_withdrawal_not_persisted"):
                gate.verify(c, out)

    def test_rejects_withdrawal_before_valid_fenced_handoff(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            for peer in record["nodes"].values():
                peer["epoch"] = 2
                peer["fencing_token"] = 2
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "withdrawal_handoff_not_new_fenced_generation"):
                gate.verify(c, out)

    def test_rejects_missing_signed_handoff_generation(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            record["nodes"]["alice"]["epoch"] = None
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "withdrawal_handoff_generation_missing"):
                gate.verify(c, out)

    def test_rejects_withdrawn_bob_consent_unbound_from_identity(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            record["nodes"]["bob"]["hosting_consent"]["identity_bound"] = False
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "bob_withdrawal_not_persisted"):
                gate.verify(c, out)

    def test_rejects_bob_server_after_host_withdrawal(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            record["nodes"]["bob"]["minecraft_server_process_observed"] = True
            record["nodes"]["bob"]["world_server_process_count"] = 1
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "unconsented_runtime_or_missing_successor"):
                gate.verify(c, out)

    def test_rejects_carol_authority_after_denied_host_attempt(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "carol_denied.json")
            record["nodes"]["carol"]["authority_fingerprint"] = CAROL
            gate.save(out / "carol_denied.json", record)
            with self.assertRaisesRegex(gate.Blocked, "negative_case_canonical_authority_missing_carol_denied"):
                gate.verify(c, out)

    def test_rejects_carol_server_while_player_only_after_attempt(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "carol_denied.json")
            record["nodes"]["carol"]["minecraft_server_process_observed"] = True
            record["nodes"]["carol"]["world_server_process_count"] = 1
            gate.save(out / "carol_denied.json", record)
            with self.assertRaisesRegex(gate.Blocked, "carol_player_only_role_violated_carol_denied"):
                gate.verify(c, out)

    def test_rejects_bob_reconsent_between_negative_phases(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "carol_denied.json")
            record["nodes"]["bob"]["hosting_consent"]["revision"] = 125
            gate.save(out / "carol_denied.json", record)
            with self.assertRaisesRegex(gate.Blocked, "bob_withdrawal_not_persisted"):
                gate.verify(c, out)

    def test_rejects_unlisted_bob_world_jvm_after_withdrawal(self):
        # An omitted server PID must not be treated as proof of no JVM.
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "bob_withdrawn.json")
            record["nodes"]["bob"]["world_server_process_count"] = 1
            gate.save(out / "bob_withdrawn.json", record)
            with self.assertRaisesRegex(gate.Blocked, "world_server_process_inventory_disagrees_bob_withdrawn_bob"):
                gate.verify(c, out)

    def test_rejects_hidden_carol_world_jvm_with_no_supplied_pid(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "carol_denied.json")
            record["nodes"]["carol"]["world_server_process_count"] = 1
            gate.save(out / "carol_denied.json", record)
            with self.assertRaisesRegex(gate.Blocked, "world_server_process_inventory_disagrees_carol_denied_carol"):
                gate.verify(c, out)

    def test_rejects_unavailable_world_jvm_inventory(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            record = gate.load_json(out / "checkpoint.json")
            record["nodes"]["alice"]["world_server_process_count"] = None
            gate.save(out / "checkpoint.json", record)
            with self.assertRaisesRegex(gate.Blocked, "world_server_process_inventory_disagrees_checkpoint_alice"):
                gate.verify(c, out)

    def test_missing_negative_human_review_flags_block_ready(self):
        # Synthetic records are deliberately rejected before media inspection.
        # They cannot establish a genuine installed-app denial.
        for missing in ("real_minecraft_login_via_loopback_gateway",
                        "same_local_gateway_after_authority_handoff",
                        "bob_withdrawal_and_safe_handoff_observed",
                        "bob_rehost_attempt_denied_after_withdrawal",
                        "carol_player_only_host_denial_observed"):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as temp:
                out = Path(temp)
                c = fixtures(out)
                review = gate.load_json(gate.HERE / "review.example.json")
                review["commit"] = COMMIT
                review["package_sha256"] = SHA
                review["reviewer"] = "Independent QA tester"
                review["evidence_url"] = "https://github.com/MousaXD/swarmcraft/actions/runs/1"
                review["observations_sha256"] = gate.observations_sha256(out)
                for key, value in review.items():
                    if type(value) is bool:
                        review[key] = True
                review[missing] = False
                reviewed = out / "review.json"
                gate.save(reviewed, review)
                with self.assertRaisesRegex(gate.Blocked, "real_player_or_network_review_incomplete"):
                    gate.verify(c, out, reviewed)

    def test_rejects_real_client_not_observed(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            check = gate.load_json(out / "checkpoint.json")
            check["nodes"]["bob"]["minecraft_client_process_observed"] = False
            gate.save(out / "checkpoint.json", check)
            with self.assertRaisesRegex(gate.Blocked, "installed_gui_or_real_client_not_observed"):
                gate.verify(c, out)

    def test_rejects_successor_without_authenticated_game_route(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            recovered = gate.load_json(out / "bob_recovered.json")
            recovered["nodes"]["bob"]["game_route_status"] = {"verified": False}
            gate.save(out / "bob_recovered.json", recovered)
            with self.assertRaisesRegex(gate.Blocked, "authenticated_game_route_missing_bob_recovered_bob"):
                gate.verify(c, out)

    def test_rejects_route_claim_with_old_authority_generation(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            recovered = gate.load_json(out / "bob_recovered.json")
            recovered["nodes"]["bob"]["game_route_status"]["fencing_token"] = 1
            gate.save(out / "bob_recovered.json", recovered)
            with self.assertRaisesRegex(gate.Blocked, "game_route_wrong_world_or_fence_bob_recovered_bob"):
                gate.verify(c, out)

    def test_rejects_host_route_pointing_at_obsolete_signed_checkpoint(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            checkpoint = gate.load_json(out / "checkpoint.json")
            checkpoint["nodes"]["alice"]["game_route_status"]["snapshot_hash"] = "8" * 64
            gate.save(out / "checkpoint.json", checkpoint)
            with self.assertRaisesRegex(gate.Blocked, "game_route_not_current_host_snapshot_checkpoint_alice"):
                gate.verify(c, out)

    def test_rejects_host_route_if_authoritative_checkpoint_hash_is_missing(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            recovered = gate.load_json(out / "bob_recovered.json")
            recovered["nodes"]["bob"]["snapshot_hash"] = None
            gate.save(out / "bob_recovered.json", recovered)
            with self.assertRaisesRegex(gate.Blocked, "game_route_not_current_host_snapshot_bob_recovered_bob"):
                gate.verify(c, out)

    def test_rejects_local_gateway_changed_after_host_transfer(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            returned = gate.load_json(out / "alice_returned.json")
            returned["nodes"]["carol"]["game_route_status"]["local_gateway"] = "127.0.0.1:29099"
            gate.save(out / "alice_returned.json", returned)
            with self.assertRaisesRegex(gate.Blocked, "local_gateway_changed_after_host_transfer_carol"):
                gate.verify(c, out)

    def test_rejects_game_route_surviving_old_host_crash(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            crashed = gate.load_json(out / "alice_crashed.json")
            # A plausible old Alice route with unchanged fence must fail,
            # even if someone re-labels it as fresh at crash-capture time.
            old = node("bob", "checkpoint")["game_route_status"]
            old["proof_observed_unix_ms"] += 10_000
            crashed["nodes"]["bob"]["game_route_status"] = old
            gate.save(out / "alice_crashed.json", crashed)
            with self.assertRaisesRegex(gate.Blocked, "stale_game_route_survived_old_host_crash_bob"):
                gate.verify(c, out)

    def test_allows_fast_newly_fenced_recovery_before_crash_probe(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            crashed = gate.load_json(out / "alice_crashed.json")
            for role in gate.ROLES[1:]:
                # Fast legitimate recovery may be observed before the
                # intermediate blocked state, with no stale Alice route.
                crashed["nodes"][role]["game_route_status"] = (
                    node(role, "bob_recovered")["game_route_status"]
                )
            gate.save(out / "alice_crashed.json", crashed)
            with self.assertRaisesRegex(gate.Blocked, "independent_player_evidence_review_missing"):
                gate.verify(c, out)

    def test_rejects_replayed_route_observation_after_reconnect(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            returned = gate.load_json(out / "alice_returned.json")
            returned["nodes"]["alice"]["game_route_status"]["proof_observed_unix_ms"] = (
                node("alice", "checkpoint")["game_route_status"]["proof_observed_unix_ms"]
            )
            gate.save(out / "alice_returned.json", returned)
            with self.assertRaisesRegex(gate.Blocked, "game_route_probe_replayed_alice_returned_alice"):
                gate.verify(c, out)

    def test_rejects_route_probe_from_an_old_unrelated_field_run(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            checkpoint = gate.load_json(out / "checkpoint.json")
            checkpoint["nodes"]["alice"]["game_route_status"]["proof_observed_unix_ms"] = 1_000_000
            gate.save(out / "checkpoint.json", checkpoint)
            with self.assertRaisesRegex(gate.Blocked, "game_route_probe_outside_stage_window_checkpoint_alice"):
                gate.verify(c, out)

    def test_rejects_future_route_probe_timestamp(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp)
            c = fixtures(out)
            recovered = gate.load_json(out / "bob_recovered.json")
            observed = datetime.fromisoformat(recovered["observed_utc"])
            recovered["nodes"]["bob"]["game_route_status"]["proof_observed_unix_ms"] = (
                int(observed.timestamp() * 1000) + 30_000
            )
            gate.save(out / "bob_recovered.json", recovered)
            with self.assertRaisesRegex(gate.Blocked, "game_route_probe_outside_stage_window_bob_recovered_bob"):
                gate.verify(c, out)


if __name__ == "__main__":
    unittest.main()
