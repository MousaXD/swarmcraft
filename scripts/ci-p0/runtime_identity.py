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
            "machine_id_sha256": hashlib.sha256(Path("/etc/machine-id").read_text().strip().encode()).hexdigest(),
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
        if (actual["machine_id_sha256"] != hashlib.sha256(linux["machine_id"].encode()).hexdigest() or
            actual["start_ticks"] != linux["java_start_ticks"] or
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

def observe(record, output, timeout, fabric_log=None):
    output.mkdir(parents=True, exist_ok=False)
    fd, actual = open_owned(record)
    fabric = None
    try:
        # Keep the old log inode open even if the supervisor resets the
        # disposable runtime immediately after the old JVM exits.
        if fabric_log is not None:
            fabric = fabric_log.open("rb")
        actual["observed_monotonic_ns"] = time.monotonic_ns()
        actual["observed_boottime_ns"] = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
        actual["clock_ticks_per_second"] = os.sysconf("SC_CLK_TCK")
        with open("/proc/%d/exe" % actual["pid"], "rb") as executable:
            actual["exe_sha256"] = hashlib.file_digest(executable, "sha256").hexdigest()
        write_json(output / "identity.json", actual)
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        events = poll.poll(timeout * 1000)
        if not events or not events[0][1] & select.POLLIN:
            write_json(output / "timeout.json", {
                "pid": actual["pid"], "start_ticks": actual["start_ticks"],
                "observed_monotonic_ns": time.monotonic_ns(), "pidfd_readable": False,
            })
            raise TimeoutError("exact JVM did not exit before observer deadline")
        exited = time.monotonic_ns()
        exited_boot = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
        write_json(output / "exit.json", {
            "pid": actual["pid"], "start_ticks": actual["start_ticks"], "boot_id": actual["boot_id"],
            "machine_id_sha256": actual["machine_id_sha256"],
            "pid_namespace": actual["pid_namespace"], "observed_monotonic_ns": exited,
            "observed_boottime_ns": exited_boot,
            "elapsed_ms": (exited - actual["observed_monotonic_ns"]) / 1e6,
            "pidfd_readable": True,
        })
    finally:
        try:
            if fabric is not None:
                # Retain the original log even on a failed termination.
                fabric.seek(max(0, os.fstat(fabric.fileno()).st_size - 1024 * 1024))
                (output / "fabric.log").write_bytes(fabric.read(1024 * 1024))
        finally:
            if fabric is not None:
                fabric.close()
            os.close(fd)

def signal_exact(path, name=None, output=None):
    expected = json.loads(path.read_text())
    pid = expected["pid"]
    fd = os.pidfd_open(pid)
    try:
        actual = identity(pid)
        if any(expected[k] != actual[k] for k in ("start_ticks", "machine_id_sha256", "boot_id", "pid_namespace", "exe")):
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
    o.add_argument("--fabric-log", type=Path)
    s = sub.add_parser("signal")
    s.add_argument("identity", type=Path)
    s.add_argument("name", choices=["STOP", "CONT"])
    c = sub.add_parser("check")
    c.add_argument("identity", type=Path)
    c.add_argument("--output", type=Path)
    capture = sub.add_parser("capture")
    capture.add_argument("record", type=Path)
    capture.add_argument("output", type=Path)
    unrelated = sub.add_parser("capture-unrelated")
    unrelated.add_argument("pid", type=int)
    unrelated.add_argument("output", type=Path)
    stamp = sub.add_parser("stamp")
    stamp.add_argument("output", type=Path)
    a = p.parse_args()
    if a.command == "observe":
        observe(a.record, a.output, a.timeout, a.fabric_log)
    elif a.command == "capture":
        fd, actual = open_owned(a.record)
        try:
            actual["observed_monotonic_ns"] = time.monotonic_ns()
            actual["observed_boottime_ns"] = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
            actual["clock_ticks_per_second"] = os.sysconf("SC_CLK_TCK")
            write_json(a.output, actual)
        finally:
            os.close(fd)
    elif a.command == "capture-unrelated":
        actual = identity(a.pid)
        if Path(actual["exe"]).name != "sleep" or actual["state"] in ("Z", "X", "x"):
            raise ValueError("expected live disposable sleep process")
        actual["observed_monotonic_ns"] = time.monotonic_ns()
        write_json(a.output, actual)
        signal_exact(a.output)
    elif a.command == "stamp":
        write_json(a.output, {"observed_monotonic_ns": time.monotonic_ns()})
    else:
        signal_exact(a.identity, getattr(a, "name", None), getattr(a, "output", None))
