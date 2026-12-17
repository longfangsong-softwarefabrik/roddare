#!/usr/bin/env python3
"""Scenario: a container has a writable rootfs, /tmp, /dev and /sys
(step 8 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a container has a writable rootfs, /tmp, /dev and /sys ===")
    lib.boot_two_machines()
    # The container only stays running when every check passes: if one fails
    # the command exits at once and the Service shows as restarting instead of
    # running. Writing to /etc (not just /tmp) proves the overlay layer is
    # really there.
    lib.roddare(
        "service",
        "run",
        "fscheck",
        "--image",
        "alpine",
        "--",
        "sh",
        "-c",
        'set -e; echo hi > /tmp/probe; echo hi > /etc/probe; cat /dev/null; '
        "head -c 16 /dev/urandom > /dev/null; ls /sys > /dev/null; "
        'grep -q "roddare-fscheck" /etc/hosts; sleep 3600',
    )
    lib.wait_service_state("fscheck", "running", 90)
    print(
        "PASS: container wrote to its rootfs and /tmp, opened /dev/null, "
        "read /sys and /etc/hosts"
    )


if __name__ == "__main__":
    main()
