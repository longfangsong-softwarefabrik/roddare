#!/usr/bin/env bash
# Shared helpers for the end-to-end scenarios in scripts/e2e/scenarios/.
# Sourced by each scenario; not run directly. Each scenario boots its own
# cluster on PORT, so scenarios must not run concurrently.

set -euo pipefail

E2E_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN="${RODDARE_BIN:-$(cd "$E2E_DIR/../.." && pwd)/target/release/roddare}"
PORT=17777
COORD="http://127.0.0.1:$PORT"
WORK="$(mktemp -d)"
STATE="$WORK/desired-state.json"

pids=()
cleanup() {
  for pid in "${pids[@]:-}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  # Remove only containers this scenario created.
  docker ps -aq --filter "name=^/roddare-" | xargs -r docker rm -f >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

start_init() {
  "$BIN" init --name m1 --listen "127.0.0.1:$PORT" --state "$STATE" >"$WORK/init.log" 2>&1 &
  pids+=($!)
  INIT_PID=$!
}

join_machine() { # name, extra args...
  local name=$1; shift
  "$BIN" join "$COORD" --name "$name" "$@" >"$WORK/$name.log" 2>&1 &
  pids+=($!)
}

# Wait until a command succeeds, up to a timeout.
retry() { # timeout_secs description command...
  local deadline=$((SECONDS + $1)); local desc=$2; shift 2
  until "$@" >/dev/null 2>&1; do
    if (( SECONDS >= deadline )); then echo "FAIL: $desc" >&2; return 1; fi
    sleep 0.5
  done
}

# Wait until `service ls` shows a given state for a service.
# The state column may contain spaces (e.g. "restarting (last exit 137)"),
# so match against the whole line, not a single field.
wait_service_state() { # name expected_substring timeout_secs
  local name=$1 want=$2 deadline=$((SECONDS + ${3:-60})) line
  while true; do
    line=$("$BIN" --coordinator "$COORD" service ls | awk -v n="$name" '$1==n') || true
    if [[ "$line" == *"$want"* ]]; then echo "$line"; return 0; fi
    if (( SECONDS >= deadline )); then
      echo "FAIL: service $name never reached '$want' (last: ${line:-<missing>})" >&2
      return 1
    fi
    sleep 1
  done
}

# Boot the Coordinator on m1 and join m2, waiting until both are visible.
boot_two_machines() {
  start_init
  sleep 1.5
  join_machine m2
  retry 15 "m1 visible in machine ls" \
    bash -c "$BIN --coordinator $COORD machine ls | grep -q m1"
  retry 15 "m2 visible in machine ls" \
    bash -c "$BIN --coordinator $COORD machine ls | grep -q m2"
}