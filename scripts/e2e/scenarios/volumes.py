#!/usr/bin/env python3
"""Scenario: a Volume's data outlives the Service that wrote it
(step 9 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a Volume's data outlives the Service that wrote it ===")
    lib.boot_two_machines()
    lib.roddare("volume", "create", "data", "--on", "m1")
    lib.roddare(
        "service",
        "run",
        "writer",
        "--image",
        "alpine",
        "--volume",
        "data:/data",
        "--",
        "sh",
        "-c",
        "echo kept > /data/marker; sleep 3600",
    )
    lib.wait_service_state("writer", "running", 90)
    lib.retry(
        30,
        "writer placed on m1 (its Volume's Machine)",
        lambda: lib.service_field("writer", "MACHINE") == "m1",
    )
    print("PASS: writer pinned to m1 by its Volume")

    # Removing the Service must not touch the Volume (story 40).
    lib.roddare("service", "rm", "writer")
    lib.roddare(
        "service",
        "run",
        "reader",
        "--image",
        "alpine",
        "--volume",
        "data:/data",
        "--",
        "sh",
        "-c",
        "grep -q kept /data/marker && sleep 3600",
    )
    lib.wait_service_state("reader", "running", 90)
    print("PASS: data written before service rm was there for the next Service")

    # A Volume in use cannot be deleted: data loss is always deliberate (story 43).
    if lib.roddare("volume", "rm", "data", check=False).returncode == 0:
        lib.fail("volume rm succeeded while reader still mounts it")
    lib.roddare("service", "rm", "reader")
    lib.retry(
        30,
        "reader removed",
        lambda: not lib.service_line("reader"),
    )
    lib.roddare("volume", "rm", "data")
    print("PASS: volume rm refused while in use, allowed once free")


if __name__ == "__main__":
    main()
