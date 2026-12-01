#!/usr/bin/env python3
"""Linux independent process identity and exit observation, not authority proof."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import signal
import time

def identity(pid):
    proc = Path("/proc") / str(pid)
    # comm may contain spaces and parentheses; the last ')' terminates it.
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    return {"pid": pid, "start_ticks": int(stat[19]), "state": stat[0],
            "boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
            "pid_namespace": (proc / "ns/pid").stat().st_ino,
            "exe": os.readlink(proc / "exe")}

def open_owned(record):
    rec = json.loads(record.read_text())
    pid = rec["java_pid"]
    if rec["version"] != 2 or not isinstance(pid, int) or pid <= 1:
        raise ValueError("missing exact Linux JVM ownership")
    fd = os.pidfd_open(pid)
    try:
        actual = identity(pid)
        linux = rec["linux"]
        if (actual["start_ticks"] != linux["java_start_ticks"] or
            actual["boot_id"] != linux["boot_id"] or actual["pid_namespace"] != linux["pid_namespace"] or
            actual["state"] in ("Z", "X", "x") or Path(actual["exe"]).name != "java"):
            raise ValueError("record does not identify a live real JVM")
        return fd, actual
    except BaseException:
        os.close(fd)
        raise

def write_json(path, data):
    temp = path.with_suffix(".tmp")
    temp.write_text(json.dumps(data, indent=2) + "\n")
    temp.replace(path)

def observe(record, output, timeout):
    output.mkdir(parents=True, exist_ok=False)
    fd, actual = open_owned(record)
    try:
        actual["observed_monotonic_ns"] = time.monotonic_ns()
        actual["clock_ticks_per_second"] = os.sysconf("SC_CLK_TCK")
        with open("/proc/%d/exe" % actual["pid"], "rb") as executable:
            actual["exe_sha256"] = hashlib.file_digest(executable, "sha256").hexdigest()
        write_json(output / "identity.json", actual)
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        events = poll.poll(timeout * 1000)
        if not events or not events[0][1] & select.POLLIN:
            raise TimeoutError("exact JVM did not exit before observer deadline")
        exited = time.monotonic_ns()
        write_json(output / "exit.json", {
            "pid": actual["pid"], "start_ticks": actual["start_ticks"], "boot_id": actual["boot_id"],
            "pid_namespace": actual["pid_namespace"], "observed_monotonic_ns": exited,
            "elapsed_ms": (exited - actual["observed_monotonic_ns"]) / 1e6,
            "pidfd_readable": True,
        })
    finally:
        os.close(fd)

def signal_exact(path, name=None, output=None):
    expected = json.loads(path.read_text())
    pid = expected["pid"]
    fd = os.pidfd_open(pid)
    try:
        actual = identity(pid)
        if any(expected[k] != actual[k] for k in ("start_ticks", "boot_id", "pid_namespace", "exe")):
            raise ValueError("refusing signal to reused process identity")
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        if poll.poll(0):
            raise ValueError("owned process already exited")
        if name is not None:
            signal.pidfd_send_signal(fd, getattr(signal, "SIG" + name))
        if output is not None:
            actual["observed_monotonic_ns"] = time.monotonic_ns()
            write_json(output, actual)
    finally:
        os.close(fd)

if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    sub = p.add_subparsers(dest="command", required=True)
    o = sub.add_parser("observe")
    o.add_argument("record", type=Path)
    o.add_argument("output", type=Path)
    o.add_argument("--timeout", type=int, default=180)
    s = sub.add_parser("signal")
    s.add_argument("identity", type=Path)
    s.add_argument("name", choices=["STOP", "CONT"])
    c = sub.add_parser("check")
    c.add_argument("identity", type=Path)
    c.add_argument("--output", type=Path)
    capture = sub.add_parser("capture")
    capture.add_argument("record", type=Path)
    capture.add_argument("output", type=Path)
    stamp = sub.add_parser("stamp")
    stamp.add_argument("output", type=Path)
    a = p.parse_args()
    if a.command == "observe":
        observe(a.record, a.output, a.timeout)
    elif a.command == "capture":
        fd, actual = open_owned(a.record)
        try:
            actual["observed_monotonic_ns"] = time.monotonic_ns()
            actual["clock_ticks_per_second"] = os.sysconf("SC_CLK_TCK")
            write_json(a.output, actual)
        finally:
            os.close(fd)
    elif a.command == "stamp":
        write_json(a.output, {"observed_monotonic_ns": time.monotonic_ns()})
    else:
        signal_exact(a.identity, getattr(a, "name", None), getattr(a, "output", None))
