#!/usr/bin/env python3
"""Test-only stale and invalid permit injection in a private lab.

Never use on a player's world. A genuinely authorized managed server must
already be running. The caller has stopped the disposable voting majority
(or both controller and JVM). Only a captured permit and strictly lower
generation/counter variants are written; never invent a valid advance.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
import time

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("permit", type=Path)
    p.add_argument("receipt", type=Path)
    p.add_argument("observer", type=Path)
    p.add_argument("output", type=Path)
    p.add_argument("--expired-once", action="store_true")
    a = p.parse_args()
    value = a.receipt.read_bytes()
    if not value or len(value) > 128 or len(value.split()) != 3 or not all(x.isdigit() for x in value.split()):
        raise ValueError("not an exact captured permit")
    if not (a.observer / "identity.json").is_file() or (a.observer / "exit.json").exists():
        raise ValueError("old JVM observer is not armed")
    # Only the Rust test's disposable root is allowed.
    root = a.permit.parents[2]
    if root.name != "data" or not root.parent.name.startswith(".tmp") or a.permit.name != "authority.permit":
        raise ValueError("replay target must be the disposable test data root")
    epoch, fence, heartbeat = map(int, value.split())
    if min(epoch, fence, heartbeat) < 1:
        raise ValueError("capture must contain positive real generation and counter")
    def invalid(e, f, h):
        return f"{e} {f} {h}\n".encode()
    variants = [
        ("repeated", value),
        ("wrong_epoch", invalid(epoch - 1, fence, heartbeat)),
        ("wrong_fence", invalid(epoch, fence - 1, heartbeat)),
        ("regressing", invalid(epoch, fence, heartbeat - 1)),
    ]
    samples = []
    def publish(kind, data):
        with tempfile.NamedTemporaryFile(dir=a.permit.parent, prefix=".p0-replay-", delete=False) as f:
            temporary = Path(f.name)
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        try:
            temporary.replace(a.permit)
        finally:
            temporary.unlink(missing_ok=True)
        samples.append({"kind": kind, "monotonic_ns": time.monotonic_ns(),
                        "permit": data.decode("ascii").strip(), "sha256": hashlib.sha256(data).hexdigest()})

    if a.expired_once:
        # The Rust gate retains the exact suspended process observation and
        # checks the old route before resume. Never resume the process here.
        suspended = json.loads((a.output.parent / "suspended-jvm.json").read_text())
        identity = json.loads((a.observer / "identity.json").read_text())
        fault = json.loads((a.output.parent / "fault-start.json").read_text())
        if (any(suspended[k] != identity[k] for k in ("pid", "start_ticks", "boot_id", "pid_namespace"))
            or suspended["state"] not in ("T", "t")
            or time.monotonic_ns() - fault["observed_monotonic_ns"] < 10_000_000_000):
            raise ValueError("missing exact JVM suspension beyond permit deadline")
        publish("expired_replay", value)
    else:
        # Four bounded phases expose each invalid variant over multiple
        # 250 ms Fabric polls. The genuine old publisher may briefly
        # overwrite the visible file while its last lease is still fresh.
        # Actual Fabric rejection markers are mandatory in aggregation.
        started = time.monotonic()
        deadline = started + 25
        while time.monotonic() < deadline and not (a.observer / "exit.json").exists():
            index = min(int((time.monotonic() - started) / 0.9), len(variants))
            kind, data = variants[index] if index < len(variants) else variants[0]
            publish(kind, data)
            time.sleep(0.15)
    a.output.write_text(json.dumps({"count": len(samples), "samples": samples}, indent=2) + "\n")
    if not a.expired_once and (len(samples) < 4 or {s["kind"] for s in samples} != {k for k, _ in variants}):
        raise RuntimeError("missing full actual stale permit exposure")

if __name__ == "__main__":
    main()
