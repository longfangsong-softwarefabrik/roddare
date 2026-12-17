#!/usr/bin/env python3
"""Scenario: update a Service's image, check the Instance is replaced
(step 4 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== update a Service's image, check the Instance is replaced ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)

    old_id = lib.docker("inspect", "-f", "{{.Id}}", "roddare-web1").stdout.strip()
    lib.roddare("service", "run", "web1", "--image", "httpd:alpine")
    lib.retry(
        90,
        "web1 running on new image",
        lambda: lib.docker("inspect", "-f", "{{.Config.Image}}", "roddare-web1").stdout.strip()
        == "httpd:alpine",
    )
    new_id = lib.docker("inspect", "-f", "{{.Id}}", "roddare-web1").stdout.strip()
    if old_id == new_id:
        lib.fail("container was not replaced (same id)")
    print(f"PASS: Instance replaced ({old_id} -> {new_id})")


if __name__ == "__main__":
    main()