#!/usr/bin/env bash
# Scenario: kill a container, check it is restarted (step 3 of the original).
source "$(dirname "$0")/../lib.sh"

echo "=== kill a container, check it is restarted ==="
boot_two_machines
"$BIN" --coordinator "$COORD" service run web1 --image nginx:alpine >/dev/null
wait_service_state web1 running 60 >/dev/null

docker kill roddare-web1 >/dev/null
# Wait for the restart count to reach >= 1 while running. The "restarting"
# phase may be missed entirely (heartbeats carry observed state every 3 s and
# the back-off can be shorter than one heartbeat interval), so the restart
# count is the only reliable signal.
declare -i deadline=$((SECONDS + 60))
while true; do
  line=$("$BIN" --coordinator "$COORD" service ls | awk -v n="web1" '$1==n') || true
  rc=$(echo "$line" | awk '{print $NF}')
  if [[ "$line" == *"running"* ]] && (( rc >= 1 )); then break; fi
  if (( SECONDS >= deadline )); then
    echo "FAIL: web1 never restarted (last: ${line:-<missing>})" >&2; exit 1
  fi
  sleep 0.5
done
echo "PASS: web1 restarted (count=$rc)"