#!/usr/bin/env bash
# Scenario: update a Service's image, check the Instance is replaced
# (step 4 of the original).
source "$(dirname "$0")/../lib.sh"

echo "=== update a Service's image, check the Instance is replaced ==="
boot_two_machines
"$BIN" --coordinator "$COORD" service run web1 --image nginx:alpine >/dev/null
wait_service_state web1 running 60 >/dev/null

old_id=$(docker inspect -f '{{.Id}}' roddare-web1)
"$BIN" --coordinator "$COORD" service run web1 --image httpd:alpine >/dev/null
retry 90 "web1 running on new image" \
  bash -c "[[ \"\$(docker inspect -f '{{.Config.Image}}' roddare-web1)\" == 'httpd:alpine' ]]"
new_id=$(docker inspect -f '{{.Id}}' roddare-web1)
if [[ "$old_id" == "$new_id" ]]; then
  echo "FAIL: container was not replaced (same id)" >&2; exit 1
fi
echo "PASS: Instance replaced ($old_id -> $new_id)"