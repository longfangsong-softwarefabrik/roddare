#!/usr/bin/env bash
# Scenario: Coordinator down, containers keep running; restart adopts them
# (step 6 of the original).
source "$(dirname "$0")/../lib.sh"

echo "=== Coordinator down, containers keep running; restart adopts them ==="
boot_two_machines
"$BIN" --coordinator "$COORD" service run web1 --image nginx:alpine >/dev/null
wait_service_state web1 running 60 >/dev/null

before=$(docker ps -q --filter "name=^/roddare-" | sort)
kill "$INIT_PID"; wait "$INIT_PID" 2>/dev/null || true
sleep 3
mid=$(docker ps -q --filter "name=^/roddare-" | sort)
if [[ "$before" != "$mid" ]]; then
  echo "FAIL: containers did not keep running while Coordinator was down" >&2; exit 1
fi
echo "PASS: containers kept running while Coordinator was down"

start_init
sleep 8
after=$(docker ps -q --filter "name=^/roddare-" | sort)
if [[ "$before" != "$after" ]]; then
  echo "FAIL: containers were recreated instead of adopted" >&2; exit 1
fi
retry 30 "services still listed after Coordinator restart" \
  bash -c "$BIN --coordinator $COORD service ls | grep -q web1"
echo "PASS: containers adopted (same ids), services still listed"