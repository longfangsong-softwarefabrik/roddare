#!/usr/bin/env bash
# Scenario: two Services land on different Machines (step 2 of the original).
source "$(dirname "$0")/../lib.sh"

echo "=== two Services land on different Machines ==="
boot_two_machines
"$BIN" --coordinator "$COORD" service run web1 --image nginx:alpine >/dev/null
"$BIN" --coordinator "$COORD" service run web2 --image nginx:alpine >/dev/null
wait_service_state web1 running 60 >/dev/null
wait_service_state web2 running 60 >/dev/null
m_web1=$("$BIN" --coordinator "$COORD" service ls | awk '$1=="web1"{print $3}')
m_web2=$("$BIN" --coordinator "$COORD" service ls | awk '$1=="web2"{print $3}')
if [[ "$m_web1" == "$m_web2" ]]; then
  echo "FAIL: both Services landed on $m_web1" >&2; exit 1
fi
echo "PASS: web1 on $m_web1, web2 on $m_web2"