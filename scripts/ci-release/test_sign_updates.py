"""Offline signer inventory regressions with inert packages and test-only keys."""
import argparse
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import unittest
import zipfile

import sign_updates
import verify_artifacts
from release_test_fixtures import make_debian

@unittest.skipUnless(os.name == "posix" and shutil.which("dpkg-deb") and shutil.which("openssl"),
                     "requires local Debian archive and OpenSSL tools")
class UpdateInventoryTest(unittest.TestCase):
    def setUp(self):
        acceptance = str(Path(__file__).resolve().parents[1] / "acceptance")
        sys.path.insert(0, acceptance)
        self.addCleanup(sys.path.remove, acceptance)
        from signed_updates import keygen, make_fixture
        self.keygen = keygen
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.commit = "a" * 40
        self.version = "0.5.2"
        self.assets = make_fixture(self.root, self.version, self.commit)
        self.provenance = self.assets / "release-provenance.json"
        self.args = argparse.Namespace(artifacts=self.assets, channel="preview",
                                       expected_commit=self.commit, expected_version=self.version)

    def change_asset(self, platform, *, name=None, data=None):
        manifest = json.loads(self.provenance.read_text())
        row = next(row for row in manifest["assets"] if row["platform"] == platform)
        path = self.assets / row["file"]
        if name is not None:
            (self.assets / (path.name + ".sha256")).unlink()
            path = path.rename(self.assets / name)
        if data is not None:
            path.write_bytes(data)
        digest = verify_artifacts.sha256_file(path)
        (self.assets / (path.name + ".sha256")).write_text(f"{digest}  {path.name}\n")
        row.update(file=path.name, bytes=path.stat().st_size, sha256=digest)
        self.provenance.write_text(json.dumps(manifest))

    def test_valid_fixture_can_be_signed_offline(self):
        self.addCleanup(os.umask, os.umask(0o077))
        key = self.root / "test-only.pem"
        _, fingerprint = self.keygen(key)
        self.args.__dict__.update(
            output=self.root / "index", key=key, expected_fingerprint=fingerprint,
            minimum_client_version="0.5.1", sequence=1, valid_days=1,
            protocol_version=1, storage_schema_version=1, reader_generation=1)
        result = sign_updates.sign(self.args)
        self.assertEqual(result["packages"], 4)
        self.assertFalse(result["published"])
        self.assertEqual({p.name for p in self.args.output.iterdir()},
                         {"update-manifest.json", "update-manifest.sig"})

    def test_ambiguous_architecture_filename_denied_even_with_matching_checksums(self):
        self.change_asset("macos-arm64", name=f"SwarmCraft_{self.version}_arm64_x86_64.dmg")
        with self.assertRaisesRegex(ValueError, "canonical.*filename"):
            sign_updates.inventory(self.args)

    def test_wrong_fabric_metadata_denied_even_with_matching_checksums(self):
        jar = self.root / "wrong.jar"
        with zipfile.ZipFile(jar, "w") as archive:
            archive.writestr("fabric.mod.json", json.dumps(
                {"id": "swarmcraft", "version": "0.0.0", "environment": "server"}))
        self.change_asset("fabric", data=jar.read_bytes())
        with self.assertRaisesRegex(ValueError, "Fabric version or identity mismatch"):
            sign_updates.inventory(self.args)

    def test_wrong_debian_metadata_denied_even_with_matching_checksums(self):
        package = self.root / "wrong.deb"
        make_debian(package, self.version, identity="other-package")
        self.change_asset("linux", data=package.read_bytes())
        with self.assertRaisesRegex(ValueError, "Debian package identity/version/architecture"):
            sign_updates.inventory(self.args)

    def test_wrong_provenance_scope_denied(self):
        manifest = json.loads(self.provenance.read_text())
        manifest["scope"] = "independent production signing attestation"
        self.provenance.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "provenance scope"):
            sign_updates.inventory(self.args)

    def production_fixture(self):
        source = self.root / "production-groups"
        for platform, folder in verify_artifacts.expected_groups("production", self.commit).items():
            directory = source / folder
            directory.mkdir(parents=True)
            name = verify_artifacts.preview_package_names(self.version)[platform]
            package = directory / name
            shutil.copyfile(self.assets / name, package)
            shutil.copyfile(self.assets / (name + ".sha256"), directory / (name + ".sha256"))
            status = verify_artifacts.expected_status_file(platform)
            if platform == "linux":
                # Header-only inert fixture: not a usable AppImage.
                header = bytearray(64)
                header[:6] = b"\x7fELF\x02\x01"
                header[8:11] = b"AI\x02"
                header[18:20] = b"\x3e\x00"
                app = directory / f"SwarmCraft_{self.version}_amd64.AppImage"
                app.write_bytes(header)
                app.with_name(app.name + ".sha256").write_text(
                    f"{verify_artifacts.sha256_file(app)}  {app.name}\n")
                (directory / status).write_text("Checksum-protected Linux release package.\n")
            elif platform in verify_artifacts.NATIVE_CHECKS:
                # Synthetic receipt solely for testing inventory validation.
                (directory / status).write_text(json.dumps({
                    "schema": "swarmcraft-native-signing-v1", "commit": self.commit,
                    "platform": platform, "file": name, "bytes": package.stat().st_size,
                    "sha256": verify_artifacts.sha256_file(package),
                    "checks": verify_artifacts.NATIVE_CHECKS[platform],
                    "identity": "A" * (40 if platform == "windows" else 10),
                }))
        self.assets = self.root / "verified-production"
        verify_artifacts.verify(source, self.assets, "production", self.commit, self.version)
        self.provenance = self.assets / "release-provenance.json"
        self.args.artifacts = self.assets
        self.args.channel = "stable"

    def test_stable_inventory_requires_appimage_and_hash_bound_native_receipts(self):
        self.production_fixture()
        self.assertEqual(len(sign_updates.inventory(self.args)), 5)
        receipt = self.assets / verify_artifacts.expected_status_file("windows")
        row = json.loads(receipt.read_text())
        row["identity"] = "B" * 40
        receipt.write_text(json.dumps(row))
        with self.assertRaisesRegex(ValueError, "receipt digest mismatch"):
            sign_updates.inventory(self.args)

    def test_stable_inventory_denies_noncanonical_appimage_name(self):
        self.production_fixture()
        manifest = json.loads(self.provenance.read_text())
        row = next(row for row in manifest["assets"] if row["file"].endswith(".AppImage"))
        original = self.assets / row["file"]
        renamed = original.rename(self.assets / f"SwarmCraft_{self.version}_x86_64.AppImage")
        original.with_name(original.name + ".sha256").unlink()
        renamed.with_name(renamed.name + ".sha256").write_text(
            f"{row['sha256']}  {renamed.name}\n")
        row["file"] = renamed.name
        self.provenance.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "canonical.*filename"):
            sign_updates.inventory(self.args)
