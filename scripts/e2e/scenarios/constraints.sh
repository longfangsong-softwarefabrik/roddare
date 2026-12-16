#!/usr/bin/env bash
# Scenario: gpu constraint waits, then a suitable Machine appears
# (step 5 of the original).
source "$(dirname "$0")/../lib.sh"

echo "=== gpu constraint waits, then a suitable Machine appears ==="
boot_two_machines
"$BIN" --coordinator "$COORD" service run gpujob --image alpine --constraint gpu=true -- sleep 3600 >/dev/null
wait_service_state gpujob "waiting: no Machine with label gpu=true" 30 >/dev/null
echo "PASS: gpujob waits with a reason"
join_machine m3 --label gpu=true
retry 60 "gpujob placed on m3" \
  bash -c "$BIN --coordinator $COORD service ls | awk '\$1==\"gpujob\" && \$3==\"m3\"' | grep -q ."
wait_service_state gpujob running 90 >/dev/null
echo "PASS: gpujob started on m3 after it joined with gpu=true"