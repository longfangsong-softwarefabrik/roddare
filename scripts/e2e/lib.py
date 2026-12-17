#!/usr/bin/env python3
"""Shared helpers for the end-to-end scenarios in scripts/e2e/scenarios/.

Imported by each scenario; not run directly. Each scenario boots its own
cluster on PORT, so scenarios must not run concurrently.
"""

from __future__ import annotations

import atexit
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Callable, List, Optional

E2E_DIR = Path(__file__).resolve().parent
BIN = Path(
    os.environ.get("RODDARE_BIN")
    or E2E_DIR.parent.parent / "target" / "release" / "roddare"
)
PORT = 17777
COORD = f"http://127.0.0.1:{PORT}"

WORK = Path(tempfile.mkdtemp(prefix="roddare-e2e-"))
STATE = WORK / "desired-state.json"

_procs: List[subprocess.Popen] = []
INIT_PROC: Optional[subprocess.Popen] = None  # set by start_init()


def _cleanup() -> None:
    for proc in _procs:
        if proc.poll() is None:
            proc.terminate()
    for proc in _procs:
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    # Remove only containers this scenario created; never let cleanup fail.
    ids = docker("ps", "-aq", "--filter", "name=^/roddare-", check=False).stdout.split()
    if ids:
        docker("rm", "-f", *ids, check=False)
    shutil.rmtree(WORK, ignore_errors=True)


atexit.register(_cleanup)


def fail(message: str) -> None:
    print(f"FAIL: {message}", file=sys.stderr)
    sys.exit(1)


def _run(cmd: List[str], check: bool = True) -> subprocess.CompletedProcess:
    try:
        result = subprocess.run(cmd, capture_output=True, text=True)
    except OSError as exc:  # e.g. the binary or docker is not installed
        if check:
            raise RuntimeError(f"command failed to start: {' '.join(cmd)}\n{exc}") from exc
        return subprocess.CompletedProcess(cmd, returncode=-1, stdout="", stderr=str(exc))
    if check and result.returncode != 0:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(cmd)}\n{result.stderr}"
        )
    return result


def roddare(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run the binary against the Coordinator started by this scenario."""
    return _run([str(BIN), "--coordinator", COORD, *args], check=check)


def docker(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    return _run(["docker", *args], check=check)


def start_init() -> subprocess.Popen:
    """Boot the Coordinator on m1 in the background."""
    global INIT_PROC
    with open(WORK / "init.log", "wb") as log:
        INIT_PROC = subprocess.Popen(
            [
                str(BIN),
                "init",
                "--name",
                "m1",
                "--listen",
                f"127.0.0.1:{PORT}",
                "--state",
                str(STATE),
            ],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
    _procs.append(INIT_PROC)
    return INIT_PROC


def stop_init() -> None:
    """Stop the Coordinator process started by start_init()."""
    global INIT_PROC
    if INIT_PROC is not None and INIT_PROC.poll() is None:
        INIT_PROC.terminate()
        try:
            INIT_PROC.wait(timeout=10)
        except subprocess.TimeoutExpired:
            INIT_PROC.kill()
            INIT_PROC.wait()
    INIT_PROC = None


def join_machine(name: str, *extra_args: str) -> subprocess.Popen:
    """Join a Machine to the cluster in the background."""
    with open(WORK / f"{name}.log", "wb") as log:
        proc = subprocess.Popen(
            [str(BIN), "join", COORD, "--name", name, *extra_args],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
    _procs.append(proc)
    return proc


def retry(timeout_secs: float, description: str, check: Callable[[], object]) -> None:
    """Wait until `check()` returns a truthy value (or does not raise), up to a timeout."""
    deadline = time.monotonic() + timeout_secs
    while True:
        try:
            if check():
                return
        except Exception:
            pass
        if time.monotonic() >= deadline:
            fail(description)
        time.sleep(0.5)


def service_line(name: str) -> str:
    """The `service ls` line for `name`, or "" if not listed."""
    out = roddare("service", "ls", check=False).stdout
    for row in out.splitlines():
        fields = row.split()
        if fields and fields[0] == name:
            return row
    return ""


def service_field(name: str, column: str) -> str:
    """The value of `column` (a `service ls` header, e.g. "MACHINE") for `name`."""
    lines = roddare("service", "ls", check=False).stdout.splitlines()
    if not lines:
        return ""
    header = lines[0].split()
    try:
        index = header.index(column)
    except ValueError:
        return ""
    for row in lines[1:]:
        fields = row.split()
        if fields and fields[0] == name:
            return fields[index] if len(fields) > index else ""
    return ""


# Wait until `service ls` shows a given state for a service. The state column
# may contain spaces (e.g. "restarting (last exit 137)"), so match against the
# whole line, not a single field.
def wait_service_state(name: str, want: str, timeout_secs: float = 60) -> str:
    deadline = time.monotonic() + timeout_secs
    while True:
        line = service_line(name)
        if want in line:
            return line
        if time.monotonic() >= deadline:
            fail(f"service {name} never reached '{want}' (last: {line or '<missing>'})")
        time.sleep(1)


def container_ids() -> str:
    """Sorted ids of the containers this scenario created, one per line."""
    out = docker("ps", "-q", "--filter", "name=^/roddare-").stdout
    return "\n".join(sorted(out.split()))


# Boot the Coordinator on m1 and join m2, waiting until both are visible.
def boot_two_machines() -> None:
    start_init()
    time.sleep(1.5)
    join_machine("m2")
    retry(15, "m1 visible in machine ls", lambda: "m1" in roddare("machine", "ls").stdout)
    retry(15, "m2 visible in machine ls", lambda: "m2" in roddare("machine", "ls").stdout)