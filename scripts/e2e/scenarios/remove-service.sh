#!/usr/bin/env bash
# Scenario: remove a Service, its container is gone (step 7 of the original).
source "$(dirname "$0")/../lib.sh"

echo "=== remove a Service, its container is gone ==="
boot_two_machines
"$BIN" --coordinator "$COORD" service run web2 --image nginx:alpine >/dev/null
wait_service_state web2 running 60 >/dev/null

"$BIN" --coordinator "$COORD" service rm web2 >/dev/null
retry 30 "roddare-web2 container removed" \
  bash -c "[[ -z \"\$(docker ps -aq --filter name=^/roddare-web2)\" ]]"
echo "PASS: web2 removed, container gone"