#!/usr/bin/env python3
"""Test-only repeated replay of the exact captured old permit in a private lab.

Never use on a player's world. The caller has stopped both disposable voters
and holds an independent pidfd observer for the still-live old JVM. This
script neither constructs a generation nor increments a heartbeat.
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
    samples = []
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline and not (a.observer / "exit.json").exists():
        with tempfile.NamedTemporaryFile(dir=a.permit.parent, prefix=".p0-replay-", delete=False) as f:
            temporary = Path(f.name)
            f.write(value)
            f.flush()
            os.fsync(f.fileno())
        try:
            temporary.replace(a.permit)
        finally:
            temporary.unlink(missing_ok=True)
        samples.append({"monotonic_ns": time.monotonic_ns(), "sha256": hashlib.sha256(value).hexdigest()})
        time.sleep(0.2)
    a.output.write_text(json.dumps({"count": len(samples), "samples": samples}, indent=2) + "\n")
    if len(samples) < 2:
        raise RuntimeError("no repeated real stale permit exposure")

if __name__ == "__main__":
    main()
