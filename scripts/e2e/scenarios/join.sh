#!/usr/bin/env bash
# Scenario: init m1 and join m2 (step 1 of the original monolithic e2e.sh).
source "$(dirname "$0")/../lib.sh"

echo "=== init m1 and join m2 ==="
boot_two_machines
echo "PASS: both Machines joined"