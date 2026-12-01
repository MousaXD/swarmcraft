#!/usr/bin/env python3
"""Reject non-pinned acquisition results before starting any Minecraft JVM."""
import hashlib
import json
from pathlib import Path
import sys

# Versions and SHA-256 values from previously retained official downloads.
# No proprietary jars are committed or uploaded. The production installer
# performs ordinary official acquisition, not a provider compatibility probe.
PINS = {
    "minecraft_server": ("26.1.2", "cd47e7c38328f64768fd17af8fcd8b22496b40b63d4ffee81e71ae059fedcb42",
        "https://piston-data.mojang.com/v1/objects/97ccd4c0ed3f81bbb7bfacddd1090b0c56f9bc51/server.jar"),
    "fabric_loader": ("0.19.3", "806bf3ebf16da041f4636ced00a3bd628f47e1a13baf1b31da4f4a78c7dd0fa1",
        "https://meta.fabricmc.net/v2/versions/loader/26.1.2/0.19.3/1.1.2/server/jar"),
    "fabric_api": ("0.155.2+26.1.2", "7196f2d8700cf906676db98cc13cd4b98267c4ca4ba3e8c516e62070b21a5a3a",
        "https://maven.fabricmc.net/net/fabricmc/fabric-api/fabric-api/0.155.2+26.1.2/fabric-api-0.155.2+26.1.2.jar"),
}

def digest(p):
    with Path(p).open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()

def verify(lock, bridge):
    gradle = Path(__file__).resolve().parents[2] / "minecraft/fabric/gradle.properties"
    props = dict(line.split("=", 1) for line in gradle.read_text().splitlines()
                 if "=" in line and not line.startswith("#"))
    if (props["minecraft_version"], props["loader_version"], props["fabric_api_version"]) != (
        PINS["minecraft_server"][0], PINS["fabric_loader"][0], PINS["fabric_api"][0]):
        raise ValueError("runtime pins differ from shipped bridge dependency graph")
    data = json.loads(Path(lock).read_text())
    for key, expected in {"minecraft_version": "26.1.2", "fabric_loader_version": "0.19.3",
                          "fabric_installer_version": "1.1.2", "fabric_api_version": "0.155.2+26.1.2",
                          "required_java_major": 25}.items():
        if data[key] != expected:
            raise ValueError(f"unexpected runtime input {key}: {data[key]}")
    artifacts = data["artifacts"]
    for key, (version, sha256, source) in PINS.items():
        row = artifacts[key]
        if (row["version"], row["sha256"], row["source"]) != (version, sha256, source) or digest(row["path"]) != sha256:
            raise ValueError(f"unapproved runtime bytes: {key}")
    expected = digest(bridge)
    if artifacts["swarmcraft_fabric"]["sha256"] != expected or digest(artifacts["swarmcraft_fabric"]["path"]) != expected:
        raise ValueError("bridge differs from exact source build")
    return {key: {"version": row["version"], "sha256": row["sha256"]} for key, row in artifacts.items()}

if __name__ == "__main__":
    print(json.dumps(verify(sys.argv[1], sys.argv[2]), indent=2))
