#!/usr/bin/env python3
"""Scenario: Coordinator down, containers keep running; restart adopts them
(step 6 of the original)."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== Coordinator down, containers keep running; restart adopts them ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)

    before = lib.container_ids()
    lib.stop_init()
    time.sleep(3)
    mid = lib.container_ids()
    if before != mid:
        lib.fail("containers did not keep running while Coordinator was down")
    print("PASS: containers kept running while Coordinator was down")

    lib.start_init()
    time.sleep(8)
    after = lib.container_ids()
    if before != after:
        lib.fail("containers were recreated instead of adopted")
    lib.retry(
        30,
        "services still listed after Coordinator restart",
        lambda: "web1" in lib.roddare("service", "ls").stdout,
    )
    print("PASS: containers adopted (same ids), services still listed")


if __name__ == "__main__":
    main()