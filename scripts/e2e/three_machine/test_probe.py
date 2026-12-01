#!/usr/bin/env python3
"""Diagnostic redaction regression tests; no live network or simulated certification."""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import node


class TestCanonicalCliIdentifiers(unittest.TestCase):
    WORLD = "ab" * 32
    PEER = "cd" * 32

    def test_cli_display_world_prefix_is_normalized(self):
        self.assertEqual(node.canonical_world_id("scworld:" + self.WORLD), self.WORLD)
        self.assertEqual(node.canonical_world_id(self.WORLD.upper()), self.WORLD)
        for bad in ("scpeer:" + self.WORLD, "scworld:../world", "scworld:" + "a" * 63, None, ""):
            self.assertIsNone(node.canonical_world_id(bad))

    def test_backend_peer_id_is_validated_and_canonical(self):
        self.assertEqual(node.canonical_peer_id("scpeer:" + self.PEER), "scpeer:" + self.PEER)
        self.assertEqual(node.canonical_peer_id(self.PEER.upper()), "scpeer:" + self.PEER)
        for bad in ("scworld:" + self.PEER, "secret", "", None):
            self.assertIsNone(node.canonical_peer_id(bad))


class TestVerifiedGameRouteProbe(unittest.TestCase):
    WORLD = "ab" * 32
    PEER = "cd" * 32
    SALT = "ef" * 32
    NOW = 2_000_000

    def report(self):
        return {
            "world_id": "scworld:" + self.WORLD,
            "state": "verified",
            "quorum_verified": True, "hosting_consent_verified": True,
            "server_ready": True, "route_verified": True,
            "authority_peer_id": "scpeer:" + self.PEER,
            "local_gateway": "127.0.0.1:25570",
            "epoch": 3, "fencing_token": 4,
            "snapshot_hash": "1" * 64,
            "verified_at_unix_ms": self.NOW - 100,
            "valid_until_unix_ms": self.NOW + 4000,
        }

    def probe(self, report, code=0):
        from types import SimpleNamespace
        response = SimpleNamespace(returncode=code, stdout=json.dumps(report), stderr="private error")
        with patch.object(node, "run", return_value=response) as runner:
            result = node.verified_game_route("/usr/bin/swarmcraft", "/tmp/profile", self.WORLD,
                                              self.SALT, now_ms=self.NOW)
            runner.assert_called_once_with([
                "/usr/bin/swarmcraft", "--data-dir", "/tmp/profile", "world", "game-route-status",
                "scworld:" + self.WORLD, "--json"
            ], timeout=8)
            return result

    def test_fresh_native_proof_redacts_identity_and_requires_loopback(self):
        result = self.probe(self.report())
        self.assertTrue(result["verified"])
        self.assertEqual(result["local_gateway"], "127.0.0.1:25570")
        self.assertEqual(result["authority_fingerprint"], node.fp(self.SALT, "scpeer:" + self.PEER))
        self.assertNotIn(self.PEER, json.dumps(result))

    def test_wrong_world_stale_private_or_incomplete_proof_fails_closed(self):
        replacements = (
            ("world_id", "scworld:" + "aa" * 32),
            ("state", "ready"),
            ("quorum_verified", False),
            ("hosting_consent_verified", False),
            ("server_ready", False),
            ("route_verified", False),
            ("authority_peer_id", "not-a-peer-id"),
            ("local_gateway", "192.168.1.2:25565"),
            ("local_gateway", "127.0.0.1:65536"),
            ("epoch", True),
            ("snapshot_hash", "bad"),
            ("verified_at_unix_ms", self.NOW - 6000),
            ("valid_until_unix_ms", self.NOW - 1),
        )
        for field, value in replacements:
            with self.subTest(field=field, value=value):
                self.assertEqual(self.probe({**self.report(), field: value}), {"verified": False})
        self.assertEqual(self.probe(self.report(), code=1), {"verified": False})


class TestSanitizedDiagnostics(unittest.TestCase):
    def test_does_not_publish_addresses_tokens_or_error_details(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "connectivity-diagnostics-v1.json"
            secret = "SCINVITE-SENSITIVE-SECRET"
            path.write_text(json.dumps({
                "state": "relay_connected",
                "nat_status": "private",
                "direct_connectivity": False,
                "relay_connectivity": True,
                "hole_punch": {"failed": secret},
                "selected_relay": "/ip4/203.0.113.10/tcp/4001/p2p/SENSITIVE",
                "observed_public_address": "203.0.113.20",
                "last_failure": secret,
                "recent_failures": [{"detail": secret, "address": "203.0.113.20"}],
                "ipv4_available": True,
                "ipv6_available": False,
            }))
            summary = node.connectivity_summary(temp)
            self.assertEqual(summary["state"], "relay_connected")
            self.assertEqual(summary["hole_punch"], "failed")
            redacted = json.dumps(summary)
            for forbidden in (secret, "203.0.113", "/p2p/", "last_failure"):
                self.assertNotIn(forbidden, redacted)

    def test_missing_diagnostics_is_unavailable_not_fake_direct(self):
        with tempfile.TemporaryDirectory() as temp:
            self.assertEqual(node.connectivity_summary(temp), {"available": False})


class TestRealCliCaptureContract(unittest.TestCase):
    WORLD = "ab" * 32
    PEER = "cd" * 32

    def test_real_prefixed_world_identity_and_backend_status_capture(self):
        from types import SimpleNamespace

        def completed(text):
            return SimpleNamespace(returncode=0, stdout=text, stderr="")

        status = (
            "World: Test\n"
            f"World ID: scworld:{self.WORLD}\n"
            "Minecraft: 1.21.4\n"
            "Fabric loader: 0.16.13\n"
            "Authorized peers: 3\n"
            "Safety: Canonical\n"
            "Latest snapshot: 8\n"
            "Epoch: 2\n"
            f"State root: {'11' * 32}\n"
        )
        identity = f"Peer ID: scpeer:{self.PEER}\nPublic key: 0000\n"
        migration = json.dumps({
            "world_id": "scworld:" + self.WORLD,
            "authority_peer_id": "scpeer:" + self.PEER,
            "epoch": 2, "fencing_token": 4, "snapshot_hash": "22" * 32,
            "phase": "Ready", "runtime_ready": True,
        })
        readiness = json.dumps({
            "world_id": "scworld:" + self.WORLD,
            "successor_peer_id": None, "state": "safe",
            "safe_to_shutdown": True,
        })
        args = type("CaptureArgs", (), {
            "world": self.WORLD, "data_dir": "/tmp", "cli": "/bin/true",
            "binary": "/bin/true", "salt": "33" * 32,
            "desktop_pid": 123, "server_pid": 124, "client_pid": 125,
        })()
        outputs = list(map(completed, (status, identity, "OK snapshot #8\n",
                                       migration, readiness)))
        outputs.append(SimpleNamespace(returncode=1, stdout="", stderr="route unavailable"))
        with patch.object(node, "installed_executables", return_value={"swarmcraft": Path("/bin/true")}), patch.object(
                node, "executable_digests", return_value={"swarmcraft": "55" * 32}), patch.object(
                node, "run", side_effect=outputs), patch.object(
                node, "world_server_inventory", return_value=[124]):
            with patch.object(node, "canonical_head_digest", return_value="44" * 32):
                with patch.object(node, "hosting_consent", return_value={"available": True}):
                    with patch.object(node, "isolated_process", return_value=True):
                        with patch.object(node, "fabric_client_process", return_value=True):
                            with patch.object(node, "runtime_heap_mib", return_value=4096):
                                with patch.object(node, "java_runtime_version", return_value="25.0.1"):
                                    with patch.object(node, "log_digests", return_value=[]):
                                        with patch.object(node, "connectivity_summary",
                                                          return_value={"available": False}):
                                            report = node.capture(args)
        self.assertEqual(report["minecraft_version"], "1.21.4")
        self.assertEqual(report["fabric_loader_version"], "0.16.13")
        self.assertTrue(report["snapshot_verify_passed"])
        self.assertEqual(report["canonical_head_sha256"], "44" * 32)
        self.assertEqual(report["authorized_peers"], 3)
        self.assertEqual(report["identity_fingerprint"], node.fp(args.salt, "scpeer:" + self.PEER))
        self.assertEqual(report["world_fingerprint"], node.fp(args.salt, self.WORLD))
        self.assertTrue(report["minecraft_client_process_observed"])
        self.assertEqual(report["game_route_status"], {"verified": False})
        self.assertEqual(report["installed_executable_sha256"], {"swarmcraft": "55" * 32})


class TestWorldBoundJvmInventory(unittest.TestCase):
    WORLD = "ab" * 32

    def test_uppercase_world_id_is_canonical_before_jvm_inventory(self):
        with tempfile.TemporaryDirectory() as temp:
            args = type("CaptureArgs", (), {"world": self.WORLD.upper(), "data_dir": temp})()
            # Stop at the inventory preflight without running CLI or Minecraft.
            # Every runtime path, identity fingerprint and observation must use
            # the same normalized world ID regardless of GUI input casing.
            with patch.object(Path, "read_text", return_value="fake-machine-id"), patch.object(
                    node, "world_server_inventory", return_value=None) as inventory:
                with self.assertRaises(SystemExit) as failed:
                    node.capture(args)
            self.assertEqual(failed.exception.code, 2)
            self.assertEqual(args.world, self.WORLD)
            inventory.assert_called_once_with(str(Path(temp).resolve()), self.WORLD)

    def test_server_inventory_must_remain_stable_across_capture(self):
        self.assertTrue(node.stable_world_server_inventory([], []))
        self.assertTrue(node.stable_world_server_inventory([111, 222], [222, 111]))
        for before, after in (
            ([111], []),
            ([], [111]),
            ([111], [112]),
            ([111], None),
            (None, [111]),
            ([111], [111, 111]),
            ([111], [True]),
        ):
            with self.subTest(before=before, after=after):
                self.assertFalse(node.stable_world_server_inventory(before, after))

    def test_detects_unlisted_server_jvm_even_with_no_operator_pid(self):
        # Synthetic /proc fixture tests only the read-only inventory. It is
        # NOT a stand-in for real three-machine Minecraft certification.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "data"
            world_runtime = root / "runtime" / self.WORLD
            world_runtime.mkdir(parents=True)
            other_runtime = root / "runtime" / ("cd" * 32)
            other_runtime.mkdir()
            fake_java = Path(temp) / "java"
            fake_java.write_bytes(b"test-java")
            proc = Path(temp) / "proc"
            proc.mkdir()
            for pid, cwd in (("123", world_runtime), ("124", other_runtime)):
                process = proc / pid
                process.mkdir()
                (process / "exe").symlink_to(fake_java)
                (process / "cwd").symlink_to(cwd)
            self.assertEqual(node.world_server_inventory(root, self.WORLD, proc), [123])

    def test_proven_exited_zombie_does_not_block_world_inventory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "data"
            proc = Path(temp) / "proc"
            zombie = proc / "123"
            zombie.mkdir(parents=True)
            (zombie / "stat").write_text("123 (java test) Z 1 1 1 0 0\n")
            # No exe symlink is normal for an exited zombie; this process
            # cannot hold a server socket or regain authority.
            self.assertEqual(node.world_server_inventory(root, self.WORLD, proc), [])

    def test_unknown_live_process_without_executable_blocks_inventory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "data"
            proc = Path(temp) / "proc"
            process = proc / "123"
            process.mkdir(parents=True)
            (process / "stat").write_text("123 (java test) S 1 1 1 0 0\n")
            self.assertIsNone(node.world_server_inventory(root, self.WORLD, proc))

    def test_unreadable_java_workdir_is_not_silent_zero(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "data"
            fake_java = Path(temp) / "java"
            fake_java.write_bytes(b"test-java")
            proc = Path(temp) / "proc"
            process = proc / "123"
            process.mkdir(parents=True)
            (process / "exe").symlink_to(fake_java)
            # Missing /proc/PID/cwd while the same-user PID is present must
            # block an assertion that the world has no server JVM.
            self.assertIsNone(node.world_server_inventory(root, self.WORLD, proc))


class TestDebianPackageMetadata(unittest.TestCase):
    def test_extracts_exact_bare_package_and_version_fields(self):
        from types import SimpleNamespace
        outputs = [
            SimpleNamespace(returncode=0, stdout="swarmcraft-desktop\n"),
            SimpleNamespace(returncode=0, stdout="0.5.0-1\n"),
        ]
        with patch.object(node, "run", side_effect=outputs) as runner:
            metadata = node.deb_package_metadata(Path("/tmp/candidate.deb"))
        self.assertEqual(metadata, ("swarmcraft-desktop", "0.5.0-1"))
        self.assertEqual(runner.call_count, 2)
        self.assertEqual(runner.call_args_list[0].args[0],
                         ["dpkg-deb", "-f", "/tmp/candidate.deb", "Package"])
        self.assertEqual(runner.call_args_list[1].args[0],
                         ["dpkg-deb", "-f", "/tmp/candidate.deb", "Version"])

    def test_rejects_labeled_multifield_and_injected_control_metadata(self):
        from types import SimpleNamespace
        examples = [
            ("Package: swarmcraft-desktop\n", "Version: 0.5.0\n"),
            ("swarmcraft-desktop\nInjected: value\n", "0.5.0\n"),
            ("swarmcraft-desktop", "0.5.0\nVersion: other"),
            ("../path", "0.5.0"),
            ("swarmcraft-desktop", "0.5.0;id"),
        ]
        for pkg, version in examples:
            with patch.object(node, "run", side_effect=[
                SimpleNamespace(returncode=0, stdout=pkg),
                SimpleNamespace(returncode=0, stdout=version),
            ]):
                self.assertIsNone(node.deb_package_metadata(Path("/tmp/candidate.deb")))


class TestInstalledPackageIntegrity(unittest.TestCase):
    def test_accepts_clean_dpkg_verification_only(self):
        from types import SimpleNamespace
        with patch.object(node, "run", return_value=SimpleNamespace(
                returncode=0, stdout="", stderr="")) as runner:
            self.assertTrue(node.installed_package_integrity("swarmcraft-desktop"))
        runner.assert_called_once_with(["dpkg", "--verify", "swarmcraft-desktop"], timeout=60)

    def test_refuses_changed_missing_or_warning_package_files(self):
        from types import SimpleNamespace
        for returncode, stdout, stderr in (
            (1, "", ""),
            (0, "??5?????? /usr/bin/swarmcraft-desktop\\n", ""),
            (0, "", "dpkg: warning: unverifiable files\\n"),
        ):
            with self.subTest(returncode=returncode, stdout=stdout, stderr=stderr):
                with patch.object(node, "run", return_value=SimpleNamespace(
                        returncode=returncode, stdout=stdout, stderr=stderr)):
                    self.assertFalse(node.installed_package_integrity("swarmcraft-desktop"))


@unittest.skipUnless(shutil.which("dpkg-deb") and shutil.which("timeout"), "Debian archive tools required")
class TestPinnedExecutablePayload(unittest.TestCase):
    """Build inert, uninstalled packages; no real package database changes."""
    def fixture(self, root, changed=None, missing=None, alias=None):
        installed = root / "installed"
        installed.mkdir(exist_ok=True)
        binary, cli = installed / "swarmcraft-desktop", installed / "swarmcraft"
        names = ("swarmcraft-desktop", "swarmcraft", "swarmcraft-host", "swarmcraft-runtime", "swarmcraft-import")
        staging = root / "archive"
        staging.mkdir(exist_ok=True)
        control = staging / "DEBIAN"
        control.mkdir(exist_ok=True)
        # The fixture remains inside a private temporary root, but dpkg-deb
        # requires conventional control-directory permissions.
        control.chmod(0o755)
        (control / "control").write_text(
            "Package: swarm-craft\nVersion: 0.5.1\nArchitecture: amd64\n"
            "Maintainer: QA Fixture <qa@example.invalid>\nDescription: inert archive fixture\n")
        member_dir = staging / installed.as_posix().lstrip("/")
        member_dir.mkdir(parents=True, exist_ok=True)
        for name in names:
            path = installed / name
            path.write_bytes(("inert " + name).encode())
            path.chmod(0o755)
            member = member_dir / name
            if name == missing:
                continue
            if name == alias:
                member.symlink_to("swarmcraft")
            else:
                member.write_bytes(path.read_bytes() + (b" different build" if name == changed else b""))
                member.chmod(0o755)
        deb = root / "candidate.deb"
        subprocess.run(["dpkg-deb", "--build", "--root-owner-group", str(staging), str(deb)],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=20)
        return deb, node.installed_executables(binary, cli)

    def preflight(self, deb, paths, profile):
        from types import SimpleNamespace
        args = SimpleNamespace(package=str(deb), binary=str(paths["desktop"]),
                               cli=str(paths["swarmcraft"]), data_dir=str(profile), salt="ab" * 32)
        original = node.run

        def package_db(argv, timeout=15):
            if argv[0] == "dpkg-deb":
                return original(argv, timeout)
            if argv[0] == "dpkg":
                return SimpleNamespace(returncode=0, stdout="", stderr="")
            if argv[1] == "-W":
                return SimpleNamespace(returncode=0, stdout="install ok installed 0.5.1", stderr="")
            if argv[1] == "-S":
                return SimpleNamespace(returncode=0, stdout="swarm-craft: " + argv[-1], stderr="")
            if argv[1] == "-L":
                return SimpleNamespace(returncode=0, stdout="\n".join(map(str, paths.values())), stderr="")
            raise AssertionError("unexpected package query")

        from io import BytesIO
        with patch.object(node, "run", side_effect=package_db), patch.object(
                node.urllib.request, "urlopen", return_value=BytesIO(b"203.0.113.1")) as network:
            try:
                return node.preflight(args)
            except SystemExit:
                network.assert_not_called()
                raise

    def test_real_archive_pins_all_five_installed_executable_bytes(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            deb, paths = self.fixture(root)
            self.assertEqual(node.deb_executable_digests(deb, paths), node.executable_digests(paths))
            report = self.preflight(deb, paths, root / "profile")
            self.assertIs(report["package_payload_verified"], True)
            self.assertEqual(report["installed_executable_sha256"], node.executable_digests(paths))
            self.assertEqual(report["package_sha256"], node.digest(deb))

    def test_same_version_different_build_fails_despite_clean_package_database(self):
        for changed in ("swarmcraft-desktop", "swarmcraft", "swarmcraft-host", "swarmcraft-runtime", "swarmcraft-import"):
            with self.subTest(changed=changed), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                deb, paths = self.fixture(root, changed=changed)
                with self.assertRaises(SystemExit):
                    self.preflight(deb, paths, root / "profile")

    def test_missing_or_symlink_archive_member_is_rejected(self):
        for kwargs in ({"missing": "swarmcraft-import"}, {"alias": "swarmcraft-runtime"}):
            with self.subTest(kwargs=kwargs), tempfile.TemporaryDirectory() as temp:
                deb, paths = self.fixture(Path(temp), **kwargs)
                with self.assertRaises(SystemExit):
                    node.deb_executable_digests(deb, paths)

    def test_prefix_named_or_symlink_sidecar_does_not_satisfy_installed_paths(self):
        with tempfile.TemporaryDirectory() as temp:
            _, paths = self.fixture(Path(temp))
            target = paths["swarmcraft-host"]
            target.rename(target.with_name(target.name + "-other"))
            with self.assertRaises(SystemExit):
                node.installed_executables(paths["desktop"], paths["swarmcraft"])
            target.symlink_to(target.with_name(target.name + "-other"))
            with self.assertRaises(SystemExit):
                node.installed_executables(paths["desktop"], paths["swarmcraft"])


class TestFabricClientProvenance(unittest.TestCase):
    def test_exact_fabric_knot_client_requires_real_java_executable(self):
        cmd = (b"/usr/bin/java\0-cp\0minecraft.jar:fabric-loader-0.19.3.jar\0"
               b"net.fabricmc.loader.impl.launch.knot.KnotClient\0--gameDir\0/test\0")
        with patch.object(Path, "read_bytes", return_value=cmd):
            with patch.object(Path, "resolve", return_value=Path("/usr/lib/jvm/bin/java")):
                self.assertTrue(node.fabric_client_process(123, 456))
                self.assertFalse(node.fabric_client_process(123, 123))
            with patch.object(Path, "resolve", return_value=Path("/usr/bin/sleep")):
                self.assertFalse(node.fabric_client_process(123, 456))

    def test_vanilla_server_or_spoofed_minecraft_process_is_not_client(self):
        commands = (
            b"sleep\0minecraft-knotclient\0",
            b"/usr/bin/java\0-jar\0fabric-server.jar\0",
            b"/usr/bin/java\0-cp\0fabric-loader.jar\0java.lang.Main\0",
        )
        with patch.object(Path, "resolve", return_value=Path("/opt/java/bin/java")):
            for cmd in commands:
                with patch.object(Path, "read_bytes", return_value=cmd):
                    self.assertFalse(node.fabric_client_process(123, 456))

    def test_known_fabric_prism_entrypoint_requires_loader_classpath(self):
        with patch.object(Path, "resolve", return_value=Path("/usr/bin/java")):
            command = (b"java\0-cp\0fabric-loader-0.19.3.jar:minecraft.jar\0"
                       b"org.prismlauncher.EntryPoint\0")
            with patch.object(Path, "read_bytes", return_value=command):
                self.assertTrue(node.fabric_client_process(127))
            command = b"java\0-cp\0vanilla.jar\0org.prismlauncher.EntryPoint\0"
            with patch.object(Path, "read_bytes", return_value=command):
                self.assertFalse(node.fabric_client_process(127))

    def test_missing_or_invalid_client_pid_fails_closed(self):
        for pid in (None, 0, 1, True, "123"):
            self.assertFalse(node.fabric_client_process(pid))


class TestCanonicalSnapshotHeadEvidence(unittest.TestCase):
    WORLD = "ab" * 32

    def test_reads_exact_swarm_storage_canonical_head_bytes(self):
        import hashlib
        with tempfile.TemporaryDirectory() as temp:
            head = (Path(temp) / "worlds" / self.WORLD / "metadata" /
                    "canonical-snapshot-head.postcard")
            head.parent.mkdir(parents=True)
            actual = b"\\x01" * 80
            head.write_bytes(actual)
            self.assertEqual(node.canonical_head_digest(temp, self.WORLD),
                             hashlib.sha256(actual).hexdigest())
            head.write_bytes(b"")
            self.assertIsNone(node.canonical_head_digest(temp, self.WORLD))
            head.write_bytes(b"a" * 20000)
            self.assertIsNone(node.canonical_head_digest(temp, self.WORLD))

    def test_canonical_head_symlink_is_never_accepted(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            head = root / "worlds" / self.WORLD / "metadata" / "canonical-snapshot-head.postcard"
            head.parent.mkdir(parents=True)
            secret = root / "outside.postcard"
            secret.write_bytes(b"b" * 80)
            head.symlink_to(secret)
            self.assertIsNone(node.canonical_head_digest(temp, self.WORLD))


    def test_parent_directory_symlinks_are_not_canonical_heads(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            outside = root / "outside"
            outside.mkdir()
            head = outside / "canonical-snapshot-head.postcard"
            head.write_bytes(b"r" * 80)
            worlds = root / "worlds"
            worlds.mkdir()
            (worlds / self.WORLD).symlink_to(outside, target_is_directory=True)
            self.assertIsNone(node.canonical_head_digest(root, self.WORLD))
            (worlds / self.WORLD).unlink()
            (worlds / self.WORLD).mkdir()
            (worlds / self.WORLD / "metadata").symlink_to(outside, target_is_directory=True)
            self.assertIsNone(node.canonical_head_digest(root, self.WORLD))

    def test_nonregular_and_out_of_scope_canonical_head_rejected(self):
        import os
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            folder = root / "worlds" / self.WORLD / "metadata"
            folder.mkdir(parents=True)
            head = folder / "canonical-snapshot-head.postcard"
            self.assertIsNone(node.canonical_head_digest(root, "../other"))
            os.mkfifo(head)
            self.assertIsNone(node.canonical_head_digest(root, self.WORLD))
            head.unlink()
            outside = root / "outside.postcard"
            outside.write_bytes(b"r" * 80)
            os.link(outside, head)
            self.assertIsNone(node.canonical_head_digest(root, self.WORLD))


class TestRealHostBudgetEvidence(unittest.TestCase):
    WORLD = "ab" * 32
    PEER = "scpeer:" + "cd" * 32

    def test_local_opt_in_record_binds_world_and_device(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "control" / self.WORLD / "hosting-consent.json"
            path.parent.mkdir(parents=True)
            record = {
                "schema_version": 1, "world_id": list(bytes.fromhex(self.WORLD)),
                "peer_id": list(bytes.fromhex(self.PEER.removeprefix("scpeer:"))),
                "enabled": True, "heap_mib": 4096, "revision": 123,
            }
            path.write_text(json.dumps(record))
            data = node.hosting_consent(temp, self.WORLD, self.PEER)
            self.assertTrue(data["available"])
            self.assertTrue(data["identity_bound"])
            self.assertEqual(data["heap_mib"], 4096)
            self.assertFalse(node.hosting_consent(temp, self.WORLD, "scpeer:" + "ef" * 32)["available"])

    def test_zero_budget_is_player_only(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "control" / self.WORLD / "hosting-consent.json"
            path.parent.mkdir(parents=True)
            record = {
                "schema_version": 1, "world_id": list(bytes.fromhex(self.WORLD)),
                "peer_id": list(bytes.fromhex(self.PEER.removeprefix("scpeer:"))),
                "enabled": False, "heap_mib": 0, "revision": 123,
            }
            path.write_text(json.dumps(record))
            data = node.hosting_consent(temp, self.WORLD, self.PEER)
            self.assertEqual(data["heap_mib"], 0)
            self.assertFalse(data["enabled"])
            record["enabled"] = True
            path.write_text(json.dumps(record))
            self.assertFalse(node.hosting_consent(temp, self.WORLD, self.PEER)["available"])

    def test_version_values_are_bounded_and_cannot_contain_private_paths(self):
        self.assertEqual(node.safe_version("25.0.5+8"), "25.0.5+8")
        self.assertEqual(node.safe_version("0.19.3"), "0.19.3")
        for text in ("25\\\\secret", "../../secrets", "25;cat /etc/passwd", "", None):
            self.assertIsNone(node.safe_version(text))

    def test_java_version_comes_from_actual_process_executable(self):
        from types import SimpleNamespace
        with patch.object(node, "isolated_process", return_value=True):
            with patch.object(Path, "resolve", return_value=Path("/usr/lib/jvm/java")):
                with patch.object(node, "run", return_value=SimpleNamespace(
                    returncode=0, stderr='openjdk version "25.0.1" 2026', stdout=""
                )) as runner:
                    version = node.java_runtime_version(123, Path("/tmp/e2e"), self.WORLD,
                                                        Path("/usr/bin/gui"), Path("/usr/bin/swarmcraft"))
                    self.assertEqual(version, "25.0.1")
                    runner.assert_called_once_with(["/usr/lib/jvm/java", "-version"], timeout=8)

    def test_java_xmx_reads_real_argument_boundary_not_substrings(self):
        with patch.object(node, "isolated_process", return_value=True):
            with patch.object(Path, "read_bytes", return_value=b"java\0-Xmx4096m\0-jar\0fabric-server.jar\0"):
                value = node.runtime_heap_mib(123, Path("/private/test"), self.WORLD,
                                              Path("/usr/bin/gui"), Path("/usr/bin/swarmcraft"))
                self.assertEqual(value, 4096)
            # A localized/non-ASCII world path must not hide a genuine
            # ASCII heap argument elsewhere in the Java command line.
            with patch.object(Path, "read_bytes", return_value=b"java\0\xff\xfe\0-Xmx4096m\0-jar\0fabric.jar"):
                value = node.runtime_heap_mib(123, Path("/private/test"), self.WORLD,
                                              Path("/usr/bin/gui"), Path("/usr/bin/swarmcraft"))
                self.assertEqual(value, 4096)
            with patch.object(Path, "read_bytes", return_value=b"java\0-jar\0-Xmx4096m.fake"):
                value = node.runtime_heap_mib(123, Path("/private/test"), self.WORLD,
                                              Path("/usr/bin/gui"), Path("/usr/bin/swarmcraft"))
                self.assertIsNone(value)


if __name__ == "__main__":
    unittest.main()
