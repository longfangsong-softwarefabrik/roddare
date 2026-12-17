#!/usr/bin/env python3
"""Scenario: init m1 and join m2 (step 1 of the original monolithic e2e.sh)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== init m1 and join m2 ===")
    lib.boot_two_machines()
    print("PASS: both Machines joined")


if __name__ == "__main__":
    main()