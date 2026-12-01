#!/usr/bin/env python3
"""Remote SwarmCraft probe. Output is an allowlisted JSON record, never raw CLI output."""
from __future__ import annotations
import argparse
from contextlib import ExitStack
import hashlib
import hmac
import ipaddress
import json
import os
from pathlib import Path, PurePosixPath
import re
import signal
import stat
import subprocess
import sys
import tarfile
import time
import urllib.request


def fail(code):
    print(json.dumps({"ok": False, "error_code": code}))
    raise SystemExit(2)


def fp(salt, value):
    return hmac.new(bytes.fromhex(salt), str(value).encode(), hashlib.sha256).hexdigest()


def run(argv, timeout=15):
    return subprocess.run(argv, capture_output=True, text=True, timeout=timeout, check=False)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1048576), b""):
            h.update(chunk)
    return h.hexdigest()


def field(output, key):
    found = re.search(r"^" + re.escape(key) + r":\s*(.+?)\s*$", output, re.M)
    return found.group(1) if found else None


def integer(value):
    try:
        if type(value) is int:
            n = value
        elif isinstance(value, str) and re.fullmatch(r"[0-9]+", value):
            n = int(value)
        else:
            return None
        return n if 0 <= n <= 2**63 - 1 else None
    except (ValueError, TypeError):
        return None


def canonical_world_id(value):
    """Normalize exact SwarmCraft CLI WorldId display (scworld:<hex>)."""
    if not isinstance(value, str):
        return None
    raw = value.removeprefix("scworld:")
    if not re.fullmatch(r"[0-9a-fA-F]{64}", raw):
        return None
    return raw.lower()


def canonical_peer_id(value):
    """Normalize a typed PeerId only, disallow unsanitized CLI text."""
    if not isinstance(value, str):
        return None
    raw = value.removeprefix("scpeer:")
    if not re.fullmatch(r"[0-9a-fA-F]{64}", raw):
        return None
    return "scpeer:" + raw.lower()


def installed_executables(binary, cli):
    """Identify the actual Desktop and its four sibling sidecars, not prefixes."""
    binary, cli = Path(binary).resolve(strict=True), Path(cli).resolve(strict=True)
    if cli.name != "swarmcraft" or cli.parent != binary.parent:
        fail("installed_sidecar_location_invalid")
    paths = {"desktop": binary, "swarmcraft": cli}
    for name in ("swarmcraft-host", "swarmcraft-runtime", "swarmcraft-import"):
        paths[name] = binary.parent / name
    if len(set(paths.values())) != 5 or not all(
            path.is_file() and not path.is_symlink() and os.access(path, os.X_OK)
            for path in paths.values()):
        fail("required_installed_tauri_sidecars_missing")
    return paths


def executable_digests(paths):
    return {name: digest(path) for name, path in paths.items()}


def deb_executable_digests(package, paths):
    """Hash exact regular executable members without extracting or executing them.

    Bound the decompressor lifetime; refuse duplicates, aliases and incomplete
    archives. Only the five expected paths are read into the digest map.
    """
    expected = {path.as_posix().lstrip("/"): name for name, path in paths.items()}
    observed = {}
    with subprocess.Popen(
            ["timeout", "--kill-after=2s", "45s", "dpkg-deb", "--fsys-tarfile", str(package)],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as process:
        try:
            with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
                for member in archive:
                    relative = PurePosixPath(member.name)
                    if relative.is_absolute() or ".." in relative.parts:
                        fail("invalid_deb_payload_path")
                    name = expected.get(relative.as_posix())
                    if name is None:
                        continue
                    if name in observed or not member.isreg() or not member.mode & 0o111:
                        fail("invalid_deb_executable_member")
                    stream = archive.extractfile(member)
                    if stream is None:
                        fail("invalid_deb_executable_member")
                    h = hashlib.sha256()
                    for chunk in iter(lambda: stream.read(1048576), b""):
                        h.update(chunk)
                    observed[name] = h.hexdigest()
            # Drain any tar padding before requiring a successful exit.
            while process.stdout.read(1048576):
                pass
            if process.wait() != 0 or set(observed) != set(paths):
                fail("deb_executable_payload_incomplete")
        except BaseException:
            if process.poll() is None:
                process.terminate()
            raise
    return observed


def deb_package_metadata(package):
    """Read one Debian field per invocation; querying multiple labels prints
    'Package: ...' and 'Version: ...', not bare values.
    """
    pkg = run(["dpkg-deb", "-f", str(package), "Package"])
    version = run(["dpkg-deb", "-f", str(package), "Version"])
    if pkg.returncode or version.returncode:
        return None
    package_name, package_version = pkg.stdout.strip(), version.stdout.strip()
    if (not re.fullmatch(r"[a-z0-9][a-z0-9+.-]{1,127}", package_name) or
            not re.fullmatch(r"[0-9][0-9A-Za-z.+:~_-]{0,127}", package_version)):
        return None
    return package_name, package_version


def installed_package_integrity(package_name):
    """Reject locally modified dpkg-owned package files.

    dpkg --verify checks installed files against the installed package
    database. Exact executable SHA-256 comparison against the separate pinned
    archive is also required by preflight.
    """
    verified = run(["dpkg", "--verify", package_name], timeout=60)
    return (verified.returncode == 0 and not verified.stdout.strip() and
            not verified.stderr.strip())


def preflight(a):
    package = Path(a.package).resolve(strict=True)
    binary = Path(a.binary).resolve(strict=True)
    cli = Path(a.cli).resolve(strict=True)
    if package.suffix != ".deb" or not all(os.access(p, os.X_OK) for p in (binary, cli)):
        fail("package_or_binary_invalid")
    metadata = deb_package_metadata(package)
    if metadata is None:
        fail("deb_metadata_invalid")
    pkg, version = metadata
    installed = run(["dpkg-query", "-W", "-f=\x24{Status} \x24{Version}", pkg])
    owner = run(["dpkg-query", "-S", str(binary)])
    cli_owner = run(["dpkg-query", "-S", str(cli)])
    if (installed.returncode or installed.stdout.strip() != "install ok installed " + version
            or owner.returncode or not owner.stdout.startswith(pkg + ":")
            or cli_owner.returncode or not cli_owner.stdout.startswith(pkg + ":")):
        fail("package_not_installed")
    if not installed_package_integrity(pkg):
        fail("installed_package_integrity_failed")
    files = run(["dpkg-query", "-L", pkg])
    paths = installed_executables(binary, cli)
    if files.returncode or not all(str(path) in files.stdout.splitlines() for path in paths.values()):
        fail("required_installed_tauri_sidecars_missing")
    package_sha = digest(package)
    payload = deb_executable_digests(package, paths)
    if executable_digests(paths) != payload or digest(package) != package_sha:
        fail("installed_executables_do_not_match_pinned_deb")
    profile = Path(a.data_dir)
    if profile.exists() and any(profile.iterdir()):
        fail("preflight_requires_fresh_profile")
    machine_id = Path("/etc/machine-id").read_text().strip()
    if not machine_id:
        fail("machine_id_missing")
    try:
        with urllib.request.urlopen("https://api.ipify.org", timeout=12) as response:
            public_ip = response.read(80).decode("ascii").strip()
        ipaddress.ip_address(public_ip)
    except (OSError, TimeoutError, ValueError, UnicodeError):
        fail("public_egress_unavailable")
    return {
        "package_sha256": package_sha, "package_version": version,
        "package_payload_verified": True, "installed_executable_sha256": payload,
        "machine_fingerprint": fp(a.salt, machine_id),
        "egress_fingerprint": fp(a.salt, public_ip),
        "app_installed": True, "cli_installed": True,
        "all_required_sidecars_installed": True, "os": sys.platform,
    }


def fabric_client_process(pid, server_pid=None):
    """Require a real Fabric Minecraft client JVM, never an argv substring.

    JVM provenance is necessary but not sufficient: independent field review
    must still prove genuine game login, joins and shared marker state.
    """
    if not isinstance(pid, int) or isinstance(pid, bool) or pid <= 1 or pid == server_pid:
        return False
    try:
        executable = Path(f"/proc/{pid}/exe").resolve(strict=True)
        if executable.name.lower() not in ("java", "javaw"):
            return False
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
        if not raw or len(raw) > 131072:
            return False
        argv = [arg.decode("utf-8", errors="replace") for arg in raw.split(b"\0") if arg]
        if len(argv) < 3 or not any(arg in ("-cp", "-classpath", "--class-path") for arg in argv):
            return False
        return ("net.fabricmc.loader.impl.launch.knot.KnotClient" in argv or
                ("org.prismlauncher.EntryPoint" in argv and
                 any("fabric-loader" in arg.lower() for arg in argv)))
    except (OSError, ValueError, UnicodeError):
        return False


def canonical_head_digest(data_dir, world):
    """Digest the exact persisted signed canonical head, never an alias.

    Traverse each directory using Linux no-follow descriptors. Merely
    checking Path.is_symlink() on the final file is insufficient: a parent
    directory may point outside the isolated test profile or be swapped
    between pathname checks. Rust CLI world verify must separately succeed.
    """
    if not isinstance(world, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", world):
        return None
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC
    try:
        with ExitStack() as opened:
            directory = os.open(data_dir, flags | os.O_DIRECTORY)
            opened.callback(os.close, directory)
            for part in ("worlds", world, "metadata"):
                directory = os.open(part, flags | os.O_DIRECTORY, dir_fd=directory)
                opened.callback(os.close, directory)
            file_fd = os.open("canonical-snapshot-head.postcard",
                              flags | os.O_NONBLOCK, dir_fd=directory)
            opened.callback(os.close, file_fd)
            meta = os.fstat(file_fd)
            if (not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1 or
                    not 40 <= meta.st_size <= 16384):
                return None
            # Bound read as well as metadata: a concurrent mutation cannot
            # turn a bounded observation into an unbounded data disclosure.
            pieces = []
            left = 16385
            while left:
                piece = os.read(file_fd, left)
                if not piece:
                    break
                pieces.append(piece)
                left -= len(piece)
            raw = b"".join(pieces)
            if len(raw) != meta.st_size:
                return None
            return hashlib.sha256(raw).hexdigest()
    except (OSError, ValueError, TypeError):
        return None


def log_digests(data_dir):
    """Hash bounded test-profile log files; never return log text or filenames."""
    folder = Path(data_dir) / "logs"
    if not folder.is_dir():
        return []
    records = []
    for file in sorted(folder.glob("*.log"))[:16]:
        try:
            if file.is_symlink() or not file.is_file():
                continue
            size = file.stat().st_size
            if size > 20 * 1024 * 1024:
                continue
            records.append({"sha256": digest(file), "bytes": size})
        except OSError:
            continue
    return records


def connectivity_summary(data_dir):
    """Optional backend JSON diagnostics; exclude addresses, relays, peer IDs and errors."""
    path = Path(data_dir) / "connectivity-diagnostics-v1.json"
    try:
        if not path.is_file() or path.is_symlink() or path.stat().st_size > 65536:
            return {"available": False}
        data = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return {"available": False}
        state = data.get("state")
        allowed = {
            "nat_status_unknown", "direct_reachable", "hole_punched",
            "relay_connected", "relay_required", "private_unreachable",
            "bootstrap_unavailable", "no_viable_path",
        }
        nat = data.get("nat_status")
        punch = data.get("hole_punch")
        if isinstance(punch, dict):
            punch = "failed" if "failed" in punch else "other"
        return {
            "available": True,
            "state": state if state in allowed else "unknown",
            "nat_status": nat if nat in ("public", "private", "unknown") else "unknown",
            "direct_connectivity": data.get("direct_connectivity") is True,
            "relay_connectivity": data.get("relay_connectivity") is True,
            "hole_punch": punch if punch in ("idle", "attempting", "succeeded", "failed") else "unknown",
            "ipv4_available": data.get("ipv4_available") is True,
            "ipv6_available": data.get("ipv6_available") is True,
        }
    except (OSError, UnicodeError, ValueError, TypeError):
        return {"available": False}


def typed_id_bytes(value):
    """Decode SwarmCraft's fixed 32-byte Serde ID array, not an untrusted text alias."""
    if not isinstance(value, list) or len(value) != 32:
        return None
    if any(type(part) is not int or not 0 <= part <= 255 for part in value):
        return None
    return bytes(value)


def hosting_consent(data_dir, world, peer):
    """Read Agent 03's signed-world-bound, *local* opt-in record if integrated.

    File availability is not permission to run a JVM; authority still depends
    on Rust admission, current memory headroom, signed policy and quorum.
    """
    path = Path(data_dir) / "control" / world / "hosting-consent.json"
    try:
        if not path.is_file() or path.is_symlink() or path.stat().st_size > 16384:
            return {"available": False}
        data = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(data, dict) or data.get("schema_version") != 1:
            return {"available": False}
        world_id = typed_id_bytes(data.get("world_id"))
        peer_id = typed_id_bytes(data.get("peer_id"))
        expected_peer = peer.removeprefix("scpeer:")
        if world_id is None or peer_id is None or world_id.hex() != world.lower() or peer_id.hex() != expected_peer:
            return {"available": False}
        enabled = data.get("enabled")
        heap = data.get("heap_mib")
        revision = data.get("revision")
        if (type(enabled) is not bool or type(heap) is not int or type(revision) is not int
                or revision <= 0 or not 0 <= heap <= 65536 or (enabled and heap < 512)
                or (not enabled and heap != 0)):
            return {"available": False}
        return {
            "available": True, "enabled": enabled,
            "heap_mib": heap, "revision": revision,
            "world_bound": True, "identity_bound": True,
        }
    except (OSError, TypeError, ValueError, UnicodeError):
        return {"available": False}


def runtime_heap_mib(pid, root, world, binary, cli):
    if not isolated_process(pid, "server", root, world, binary, cli):
        return None
    try:
        arguments = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
        for arg in arguments:
            try:
                value = arg.decode("ascii", errors="strict")
            except UnicodeDecodeError:
                # Localized executable/world paths may be non-ASCII. That
                # must not conceal a valid standalone ASCII -Xmx argument.
                continue
            match = re.fullmatch(r"-Xmx([1-9][0-9]*)([mMgG])", value)
            if match:
                number = int(match.group(1))
                mib = number * (1024 if match.group(2).lower() == "g" else 1)
                return mib if 0 < mib <= 65536 else None
    except (OSError, UnicodeError, ValueError):
        pass
    return None


VERSION = re.compile(r"^[0-9][0-9A-Za-z._+-]{0,47}$")


def safe_version(text):
    if isinstance(text, str):
        text = text.strip()
        if VERSION.fullmatch(text):
            return text
    return None


def java_runtime_version(pid, root, world, binary, cli):
    """Report version of the exact verified JVM executable, not PATH's java."""
    if not isolated_process(pid, "server", root, world, binary, cli):
        return None
    try:
        executable = Path(f"/proc/{pid}/exe").resolve(strict=True)
        version = run([str(executable), "-version"], timeout=8)
        if version.returncode:
            return None
        # OpenJDK uses stderr, e.g. 'openjdk version "25.0.1"'.
        combined = (version.stderr + "\n" + version.stdout)[:1024]
        match = re.search(r"""(?:openjdk|java) version ["']([0-9][0-9A-Za-z._+-]{0,47})["']""", combined, re.I)
        if not match:
            match = re.search(r'openjdk ([0-9][0-9A-Za-z._+-]{0,47})', combined, re.I)
        return safe_version(match.group(1)) if match else None
    except (OSError, subprocess.TimeoutExpired, UnicodeError, ValueError):
        return None


def world_server_inventory(root, world, proc_root=Path("/proc")):
    """Enumerate same-user Java processes bound to this exact test world.

    A missing operator-supplied server PID is NOT evidence that no JVM runs.
    The read-only /proc scan publishes only a count; unreadable same-user
    process state is uncertainty and blocks certification. This checks the
    dedicated test user, not arbitrary other-user or root-owned processes.
    """
    expected = Path(root) / "runtime" / world
    matching = []
    try:
        entries = list(Path(proc_root).iterdir())
    except OSError:
        return None
    for entry in entries:
        if not entry.name.isdecimal():
            continue
        try:
            owner = entry.stat().st_uid
        except FileNotFoundError:
            continue  # process exited while enumerating
        except OSError:
            return None
        if owner != os.geteuid():
            continue
        try:
            executable = (entry / "exe").resolve(strict=True)
        except FileNotFoundError:
            if not entry.exists():
                continue
            # A proven exited zombie has no listeners/authority and cannot
            # start hosting again. Unreadable or ambiguous state still blocks.
            try:
                stat_line = (entry / "stat").read_text(encoding="ascii")
                state = stat_line.rsplit(") ", 1)[1].split(" ", 1)[0]
            except (OSError, IndexError, UnicodeError):
                return None
            if state in ("Z", "X"):
                continue
            return None  # same-user live process identity is unknown
        except OSError:
            return None
        if executable.name.lower() not in ("java", "javaw"):
            continue
        try:
            cwd = (entry / "cwd").resolve(strict=True)
        except FileNotFoundError:
            if not entry.exists():
                continue
            return None
        except OSError:
            return None
        if cwd == expected:
            matching.append(int(entry.name))
    return matching


def stable_world_server_inventory(before, after):
    """Reject unavailable, nonnumeric or changed server PID observations."""
    return (isinstance(before, list) and isinstance(after, list) and
            all(type(pid) is int and pid > 1 for pid in (*before, *after)) and
            len(set(before)) == len(before) and len(set(after)) == len(after) and
            set(before) == set(after))


def verified_game_route(cli, data_dir, world, salt, now_ms=None):
    """Read an independently proven route, never migration.game_endpoint.

    The CLI must establish live signed quorum and Fabric readiness. This
    allowlisted observation cannot itself certify real Minecraft gameplay.
    Missing native functionality intentionally returns an unverified state.
    """
    blocked = {"verified": False}
    try:
        output = run([str(cli), "--data-dir", str(data_dir), "world",
                      "game-route-status", "scworld:" + world, "--json"], timeout=8)
    except (OSError, subprocess.TimeoutExpired):
        return blocked
    if output.returncode != 0 or len(output.stdout) > 8192:
        return blocked
    try:
        value = json.loads(output.stdout)
    except (ValueError, TypeError):
        return blocked
    if not isinstance(value, dict) or canonical_world_id(value.get("world_id")) != world:
        return blocked
    if (value.get("state") != "verified" or
            not all(value.get(field) is True for field in (
                "quorum_verified", "hosting_consent_verified", "server_ready", "route_verified"))):
        return blocked
    gateway = value.get("local_gateway")
    match = re.fullmatch(r"127\.0\.0\.1:([1-9][0-9]{0,4})", gateway) if isinstance(gateway, str) else None
    if match is None or int(match.group(1)) > 65535:
        return blocked
    authority = canonical_peer_id(value.get("authority_peer_id"))
    epoch, fence = integer(value.get("epoch")), integer(value.get("fencing_token"))
    snapshot = value.get("snapshot_hash")
    at = integer(value.get("verified_at_unix_ms"))
    until = integer(value.get("valid_until_unix_ms"))
    now = int(time.time() * 1000) if now_ms is None else now_ms
    if (authority is None or epoch is None or fence is None or
            not isinstance(snapshot, str) or not re.fullmatch(r"[a-fA-F0-9]{64}", snapshot) or
            at is None or until is None or now < 0 or
            at > now + 2000 or now - at > 5000 or
            until <= now or until <= at or until - at > 15000):
        return blocked
    return {
        "verified": True,
        "world_fingerprint": fp(salt, world),
        "authority_fingerprint": fp(salt, authority),
        "local_gateway": gateway,
        "epoch": epoch,
        "fencing_token": fence,
        "snapshot_hash": snapshot.lower(),
        "proof_observed_unix_ms": now,
    }


def capture(a):
    if not isinstance(a.world, str) or not re.fullmatch("[a-fA-F0-9]{64}", a.world):
        fail("world_id_invalid")
    # CLI accepts upper/lowercase hex, but storage paths and salted stage
    # fingerprints must always bind to the SAME canonical lowercase world ID.
    a.world = a.world.lower()
    # Every phase must originate on the same machine that passed preflight.
    # SSH host-key trust alone cannot detect a changed target or copied data.
    machine_id = Path("/etc/machine-id").read_text(encoding="utf-8").strip()
    if not machine_id:
        fail("machine_id_missing")
    root = str(Path(a.data_dir).resolve(strict=True))
    server_inventory = world_server_inventory(root, a.world)
    if server_inventory is None:
        fail("world_server_inventory_unavailable")
    paths = installed_executables(a.binary, a.cli)
    installed_digests = executable_digests(paths)
    cli = str(paths["swarmcraft"])
    cmd = [cli, "--data-dir", root]
    status = run(cmd + ["world", "status", a.world])
    observed_world = canonical_world_id(field(status.stdout, "World ID"))
    if status.returncode or observed_world is None or observed_world != a.world.lower():
        fail("world_status_unavailable")
    identity = run(cmd + ["identity"])
    peer = canonical_peer_id(field(identity.stdout, "Peer ID")) if identity.returncode == 0 else None
    if peer is None:
        fail("device_identity_missing")
    verify = run(cmd + ["world", "verify", a.world], timeout=45)
    migration = run(cmd + ["world", "migration-status", a.world, "--json"])
    readiness = run(cmd + ["world", "host-readiness", a.world, "--json"])
    if migration.returncode or readiness.returncode:
        fail("backend_status_unavailable")
    try:
        m, r = json.loads(migration.stdout), json.loads(readiness.stdout)
    except (TypeError, ValueError):
        fail("backend_status_invalid")
    if canonical_world_id(m.get("world_id")) != observed_world or canonical_world_id(r.get("world_id")) != observed_world:
        fail("backend_world_reference_mismatch")
    authority = canonical_peer_id(m.get("authority_peer_id"))
    if authority is None:
        fail("backend_authority_missing")
    successor = canonical_peer_id(r.get("successor_peer_id"))
    snapshot = m.get("snapshot_hash")
    report = {
        "machine_fingerprint": fp(a.salt, machine_id),
        "installed_executable_sha256": installed_digests,
        "world_fingerprint": fp(a.salt, a.world),
        "identity_fingerprint": fp(a.salt, peer),
        "authority_fingerprint": fp(a.salt, authority),
        "successor_fingerprint": fp(a.salt, successor) if successor else None,
        "authorized_peers": integer(field(status.stdout, "Authorized peers")),
        "minecraft_version": safe_version(field(status.stdout, "Minecraft")),
        "fabric_loader_version": safe_version(field(status.stdout, "Fabric loader")),
        "snapshot_number": integer(field(status.stdout, "Latest snapshot")),
        "snapshot_epoch": integer(field(status.stdout, "Epoch")),
        "state_root": field(status.stdout, "State root"),
        # The migration supervisor can be blocked (and omit snapshot_hash)
        # on a deliberately player-only replica; signed storage owns the
        # canonical head, not this optional runtime status.
        "snapshot_hash": snapshot if isinstance(snapshot, str) and re.fullmatch("[a-fA-F0-9]{64}", snapshot) else None,
        "canonical_head_sha256": canonical_head_digest(root, observed_world),
        "snapshot_verify_passed": verify.returncode == 0,
        "canonical": field(status.stdout, "Safety") == "Canonical",
        "safety_level": field(status.stdout, "Safety") if field(status.stdout, "Safety") in
                        ("Canonical", "SoloUnreplicated", "Conflict") else "Unknown",
        "epoch": integer(m.get("epoch")),
        "fencing_token": integer(m.get("fencing_token")),
        "phase": m.get("phase") if isinstance(m.get("phase"), str) else None,
        "runtime_ready": m.get("runtime_ready") is True,
        "host_readiness_state": r.get("state") if isinstance(r.get("state"), str) else None,
        "safe_to_shutdown": r.get("safe_to_shutdown") is True,
        "desktop_process_observed": isolated_process(
            a.desktop_pid, "desktop", Path(root), a.world,
            Path(a.binary).resolve(strict=True), Path(a.cli).resolve(strict=True)),
        "minecraft_client_process_observed": fabric_client_process(a.client_pid, a.server_pid),
        "minecraft_server_process_observed": (
            a.server_pid in server_inventory and isolated_process(
                a.server_pid, "server", Path(root), a.world,
                Path(a.binary).resolve(strict=True), Path(a.cli).resolve(strict=True))),
        "world_server_process_count": len(server_inventory),
        "hosting_consent": hosting_consent(root, a.world, peer),
        "java_runtime_version": java_runtime_version(
            a.server_pid, Path(root), a.world,
            Path(a.binary).resolve(strict=True), Path(a.cli).resolve(strict=True)),
        "minecraft_server_heap_mib": runtime_heap_mib(
            a.server_pid, Path(root), a.world,
            Path(a.binary).resolve(strict=True), Path(a.cli).resolve(strict=True)),
        "test_profile_log_digests": log_digests(root),
        "connectivity_diagnostics": connectivity_summary(root),
        "game_route_status": verified_game_route(cli, root, a.world, a.salt),
    }
    after_inventory = world_server_inventory(root, a.world)
    if not stable_world_server_inventory(server_inventory, after_inventory):
        fail("world_server_inventory_changed_during_capture")
    if executable_digests(installed_executables(a.binary, a.cli)) != installed_digests:
        fail("installed_executables_changed_during_capture")
    return report


# Linux suspend advances CLOCK_BOOTTIME but not CLOCK_MONOTONIC. A
# SIGSTOP'ed process does not create this difference. Neither these clocks
# nor a changed boot ID prove a physical power cut; independent review does.
def physical_clock(salt):
    boot = Path("/proc/sys/kernel/random/boot_id").read_text(encoding="ascii").strip()
    if not re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", boot):
        fail("physical_boot_identity_unavailable")
    first = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    boottime = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
    last = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    if not 0 < first <= last <= first + 100_000_000 or boottime < first:
        fail("physical_clock_observation_unavailable")
    return {"boot_fingerprint": fp(salt, "boot:" + boot),
            "monotonic_ns": (first + last) // 2, "boottime_ns": boottime,
            "uncertainty_ns": last - first}


def physical_process_stat(pid):
    # /proc/PID/stat field 22 is starttime, after the final ')' of comm.
    # Do not parse the process name as a whitespace-delimited token.
    tail = Path(f"/proc/{pid}/stat").read_text(encoding="ascii").rsplit(") ", 1)[1].split()
    start = int(tail[19])
    if start <= 0 or tail[0] not in ("R", "S", "D", "Z", "T", "t", "X", "x", "K", "W", "P", "I"):
        fail("physical_process_stat_invalid")
    return tail[0], start


def physical_process_identity(pid):
    state, start = physical_process_stat(pid)
    if state in ("Z", "X", "x"):
        fail("physical_jvm_identity_not_live")
    return {"pid": pid, "start_ticks": start}


def observe_old_physical_jvm(pid, start, old_boot, current_boot):
    # The expected identity is supplied from the earlier read-only capture.
    # Never signal a process; a reused numeric PID is not our former JVM.
    if (type(pid) is not int or pid <= 1 or type(start) is not int or start <= 0 or
            not isinstance(old_boot, str) or not re.fullmatch(r"[0-9a-f]{64}", old_boot)):
        fail("physical_old_jvm_reference_invalid")
    receipt = {"pid": pid, "start_ticks": start, "boot_fingerprint": old_boot}
    if current_boot != old_boot:
        return {**receipt, "state": "boot_changed", "observed_start_ticks": None, "proc_state": None}
    try:
        state, actual_start = physical_process_stat(pid)
    except (FileNotFoundError, ProcessLookupError):
        return {**receipt, "state": "pid_absent", "observed_start_ticks": None, "proc_state": None}
    observed = {**receipt, "observed_start_ticks": actual_start, "proc_state": state}
    if actual_start != start:
        return {**observed, "state": "pid_reused"}
    if state in ("Z", "X", "x"):
        return {**observed, "state": "exited"}
    return {**observed, "state": "still_live"}


def physical_runtime_inventory(root, world, binary, cli):
    pids = world_server_inventory(root, world)
    if pids is None or len(pids) > 1:
        fail("physical_world_server_inventory_unavailable")
    result = []
    for pid in pids:
        first = physical_process_identity(pid)
        if not isolated_process(pid, "server", root, world, binary, cli):
            fail("physical_jvm_not_owned_by_test_world")
        if physical_process_identity(pid) != first:
            fail("physical_jvm_identity_changed")
        result.append(first)
    return result


def physical_capture(a):
    # Read-only operation, no signals, suspend, reboot, firewall, consent or
    # world mutations. Never target a normal personal data profile.
    world = canonical_world_id(a.world)
    if world is None or a.world.lower() != world:
        fail("world_id_invalid")
    path = Path(a.data_dir)
    root = path.resolve(strict=True)
    meta = root.stat()
    if (path.is_symlink() or root.name != "swarmcraft-e2e" or os.geteuid() == 0 or
            not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.geteuid() or
            meta.st_mode & 0o022):
        fail("physical_capture_requires_private_disposable_profile")
    binary, cli = Path(a.binary).resolve(strict=True), Path(a.cli).resolve(strict=True)
    first = physical_clock(a.salt)
    old = physical_runtime_inventory(root, world, binary, cli)
    report = capture(a)
    current = physical_runtime_inventory(root, world, binary, cli)
    last = physical_clock(a.salt)
    if (old != current or len(current) != report["world_server_process_count"] or
            bool(current) != report["minecraft_server_process_observed"] or
            (current and current[0]["pid"] != a.server_pid)):
        fail("physical_jvm_identity_changed_during_capture")
    # Reject a suspend or reboot *inside* a stage; the fault belongs between
    # stages. Allow the measured clock sampling uncertainty plus 100 ms.
    if (first["boot_fingerprint"] != last["boot_fingerprint"] or
            last["monotonic_ns"] < first["monotonic_ns"] or
            abs((last["boottime_ns"] - first["boottime_ns"]) -
                (last["monotonic_ns"] - first["monotonic_ns"])) >
            first["uncertainty_ns"] + last["uncertainty_ns"] + 100_000_000):
        fail("physical_clock_changed_during_capture")
    report["physical"] = {"clock": last, "world_jvms": current}
    old_args = (getattr(a, "old_pid", None), getattr(a, "old_start_ticks", None),
                getattr(a, "old_boot_fingerprint", None))
    if any(value is not None for value in old_args):
        report["physical"]["old_jvm_observation"] = observe_old_physical_jvm(
            *old_args, last["boot_fingerprint"])
    return report


def process_command(pid):
    return Path(f"/proc/{pid}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace").lower()


def isolated_process(pid, kind, root, world, binary, cli):
    """Verify PID belongs to this exact ephemeral world before SIGSTOP/SIGKILL."""
    if not pid or pid <= 1 or pid == os.getpid():
        return False
    try:
        command = process_command(pid)
        environ = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        profile = ("SWARMCRAFT_DATA_DIR=" + str(root)).encode()
        matches_profile = profile in environ or (
            "--data-dir" in command and str(root).lower() in command
        )
        executable = Path(f"/proc/{pid}/exe").resolve(strict=True)
        cwd = Path(f"/proc/{pid}/cwd").resolve(strict=True)
        if kind == "desktop":
            return matches_profile and executable == binary and "swarmcraft" in command
        if kind == "daemon":
            return matches_profile and "swarmcraft" in executable.name.lower() and "daemon" in command
        if kind == "server":
            return (
                cwd == root / "runtime" / world
                and "java" in executable.name.lower()
                and "-jar" in command
                and ("fabric" in command or ".jar" in command)
            )
    except (OSError, UnicodeError, ValueError):
        return False
    return False


def process_exited(pid):
    location = Path(f"/proc/{pid}")
    if not location.exists():
        return True
    try:
        # A zombie has already lost all file handles/listeners and cannot
        # regain authority; a parent may reap it after the SSH call ends.
        stat = (location / "stat").read_text()
        return stat.rsplit(") ", 1)[1].split(" ", 1)[0] in ("Z", "X")
    except (OSError, IndexError):
        return not location.exists()


def approved_disposable_crash_profile(root, world):
    """Require explicit world-bound operator approval in a dedicated test profile.

    This marker is never created by the harness. A profile-name check alone
    cannot authorize SIGKILL of the installed desktop, daemon, and JVM.
    """
    if (root.name != "swarmcraft-e2e" or os.geteuid() == 0 or
            not re.fullmatch(r"[0-9a-fA-F]{64}", world)):
        return False
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC
    try:
        with ExitStack() as opened:
            directory = os.open(root, flags | os.O_DIRECTORY)
            opened.callback(os.close, directory)
            owner = os.fstat(directory)
            if owner.st_uid != os.geteuid() or (owner.st_mode & 0o022):
                return False
            marker = os.open(".swarmcraft-e2e-crash-approval",
                             flags | os.O_NONBLOCK, dir_fd=directory)
            opened.callback(os.close, marker)
            meta = os.fstat(marker)
            if (not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 1 or
                    meta.st_uid != os.geteuid() or
                    stat.S_IMODE(meta.st_mode) != 0o600 or meta.st_size > 128):
                return False
            expected = ("SWARMCRAFT_E2E_CRASH\n" + world.lower() + "\n").encode("ascii")
            return os.read(marker, 129) == expected
    except (OSError, ValueError, TypeError):
        return False


def crash(a):
    if a.confirm != "CRASH-ALICE-AUTHORITY":
        fail("crash_confirmation_missing")
    if not a.world or not re.fullmatch("[a-fA-F0-9]{64}", a.world):
        fail("crash_world_invalid")
    # Never crash a normal user profile, even if PID and world arguments
    # appear valid. Explicit operator approval must name this exact world.
    if Path(a.data_dir).is_symlink():
        fail("crash_test_profile_symlink_refused")
    root = Path(a.data_dir).resolve(strict=True)
    if not approved_disposable_crash_profile(root, a.world):
        fail("disposable_world_bound_crash_approval_missing")
    targets = [
        ("desktop", a.desktop_pid),
        ("daemon", a.daemon_pid),
        ("server", a.server_pid),
    ]
    pids = [pid for _, pid in targets]
    if any(not pid or pid <= 1 for pid in pids) or len(set(pids)) != 3:
        fail("three_distinct_crash_targets_required")
    binary = Path(a.binary).resolve(strict=True)
    cli = Path(a.cli).resolve(strict=True)
    # Hold kernel process references *before* validating ownership. A numeric
    # PID can be reused between the /proc check and os.kill(); a pidfd pins the
    # target process identity, so an unrelated replacement cannot be signaled.
    # Never fall back to unsafe numeric-PID signaling on older Linux kernels.
    if not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        fail("safe_pidfd_crash_signaling_unavailable")
    with ExitStack() as opened:
        guarded = []
        try:
            for kind, pid in targets:
                fd = os.pidfd_open(pid, 0)
                opened.callback(os.close, fd)
                guarded.append((kind, pid, fd))
        except OSError:
            fail("crash_target_pidfd_unavailable")
        if any(not isolated_process(pid, kind, root, a.world, binary, cli)
               for kind, pid, _ in guarded):
            fail("crash_targets_not_isolated_test_owned_processes")
        # Freeze all three before killing any to prevent Tauri or Rust from
        # repairing a deliberately crashed child during partial shutdown.
        frozen = []
        try:
            for _, _, fd in guarded:
                signal.pidfd_send_signal(fd, signal.SIGSTOP)
                frozen.append(fd)
            for _, _, fd in guarded:
                signal.pidfd_send_signal(fd, signal.SIGKILL)
        except OSError:
            for fd in frozen:
                try:
                    signal.pidfd_send_signal(fd, signal.SIGCONT)
                except OSError:
                    pass
            fail("crash_injection_partial_failure")
        for _ in range(40):
            if all(process_exited(pid) for pid in pids):
                return {
                    "signal": "SIGKILL", "process_gone": True, "role": "alice",
                    "crashed_components": ["desktop", "daemon", "server"],
                    "crash_scope": "isolated_application_processes_not_machine_power",
                }
            time.sleep(0.25)
        fail("crash_processes_still_alive")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("operation", choices=["preflight", "capture", "crash", "physical-capture"])
    for name in ("salt", "package", "binary", "cli", "data-dir", "world", "confirm", "old-boot-fingerprint"):
        p.add_argument("--" + name)
    for name in ("pid", "desktop-pid", "daemon-pid", "client-pid", "server-pid", "old-pid", "old-start-ticks"):
        p.add_argument("--" + name, type=int)
    a = p.parse_args()
    if not a.salt or not re.fullmatch("[a-fA-F0-9]{64}", a.salt):
        fail("fingerprint_salt_invalid")
    try:
        data = {"ok": True, "operation": a.operation}
        data.update({"preflight": preflight, "capture": capture, "crash": crash,
                     "physical-capture": physical_capture}[a.operation](a))
        print(json.dumps(data, sort_keys=True))
    except (OSError, subprocess.TimeoutExpired, tarfile.TarError, ValueError, TypeError, IndexError, AttributeError):
        fail("remote_probe_failed")


if __name__ == "__main__":
    main()
